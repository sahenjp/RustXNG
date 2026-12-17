// SPDX-License-Identifier: AGPL-3.0-or-later
//! Structured rendering of non-HTML text documents as Markdown.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A Markdown rendering of a non-HTML document plus its extracted records.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RenderedDocument {
    pub media_type: String,
    pub markdown: String,
    pub records: Vec<serde_json::Value>,
    pub truncated: bool,
}

/// Renders a structured text document as Markdown, best-effort for malformed input.
pub fn render_document(media_type: &str, body: &str, max_chars: usize) -> RenderedDocument {
    let media_type = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let (markdown, records) = match media_type.as_str() {
        "application/json" | "application/feed+json" => render_json(body),
        _ if media_type.ends_with("+json") => render_json(body),
        "text/csv" => render_delimited(body, ','),
        "text/tab-separated-values" | "text/tsv" => render_delimited(body, '\t'),
        "text/markdown" | "text/x-markdown" => (body.to_string(), Vec::new()),
        "application/rss+xml" | "application/atom+xml" | "application/xml" | "text/xml" => {
            render_xml(body)
        }
        _ if media_type.ends_with("+xml") => render_xml(body),
        _ => (body.to_string(), Vec::new()),
    };
    let truncated = markdown.chars().count() > max_chars;
    let markdown = close_truncated_fence(crate::content::truncate_markdown(&markdown, max_chars));
    RenderedDocument {
        media_type,
        markdown,
        records,
        truncated,
    }
}

fn close_truncated_fence(markdown: String) -> String {
    let fence_len = markdown
        .chars()
        .take_while(|character| *character == '`')
        .count();
    if fence_len < 3 {
        return markdown;
    }
    let fence = "`".repeat(fence_len);
    let fences = markdown
        .lines()
        .filter(|line| line.starts_with(&fence))
        .count();
    if fences % 2 == 1 {
        format!("{}\n{fence}", markdown.trim_end())
    } else {
        markdown
    }
}

fn table_cell(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

fn escape_inline(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '*' | '_' | '[' | ']' | '`') {
            out.push('\\');
        }
        out.push(character);
    }
    out
}

fn link_destination(value: &str) -> String {
    value
        .replace('\\', "%5C")
        .replace('(', "%28")
        .replace(')', "%29")
}

fn fenced_code(language: &str, body: &str) -> String {
    let longest = body
        .split(|character: char| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{language}\n{body}\n{fence}")
}

fn render_json(body: &str) -> (String, Vec<serde_json::Value>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return (fenced_code("json", body.trim()), Vec::new());
    };
    let pretty = serde_json::to_string_pretty(&value).unwrap_or_else(|_| body.to_string());
    let records = json_records(&value);
    (fenced_code("json", &pretty), records)
}

fn json_records(value: &serde_json::Value) -> Vec<serde_json::Value> {
    match value {
        serde_json::Value::Array(items) => items
            .iter()
            .filter(|item| item.is_object())
            .take(200)
            .cloned()
            .collect(),
        serde_json::Value::Object(map) => {
            if let Some(items) = map.values().find_map(|value| {
                value.as_array().filter(|items| {
                    !items.is_empty() && items.iter().all(serde_json::Value::is_object)
                })
            }) {
                return items.iter().take(200).cloned().collect();
            }
            vec![serde_json::Value::Object(map.clone())]
        }
        _ => Vec::new(),
    }
}

fn render_delimited(body: &str, delimiter: char) -> (String, Vec<serde_json::Value>) {
    let rows = parse_delimited(body, delimiter);
    if rows.is_empty() {
        return (String::new(), Vec::new());
    }
    let width = rows.iter().map(Vec::len).max().unwrap_or(0).min(32);
    if width == 0 {
        return (String::new(), Vec::new());
    }
    let headers: Vec<String> = rows[0]
        .iter()
        .take(width)
        .enumerate()
        .map(|(index, value)| {
            let value = value.trim();
            if value.is_empty() {
                format!("column_{}", index + 1)
            } else {
                table_cell(value)
            }
        })
        .collect();
    let mut records = Vec::new();
    let mut lines = vec![
        format!("| {} |", headers.join(" | ")),
        format!("|{}", " --- |".repeat(width)),
    ];
    for row in rows.iter().skip(1).take(200) {
        let mut cells: Vec<String> = row
            .iter()
            .take(width)
            .map(|cell| table_cell(cell))
            .collect();
        cells.resize(width, String::new());
        lines.push(format!("| {} |", cells.join(" | ")));
        let record: BTreeMap<String, String> = headers
            .iter()
            .cloned()
            .zip(row.iter().cloned().chain(std::iter::repeat(String::new())))
            .take(width)
            .collect();
        records.push(serde_json::to_value(record).unwrap_or(serde_json::Value::Null));
    }
    (lines.join("\n"), records)
}

fn parse_delimited(body: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = body.chars().peekable();
    while let Some(character) = chars.next() {
        if quoted {
            if character == '"' {
                if chars.peek() == Some(&'"') {
                    cell.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                cell.push(character);
            }
            continue;
        }
        match character {
            '"' if cell.is_empty() => quoted = true,
            c if c == delimiter => {
                row.push(cell.trim().to_string());
                cell.clear();
            }
            '\n' => {
                row.push(cell.trim_end_matches('\r').trim().to_string());
                cell.clear();
                if !row.iter().all(String::is_empty) {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                }
            }
            _ => cell.push(character),
        }
    }
    row.push(cell.trim().to_string());
    if !row.iter().all(String::is_empty) {
        rows.push(row);
    }
    rows
}

fn render_xml(body: &str) -> (String, Vec<serde_json::Value>) {
    let entries = xml_entries(body);
    if entries.is_empty() {
        return (fenced_code("xml", body.trim()), Vec::new());
    }
    let mut lines = Vec::new();
    let mut records = Vec::new();
    for (index, entry) in entries.iter().take(100).enumerate() {
        let title = entry
            .get("title")
            .cloned()
            .unwrap_or_else(|| format!("Entry {}", index + 1));
        lines.push(format!("## {}", escape_inline(&title)));
        if let Some(link) = entry.get("link").filter(|link| !link.is_empty()) {
            lines.push(format!("[link]({})", link_destination(link)));
        }
        for (key, value) in entry {
            if matches!(key.as_str(), "title" | "link") || value.is_empty() {
                continue;
            }
            lines.push(format!("- **{key}**: {value}"));
        }
        lines.push(String::new());
        records.push(serde_json::to_value(entry).unwrap_or(serde_json::Value::Null));
    }
    (lines.join("\n").trim_end().to_string(), records)
}

/// Extract RSS `item` and Atom `entry` elements with their simple child fields.
fn xml_entries(body: &str) -> Vec<BTreeMap<String, String>> {
    use quick_xml::events::Event;

    let mut reader = quick_xml::Reader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut entries = Vec::new();
    let mut entry: Option<BTreeMap<String, String>> = None;
    let mut field: Option<String> = None;
    let mut text = String::new();
    let mut buffer = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(start)) => {
                let name = start.local_name().as_ref().to_ascii_lowercase();
                if matches!(name.as_str(), "item" | "entry") {
                    entry = Some(BTreeMap::new());
                } else if name == "link" {
                    capture_link_attributes(&start, entry.as_mut());
                    if entry.is_some() {
                        field = Some(name);
                        text.clear();
                    }
                } else if entry.is_some()
                    && let Some(field_name) = simple_xml_field(&name)
                {
                    field = Some(field_name.to_string());
                    text.clear();
                }
            }
            Ok(Event::Empty(empty)) => {
                if empty.local_name().as_ref().eq_ignore_ascii_case("link") {
                    capture_link_attributes(&empty, entry.as_mut());
                }
            }
            Ok(Event::Text(value)) if field.is_some() => {
                text.push_str(&crate::engine::util::decode_entities(&value.into_inner()));
            }
            Ok(Event::CData(value)) if field.is_some() => {
                text.push_str(&crate::engine::util::decode_entities(&value.into_inner()));
            }
            Ok(Event::End(end)) => {
                let name = end.local_name().as_ref().to_ascii_lowercase();
                if matches!(name.as_str(), "item" | "entry") {
                    if let Some(entry) = entry.take() {
                        entries.push(entry);
                    }
                } else if field.as_deref() == simple_xml_field(&name) {
                    if let (Some(entry), Some(field_name)) = (entry.as_mut(), field.as_deref()) {
                        entry.insert(field_name.to_string(), crate::content::normalise(&text));
                    }
                    field = None;
                    text.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buffer.clear();
    }
    entries
}

fn capture_link_attributes(
    element: &quick_xml::events::BytesStart<'_>,
    entry: Option<&mut BTreeMap<String, String>>,
) {
    let Some(entry) = entry else {
        return;
    };
    let mut href = None;
    let mut rel = String::new();
    for attribute in element.attributes().flatten() {
        let value = attribute
            .normalized_value(quick_xml::XmlVersion::Explicit1_0)
            .unwrap_or_default()
            .into_owned();
        match attribute.key.local_name().as_ref() {
            "href" => href = Some(value),
            "rel" => rel = value.to_ascii_lowercase(),
            _ => {}
        }
    }
    let Some(href) = href.filter(|href| !href.is_empty()) else {
        return;
    };
    // Atom defaults a missing rel to `alternate`; self links never replace it.
    if rel.is_empty() || rel.split_whitespace().any(|part| part == "alternate") {
        entry.insert("link".into(), href);
    } else {
        entry.entry("link".into()).or_insert(href);
    }
}

fn simple_xml_field(name: &str) -> Option<&'static str> {
    match name {
        "title" => Some("title"),
        "link" => Some("link"),
        "description" => Some("description"),
        "summary" => Some("summary"),
        "content" | "encoded" => Some("content"),
        "published" => Some("published"),
        "updated" => Some("updated"),
        "pubdate" => Some("published"),
        "author" => Some("author"),
        "guid" | "id" => Some("id"),
        "category" => Some("category"),
        _ => None,
    }
}
