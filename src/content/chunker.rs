// SPDX-License-Identifier: AGPL-3.0-or-later
//! Semantic Markdown chunking with exact source offsets and token counts.

use serde::{Deserialize, Serialize};

use crate::budget::{Tokenizer, count_tokens, truncate_to_tokens};

/// The dominant structural kind of a chunk.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkKind {
    Prose,
    Code,
    Table,
    List,
    Mixed,
}

/// One semantic slice of a Markdown document.
///
/// `char_start` and `char_end` are Unicode scalar-value offsets into the input
/// Markdown. `text` is the exact input span between those positions, including
/// any overlap with the next chunk.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ContentChunk {
    pub id: String,
    pub index: usize,
    pub heading_path: Vec<String>,
    pub kind: ChunkKind,
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
    pub token_count: usize,
}

#[derive(Clone)]
struct Unit {
    byte_start: usize,
    byte_end: usize,
    heading_path: Vec<String>,
    kind: ChunkKind,
    token_count: usize,
    /// Token count of the block without any merged heading prefix.
    protected_tokens: usize,
    heading: bool,
}

struct Line<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

/// Chunks Markdown without splitting ordinary fenced code blocks or tables.
///
/// Blocks are packed toward `target_tokens`; twice that target is the hard cap
/// for one block. Only a block beyond the hard cap is split, preferring line
/// boundaries and never splitting UTF-8 characters.
pub fn chunk_markdown(
    markdown: &str,
    target_tokens: usize,
    overlap_tokens: usize,
    tokenizer: Tokenizer,
) -> Vec<ContentChunk> {
    let target = target_tokens.max(1);
    let overlap = overlap_tokens.min(target.saturating_sub(1));
    let hard_cap = target.saturating_mul(2).max(1);
    let blocks = split_oversized(
        markdown,
        parse_blocks(markdown, tokenizer),
        hard_cap,
        tokenizer,
    );
    if blocks.is_empty() {
        return Vec::new();
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut tokens = 0usize;
    for index in 0..blocks.len() {
        let heading_boundary =
            start < index && blocks[index].heading_path != blocks[start].heading_path;
        if start < index && (heading_boundary || tokens + blocks[index].token_count > target) {
            ranges.push((start, index));
            let mut overlap_start = index;
            if !heading_boundary {
                let mut overlap_count = 0usize;
                for previous in (start..index).rev() {
                    let count = blocks[previous].token_count;
                    if overlap_count + count > overlap {
                        break;
                    }
                    overlap_count += count;
                    overlap_start = previous;
                }
            }
            start = overlap_start;
            tokens = (start..index).map(|unit| blocks[unit].token_count).sum();
        }
        if start == index {
            tokens = 0;
        }
        tokens += blocks[index].token_count;
    }
    if start < blocks.len() {
        ranges.push((start, blocks.len()));
    }
    ranges.dedup();

    ranges
        .into_iter()
        .enumerate()
        .map(|(index, (first, last))| {
            let byte_start = blocks[first].byte_start;
            let byte_end = blocks[last - 1].byte_end;
            let text = markdown[byte_start..byte_end].to_string();
            let mut kinds = blocks[first..last].iter().map(|unit| unit.kind);
            let first_kind = kinds.next().unwrap_or(ChunkKind::Prose);
            let kind = if kinds.all(|kind| kind == first_kind) {
                first_kind
            } else {
                ChunkKind::Mixed
            };
            ContentChunk {
                id: format!("chunk-{index}"),
                index,
                heading_path: blocks[first].heading_path.clone(),
                kind,
                char_start: markdown[..byte_start].chars().count(),
                char_end: markdown[..byte_end].chars().count(),
                token_count: count_tokens(&text, tokenizer),
                text,
            }
        })
        .collect()
}

/// Extracts the main HTML content as Markdown, then chunks it with `cl100k_base`.
pub fn chunk_html(
    html: &scraper::Html,
    base: Option<&url::Url>,
    max_chars: usize,
    target_tokens: usize,
    overlap_tokens: usize,
) -> Vec<ContentChunk> {
    let markdown = crate::content::main_markdown(html, base, max_chars);
    chunk_markdown(
        &markdown,
        target_tokens,
        overlap_tokens,
        Tokenizer::Cl100kBase,
    )
}

fn parse_blocks(markdown: &str, tokenizer: Tokenizer) -> Vec<Unit> {
    let lines = lines(markdown);
    let mut units = Vec::new();
    let mut headings: Vec<(usize, String)> = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        if lines[index].text.trim().is_empty() {
            index += 1;
            continue;
        }
        let start_index = index;
        let mut kind = ChunkKind::Prose;
        let mut is_heading = false;
        if let Some((level, title)) = heading(&lines[index]) {
            is_heading = true;
            headings.retain(|(existing, _)| *existing < level);
            headings.push((level, title));
            index += 1;
        } else if fence_marker(lines[index].text).is_some() {
            kind = ChunkKind::Code;
            let marker = fence_marker(lines[index].text).expect("checked above");
            index += 1;
            while index < lines.len() {
                let closes = fence_marker(lines[index].text)
                    .is_some_and(|closing| closing.0 == marker.0 && closing.1 >= marker.1);
                index += 1;
                if closes {
                    break;
                }
            }
        } else if table_start(&lines, index) {
            kind = ChunkKind::Table;
            while index < lines.len() && table_row(lines[index].text) {
                index += 1;
            }
        } else if list_start(lines[index].text) {
            kind = ChunkKind::List;
            while index < lines.len() {
                let text = lines[index].text;
                if list_start(text) || (text.starts_with([' ', '\t']) && !text.trim().is_empty()) {
                    index += 1;
                } else {
                    break;
                }
            }
        } else {
            index += 1;
            while index < lines.len()
                && !lines[index].text.trim().is_empty()
                && heading(&lines[index]).is_none()
                && fence_marker(lines[index].text).is_none()
                && !table_start(&lines, index)
                && !list_start(lines[index].text)
            {
                index += 1;
            }
        }
        let byte_start = lines[start_index].start;
        let byte_end = lines[index - 1].end;
        let text = &markdown[byte_start..byte_end];
        units.push(Unit {
            byte_start,
            byte_end,
            heading_path: headings.iter().map(|(_, title)| title.clone()).collect(),
            kind,
            token_count: count_tokens(text, tokenizer),
            protected_tokens: count_tokens(text, tokenizer),
            heading: is_heading,
        });
    }

    // Blank separator lines belong to the preceding block so concatenating
    // adjacent chunks reproduces the input byte-for-byte.
    for index in 0..units.len().saturating_sub(1) {
        let next_start = units[index + 1].byte_start;
        units[index].byte_end = next_start;
        units[index].token_count = count_tokens(
            &markdown[units[index].byte_start..units[index].byte_end],
            tokenizer,
        );
    }
    if let Some(last) = units.last_mut() {
        last.byte_end = markdown.len();
        last.token_count = count_tokens(&markdown[last.byte_start..last.byte_end], tokenizer);
    }
    if let Some(first) = units.first_mut() {
        first.byte_start = 0;
    }
    merge_heading_prefixes(markdown, units, tokenizer)
}

/// Keep headings with the section they introduce rather than at the end of
/// the previous section's chunk.
fn merge_heading_prefixes(markdown: &str, units: Vec<Unit>, tokenizer: Tokenizer) -> Vec<Unit> {
    let mut merged = Vec::new();
    let mut index = 0usize;
    while index < units.len() {
        if !units[index].heading || index + 1 >= units.len() {
            merged.push(units[index].clone());
            index += 1;
            continue;
        }
        let mut end = index;
        while end + 1 < units.len() && units[end + 1].heading {
            end += 1;
        }
        if end + 1 < units.len() {
            end += 1;
        }
        let byte_start = units[index].byte_start;
        let byte_end = units[end].byte_end;
        merged.push(Unit {
            byte_start,
            byte_end,
            heading_path: units[end].heading_path.clone(),
            kind: units[end].kind,
            token_count: count_tokens(&markdown[byte_start..byte_end], tokenizer),
            protected_tokens: units[end].token_count,
            heading: false,
        });
        index = end + 1;
    }
    merged
}

fn lines(markdown: &str) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (index, character) in markdown.char_indices() {
        if character == '\n' {
            out.push(Line {
                start,
                end: index + 1,
                text: &markdown[start..index + 1],
            });
            start = index + 1;
        }
    }
    if start < markdown.len() {
        out.push(Line {
            start,
            end: markdown.len(),
            text: &markdown[start..],
        });
    }
    out
}

fn heading(line: &Line<'_>) -> Option<(usize, String)> {
    let text = line.text.trim_end_matches(['\r', '\n']);
    let leading = text.bytes().take_while(|byte| *byte == b' ').count();
    if leading > 3 {
        return None;
    }
    let text = &text[leading..];
    let level = text.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) || !text[level..].starts_with(' ') {
        return None;
    }
    let title = text[level..].trim().trim_end_matches('#').trim();
    (!title.is_empty()).then_some((level, title.to_string()))
}

fn fence_marker(text: &str) -> Option<(char, usize)> {
    let text = text.trim_start();
    let mut chars = text.chars();
    let marker = chars.next()?;
    if !matches!(marker, '`' | '~') {
        return None;
    }
    let count = text
        .chars()
        .take_while(|character| *character == marker)
        .count();
    (count >= 3).then_some((marker, count))
}

fn table_start(lines: &[Line<'_>], index: usize) -> bool {
    let text = lines[index].text.trim();
    if !table_row(text) {
        return false;
    }
    text.trim_start().starts_with('|')
        || lines
            .get(index + 1)
            .is_some_and(|next| table_separator(next.text))
}

fn table_row(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty() && text.contains('|')
}

fn table_separator(text: &str) -> bool {
    let text = text.trim().trim_matches('|').trim();
    !text.is_empty()
        && text.split('|').all(|cell| {
            let cell = cell.trim();
            cell.len() >= 3
                && cell.bytes().all(|byte| matches!(byte, b'-' | b':' | b' '))
                && cell.bytes().filter(|byte| *byte == b'-').count() >= 3
        })
}

fn list_start(text: &str) -> bool {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1].is_ascii_whitespace()
    {
        return true;
    }
    let digits = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    digits > 0
        && bytes.len() > digits + 1
        && matches!(bytes[digits], b'.' | b')')
        && bytes[digits + 1].is_ascii_whitespace()
}

fn split_oversized(
    markdown: &str,
    units: Vec<Unit>,
    hard_cap: usize,
    tokenizer: Tokenizer,
) -> Vec<Unit> {
    units
        .into_iter()
        .flat_map(|unit| {
            if unit.token_count <= hard_cap
                || (matches!(unit.kind, ChunkKind::Code | ChunkKind::Table)
                    && unit.protected_tokens <= hard_cap)
            {
                return vec![unit];
            }
            split_unit(markdown, unit, hard_cap, tokenizer)
        })
        .collect()
}

fn split_unit(markdown: &str, unit: Unit, hard_cap: usize, tokenizer: Tokenizer) -> Vec<Unit> {
    // Splitting is the exceptional path: ordinary code fences and tables stay
    // whole, but an unbounded single block must not create an unbounded chunk.
    let text = &markdown[unit.byte_start..unit.byte_end];
    let mut ranges = Vec::new();
    let mut piece_start = 0usize;
    let mut piece_tokens = 0usize;
    for line in lines(text) {
        let line_tokens = count_tokens(line.text, tokenizer);
        if line_tokens > hard_cap {
            if piece_start < line.start {
                ranges.push((piece_start, line.start));
            }
            ranges.extend(
                split_long_line(line.text, hard_cap, tokenizer)
                    .into_iter()
                    .map(|(start, end)| (line.start + start, line.start + end)),
            );
            piece_start = line.end;
            piece_tokens = 0;
        } else if piece_start < line.start && piece_tokens + line_tokens > hard_cap {
            ranges.push((piece_start, line.start));
            piece_start = line.start;
            piece_tokens = line_tokens;
        } else {
            piece_tokens += line_tokens;
        }
    }
    if piece_start < text.len() {
        ranges.push((piece_start, text.len()));
    }
    if ranges.is_empty() {
        ranges.push((0, text.len()));
    }
    ranges
        .into_iter()
        .filter(|(start, end)| end > start)
        .map(|(start, end)| {
            let byte_start = unit.byte_start + start;
            let byte_end = unit.byte_start + end;
            Unit {
                byte_start,
                byte_end,
                heading_path: unit.heading_path.clone(),
                kind: unit.kind,
                token_count: count_tokens(&markdown[byte_start..byte_end], tokenizer),
                protected_tokens: count_tokens(&markdown[byte_start..byte_end], tokenizer),
                heading: unit.heading,
            }
        })
        .collect()
}

fn split_long_line(text: &str, hard_cap: usize, tokenizer: Tokenizer) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let remaining = &text[start..];
        if count_tokens(remaining, tokenizer) <= hard_cap {
            ranges.push((start, text.len()));
            break;
        }
        let (cut, _, _) = truncate_to_tokens(remaining, hard_cap, tokenizer);
        let mut width = cut.len();
        if width == 0 || width == remaining.len() {
            // A pathological boundary choice must still make progress without
            // cutting inside a Unicode scalar value.
            width = remaining
                .char_indices()
                .nth(1)
                .map(|(index, _)| index)
                .unwrap_or(remaining.len());
        }
        ranges.push((start, start + width));
        start += width;
    }
    ranges
}
