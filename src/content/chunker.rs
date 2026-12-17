// SPDX-License-Identifier: AGPL-3.0-or-later
//! Semantic Markdown chunking with exact source offsets and token counts.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::budget::{Tokenizer, count_tokens};

use super::{closes_fence, fence_marker};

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
    heading_path: Arc<[Arc<str>]>,
    kind: ChunkKind,
    token_count: usize,
    heading_end: usize,
    char_start: usize,
    char_end: usize,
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
    let mut blocks = split_oversized(
        markdown,
        parse_blocks(markdown, tokenizer),
        hard_cap,
        tokenizer,
    );
    let mut byte_offset = 0;
    let mut char_offset = 0;
    for block in &mut blocks {
        char_offset += markdown[byte_offset..block.byte_start].chars().count();
        block.char_start = char_offset;
        char_offset += markdown[block.byte_start..block.byte_end].chars().count();
        block.char_end = char_offset;
        byte_offset = block.byte_end;
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    let mut owned_start = 0;
    let mut tokens = 0usize;
    for (index, block) in blocks.iter().enumerate() {
        let boundary = index > 0
            && (blocks[index - 1].byte_end != block.byte_start
                || !Arc::ptr_eq(&blocks[start].heading_path, &block.heading_path));
        if owned_start < index && (boundary || tokens.saturating_add(block.token_count) > target) {
            emit_chunks(
                markdown,
                &blocks[start..index],
                owned_start - start,
                hard_cap,
                tokenizer,
                &mut chunks,
            );
            start = index;
            tokens = 0;
            if !boundary {
                for previous in (owned_start..index).rev() {
                    let count = blocks[previous].token_count;
                    if tokens.saturating_add(count) > overlap
                        || tokens
                            .saturating_add(count)
                            .saturating_add(block.token_count)
                            > hard_cap
                    {
                        break;
                    }
                    tokens += count;
                    start = previous;
                }
            }
            owned_start = index;
        }
        tokens = tokens.saturating_add(block.token_count);
    }
    emit_chunks(
        markdown,
        &blocks[start..],
        owned_start - start,
        hard_cap,
        tokenizer,
        &mut chunks,
    );
    chunks
}

fn emit_chunks(
    markdown: &str,
    blocks: &[Unit],
    overlap: usize,
    hard_cap: usize,
    tokenizer: Tokenizer,
    chunks: &mut Vec<ContentChunk>,
) {
    let (Some(first), Some(last)) = (blocks.first(), blocks.last()) else {
        return;
    };
    let text = &markdown[first.byte_start..last.byte_end];
    let token_count = count_tokens(text, tokenizer);
    if token_count > hard_cap {
        if overlap > 0 {
            emit_chunks(markdown, &blocks[overlap..], 0, hard_cap, tokenizer, chunks);
        } else {
            let mid = blocks.len() / 2;
            debug_assert!(mid > 0, "single units must fit");
            emit_chunks(markdown, &blocks[..mid], 0, hard_cap, tokenizer, chunks);
            emit_chunks(markdown, &blocks[mid..], 0, hard_cap, tokenizer, chunks);
        }
        return;
    }
    let index = chunks.len();
    let kind = if blocks.iter().all(|block| block.kind == first.kind) {
        first.kind
    } else {
        ChunkKind::Mixed
    };
    chunks.push(ContentChunk {
        id: format!("chunk-{index}"),
        index,
        heading_path: first
            .heading_path
            .iter()
            .map(|title| title.to_string())
            .collect(),
        kind,
        char_start: first.char_start,
        char_end: last.char_end,
        token_count,
        text: text.to_string(),
    });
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
    let mut headings: Vec<(usize, Arc<str>)> = Vec::new();
    let mut heading_path: Arc<[Arc<str>]> = Arc::from([]);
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
            headings.push((level, Arc::from(title)));
            heading_path = headings
                .iter()
                .map(|(_, title)| Arc::clone(title))
                .collect();
            index += 1;
        } else if fence_marker(lines[index].text).is_some() {
            kind = ChunkKind::Code;
            let marker = fence_marker(lines[index].text).expect("checked above");
            index += 1;
            while index < lines.len() {
                let closes = closes_fence(lines[index].text, marker);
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
        units.push(Unit {
            byte_start,
            byte_end,
            heading_path: Arc::clone(&heading_path),
            kind,
            token_count: 0,
            heading_end: byte_start,
            char_start: 0,
            char_end: 0,
            heading: is_heading,
        });
    }

    // Separators belong to the preceding block to preserve source offsets.
    for index in 0..units.len().saturating_sub(1) {
        units[index].byte_end = units[index + 1].byte_start;
    }
    if let Some(last) = units.last_mut() {
        last.byte_end = markdown.len();
    }
    if let Some(first) = units.first_mut() {
        first.byte_start = 0;
        first.heading_end = 0;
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
            let mut unit = units[index].clone();
            unit.token_count = count_tokens(&markdown[unit.byte_start..unit.byte_end], tokenizer);
            merged.push(unit);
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
            heading_end: units[end].byte_start,
            char_start: 0,
            char_end: 0,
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

fn heading<'a>(line: &Line<'a>) -> Option<(usize, &'a str)> {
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
    (!title.is_empty()).then_some((level, title))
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
            if unit.token_count <= hard_cap {
                return vec![unit];
            }
            let mut pieces = Vec::new();
            if unit.heading_end > unit.byte_start {
                let mut heading = unit.clone();
                heading.byte_end = unit.heading_end;
                heading.kind = ChunkKind::Prose;
                split_unit(markdown, heading, hard_cap, tokenizer, &mut pieces);
                let mut content = unit;
                content.byte_start = content.heading_end;
                split_unit(markdown, content, hard_cap, tokenizer, &mut pieces);
            } else {
                split_unit(markdown, unit, hard_cap, tokenizer, &mut pieces);
            }
            pieces
        })
        .collect()
}

fn split_unit(
    markdown: &str,
    unit: Unit,
    hard_cap: usize,
    tokenizer: Tokenizer,
    pieces: &mut Vec<Unit>,
) {
    let text = &markdown[unit.byte_start..unit.byte_end];
    let mut emit = |start, end, token_count| {
        pieces.push(Unit {
            byte_start: unit.byte_start + start,
            byte_end: unit.byte_start + end,
            token_count,
            ..unit.clone()
        });
    };
    let count = count_tokens(text, tokenizer);
    if count <= hard_cap {
        emit(0, text.len(), count);
        return;
    }
    let mut piece_start = 0;
    let mut piece_tokens = 0usize;
    let mut flush = |start, end| {
        split_token_span(text, start, end, hard_cap, tokenizer, &mut emit);
    };
    for line in lines(text) {
        let line_tokens = count_tokens(line.text, tokenizer);
        if line_tokens > hard_cap {
            flush(piece_start, line.start);
            flush(line.start, line.end);
            piece_start = line.end;
            piece_tokens = 0;
        } else if piece_tokens.saturating_add(line_tokens) > hard_cap {
            flush(piece_start, line.start);
            piece_start = line.start;
            piece_tokens = line_tokens;
        } else {
            piece_tokens += line_tokens;
        }
    }
    flush(piece_start, text.len());
}

fn split_token_span(
    text: &str,
    start: usize,
    end: usize,
    cap: usize,
    tokenizer: Tokenizer,
    emit: &mut impl FnMut(usize, usize, usize),
) {
    if start == end {
        return;
    }
    let encoding = tokenizer.encoding();
    let tokens = encoding.encode(&text[start..end]);
    if tokens.len() <= cap {
        emit(start, end, tokens.len());
        return;
    }
    let (mut offset, mut piece_start) = (start, start);
    for group in tokens.chunks(cap) {
        offset += encoding.decode(group).len();
        let mut boundary = offset;
        while !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        fit_token_span(text, piece_start, boundary, cap, tokenizer, emit);
        piece_start = boundary;
    }
}

fn fit_token_span(
    text: &str,
    start: usize,
    end: usize,
    cap: usize,
    tokenizer: Tokenizer,
    emit: &mut impl FnMut(usize, usize, usize),
) {
    if start == end {
        return;
    }
    let span = &text[start..end];
    let count = count_tokens(span, tokenizer);
    if count <= cap {
        emit(start, end, count);
    } else {
        let mut mid = span.len() / 2;
        while !span.is_char_boundary(mid) {
            mid -= 1;
        }
        if mid == 0 {
            mid = span.chars().next().expect("nonempty span").len_utf8();
        }
        // A scalar that costs more than the entire cap cannot form a chunk.
        if mid < span.len() {
            fit_token_span(text, start, start + mid, cap, tokenizer, emit);
            fit_token_span(text, start + mid, end, cap, tokenizer, emit);
        }
    }
}
