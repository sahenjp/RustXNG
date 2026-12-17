// SPDX-License-Identifier: AGPL-3.0-or-later

use std::io::{Seek, Write};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(8);

/// A PDF text extraction with page boundaries preserved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PdfDocument {
    pub pages: Vec<String>,
    pub text: String,
    pub page_count: usize,
}

pub(crate) async fn extract(bytes: Vec<u8>, max_chars: usize) -> Result<String, String> {
    let document =
        extract_document_with_command(bytes, usize::MAX, Command::new("pdftotext")).await?;
    // The legacy reader API is a flat text stream; paragraph structure remains
    // available through extract_document for structured callers.
    let text = crate::content::normalise(&document.text);
    if text.is_empty() {
        return Err("PDF has no extractable text; scanned documents require OCR".into());
    }
    Ok(crate::content::truncate(&text, max_chars))
}

pub async fn extract_document(bytes: Vec<u8>, max_chars: usize) -> Result<PdfDocument, String> {
    extract_document_with_command(bytes, max_chars, Command::new("pdftotext")).await
}

#[cfg(test)]
async fn extract_with_command(
    bytes: Vec<u8>,
    max_chars: usize,
    command: Command,
) -> Result<String, String> {
    let document = extract_document_with_command(bytes, usize::MAX, command).await?;
    let text = crate::content::normalise(&document.text);
    if text.is_empty() {
        return Err("PDF has no extractable text; scanned documents require OCR".into());
    }
    Ok(crate::content::truncate(&text, max_chars))
}

async fn extract_document_with_command(
    bytes: Vec<u8>,
    max_chars: usize,
    mut command: Command,
) -> Result<PdfDocument, String> {
    let input = tokio::task::spawn_blocking(move || {
        let mut input = tempfile::tempfile()?;
        input.write_all(&bytes)?;
        input.rewind()?;
        Ok::<_, std::io::Error>(input)
    })
    .await
    .map_err(|error| format!("PDF preparation failed: {error}"))?
    .map_err(|error| format!("PDF preparation failed: {error}"))?;
    let mut child = command
        .args(["-enc", "UTF-8", "-", "-"])
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "PDF extraction requires pdftotext (Poppler) on PATH".to_string()
            } else {
                format!("PDF extractor could not be started: {error}")
            }
        })?;
    let bytes = collect_output(&mut child, EXTRACT_TIMEOUT, MAX_OUTPUT_BYTES).await?;
    let text = String::from_utf8(bytes).map_err(|_| "PDF extractor returned invalid UTF-8")?;
    pdf_pages(&text, max_chars)
}

fn pdf_pages(extracted: &str, max_chars: usize) -> Result<PdfDocument, String> {
    const SEPARATOR: &str = "\n\n\x0c\n\n";
    if extracted.trim().is_empty() {
        return Err("PDF has no extractable text; scanned documents require OCR".into());
    }
    // Poppler writes a terminal form feed even when the final page is blank.
    let extracted = extracted.strip_suffix('\x0c').unwrap_or(extracted);
    let mut page_count = 0;
    let mut remaining = max_chars;
    let mut pages = Vec::new();
    let mut text = String::new();
    for page in extracted.split('\x0c') {
        page_count += 1;
        if remaining == 0 {
            continue;
        }
        if page_count > 1 {
            if remaining < SEPARATOR.len() {
                remaining = 0;
                continue;
            }
            remaining -= SEPARATOR.len();
            text.push_str(SEPARATOR);
        }
        let page = clean_pdf_page(page);
        let prefix = crate::content::utf8_prefix(&page, remaining);
        remaining -= prefix.chars().count();
        text.push_str(prefix);
        pages.push(prefix.to_string());
    }
    Ok(PdfDocument {
        pages,
        text,
        page_count,
    })
}

/// Keep paragraph breaks while joining the line wraps pdftotext emits inside them.
fn clean_pdf_page(page: &str) -> String {
    let page = page.replace("\r\n", "\n").replace('\r', "\n");
    let mut paragraphs = Vec::new();
    let mut lines = Vec::new();
    let flush = |lines: &mut Vec<String>, paragraphs: &mut Vec<String>| {
        if !lines.is_empty() {
            paragraphs.push(lines.join(" "));
            lines.clear();
        }
    };
    for line in page.lines() {
        let line = line.trim();
        if line.is_empty() {
            flush(&mut lines, &mut paragraphs);
        } else {
            lines.push(line.to_string());
        }
    }
    flush(&mut lines, &mut paragraphs);
    paragraphs.join("\n\n")
}

async fn collect_output(
    child: &mut Child,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let stdout = child.stdout.take().expect("stdout is piped");
    let result = tokio::time::timeout(timeout, async {
        let mut bytes = Vec::new();
        stdout
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| format!("PDF text could not be read: {error}"))?;
        if bytes.len() > max_bytes {
            return Err(format!(
                "PDF text exceeds the {max_bytes} byte extraction limit"
            ));
        }
        let status = child
            .wait()
            .await
            .map_err(|error| format!("PDF extractor could not be awaited: {error}"))?;
        if !status.success() {
            return Err(format!("PDF text extraction failed ({status})"));
        }
        Ok(bytes)
    })
    .await
    .unwrap_or_else(|_| Err("PDF text extraction timed out".into()));
    if result.is_err() {
        let _ = child.kill().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_limit_preserves_real_blank_pages_and_caps_the_joined_text() {
        let pages = pdf_pages("一二三\x0c\x0c第四頁\x0c\x0c", 100).unwrap();
        assert_eq!(pages.page_count, 4);
        assert_eq!(pages.pages, ["一二三", "", "第四頁", ""]);
        let clipped = pdf_pages("一二三\x0c第四頁\x0c\x0c", 10).unwrap();
        assert_eq!(clipped.page_count, 3);
        assert_eq!(clipped.pages, ["一二三", "第四"]);
        assert_eq!(clipped.text, "一二三\n\n\x0c\n\n第四");
        assert_eq!(clipped.text.chars().count(), 10);
    }

    #[tokio::test]
    async fn missing_extractor_has_an_installation_error() {
        let directory = tempfile::tempdir().unwrap();
        let command = Command::new(directory.path().join("missing-pdftotext"));
        let error = extract_with_command(Vec::new(), 100, command)
            .await
            .unwrap_err();
        assert!(error.contains("requires pdftotext (Poppler) on PATH"));
    }

    #[tokio::test]
    async fn pdf_without_text_requires_ocr() {
        let error = extract(
            include_bytes!("../../tests/fixtures/empty.pdf").to_vec(),
            100,
        )
        .await
        .unwrap_err();
        assert!(error.contains("no extractable text"), "{error}");
    }

    #[tokio::test]
    async fn malformed_pdf_is_an_error() {
        let error = extract(b"%PDF-1.4\ninvalid\n".to_vec(), 100)
            .await
            .unwrap_err();
        assert!(error.contains("PDF text extraction failed"), "{error}");
    }

    fn output_child(mode: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fetch::pdf::tests::child_output", "--nocapture"])
            .env("RUSTXNG_PDF_TEST_CHILD", mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    #[test]
    fn child_output() {
        let Ok(mode) = std::env::var("RUSTXNG_PDF_TEST_CHILD") else {
            return;
        };
        if mode == "output" {
            std::io::stdout().write_all(b"fixture output").unwrap();
            std::io::stdout().flush().unwrap();
            std::process::exit(0);
        }
        if mode == "excess" {
            std::io::stdout().write_all(&[b'x'; 4096]).unwrap();
            std::io::stdout().flush().unwrap();
        }
        std::thread::sleep(Duration::from_secs(30));
    }

    #[tokio::test]
    async fn extraction_limits_terminate_and_reap_the_child() {
        let mut excess = output_child("excess");
        let error = collect_output(&mut excess, EXTRACT_TIMEOUT, 64)
            .await
            .unwrap_err();
        assert!(error.contains("extraction limit"), "{error}");
        assert!(excess.try_wait().unwrap().is_some());

        let mut stalled = output_child("stall");
        let error = collect_output(&mut stalled, Duration::from_millis(200), 64)
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(stalled.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    async fn output_limit_accepts_exactly_the_cap() {
        let output = collect_output(&mut output_child("output"), EXTRACT_TIMEOUT, 1024)
            .await
            .unwrap();
        let exact = collect_output(&mut output_child("output"), EXTRACT_TIMEOUT, output.len())
            .await
            .unwrap();
        assert_eq!(exact, output);
        assert!(
            collect_output(
                &mut output_child("output"),
                EXTRACT_TIMEOUT,
                output.len() - 1,
            )
            .await
            .unwrap_err()
            .contains("extraction limit")
        );
    }
}
