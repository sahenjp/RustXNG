// SPDX-License-Identifier: AGPL-3.0-or-later
//! Structured rendering of non-HTML text documents as Markdown.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};

use serde::de::{self, DeserializeSeed, IgnoredAny, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{code_fence, utf8_prefix};

const MAX_STRUCTURED_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_FIELD_BYTES: usize = 4096;
const MAX_RECORDS: usize = 200;
const MAX_COLUMNS: usize = 32;
const MAX_XML_ENTRIES: usize = 100;
const MAX_XML_DEPTH: usize = 128;
const MAX_JSON_NODES: usize = 8192;

/// A Markdown rendering of a non-HTML document plus its extracted records.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RenderedDocument {
    pub media_type: String,
    pub markdown: String,
    pub records: Vec<Value>,
    pub truncated: bool,
}

struct Output {
    text: String,
    chars_left: usize,
    truncated: bool,
}

impl Output {
    fn new(max_chars: usize) -> Self {
        Self {
            text: String::new(),
            chars_left: max_chars,
            truncated: false,
        }
    }

    fn push(&mut self, text: &str) {
        if self.truncated {
            return;
        }
        let bounded = byte_prefix(text, MAX_OUTPUT_BYTES.saturating_sub(self.text.len()));
        let prefix = utf8_prefix(bounded, self.chars_left);
        self.chars_left -= prefix.chars().count();
        self.text.push_str(prefix);
        self.truncated = prefix.len() < text.len();
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
        self.push(text);
        if self.truncated {
            return Err(io::Error::other("document output limit"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn byte_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Renders a structured text document as Markdown, best-effort for malformed input.
pub fn render_document(media_type: &str, body: &str, max_chars: usize) -> RenderedDocument {
    let media_type = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let bounded = byte_prefix(body, MAX_STRUCTURED_BYTES);
    let input_clipped = bounded.len() < body.len();
    let mut output = Output::new(max_chars.saturating_add(1));
    let (records, clipped) = match media_type.as_str() {
        "application/json" => render_json(bounded, input_clipped, &mut output),
        _ if media_type.ends_with("+json") => render_json(bounded, input_clipped, &mut output),
        "text/csv" => render_delimited(bounded, ',', &mut output, input_clipped),
        "text/tab-separated-values" | "text/tsv" => {
            render_delimited(bounded, '\t', &mut output, input_clipped)
        }
        "application/xml" | "text/xml" => render_xml(bounded, &mut output, input_clipped),
        _ if media_type.ends_with("+xml") => render_xml(bounded, &mut output, input_clipped),
        _ => {
            output.push(body);
            (Vec::new(), false)
        }
    };
    let truncated = clipped
        || output.truncated
        || utf8_prefix(&output.text, max_chars).len() < output.text.len();
    let markdown = super::finish_markdown(&output.text, max_chars, output.truncated);
    RenderedDocument {
        media_type,
        markdown,
        records,
        truncated,
    }
}

fn table_cell(value: &str) -> String {
    super::normalise(value).replace('|', "\\|")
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

fn push_fenced(language: &str, body: &str, output: &mut Output) {
    let body = byte_prefix(body, MAX_OUTPUT_BYTES);
    let body = utf8_prefix(body, output.chars_left);
    let fence = code_fence(body);
    output.push(&fence);
    output.push(language);
    output.push("\n");
    output.push(body);
    output.push("\n");
    output.push(&fence);
}

fn render_json(body: &str, input_clipped: bool, output: &mut Output) -> (Vec<Value>, bool) {
    let mut budget = JsonBudget {
        nodes: MAX_JSON_NODES,
        clipped: false,
    };
    let mut reader = serde_json::Deserializer::from_str(body);
    let value = if input_clipped {
        None
    } else {
        (&mut budget)
            .deserialize(&mut reader)
            .ok()
            .filter(|_| reader.end().is_ok())
    };
    let Some(value) = value else {
        push_fenced("json", body.trim(), output);
        return (Vec::new(), input_clipped);
    };
    let mut pretty = Output::new(output.chars_left);
    let _ = serde_json::to_writer_pretty(&mut pretty, &value);
    push_fenced("json", &pretty.text, output);
    (json_records(value), budget.clipped || pretty.truncated)
}

struct JsonBudget {
    nodes: usize,
    clipped: bool,
}

impl<'de> DeserializeSeed<'de> for &mut JsonBudget {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        self.nodes -= 1;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut JsonBudget {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        let clipped = byte_prefix(value, MAX_FIELD_BYTES);
        self.clipped |= clipped.len() < value.len();
        Ok(clipped.into())
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while items.len() < MAX_RECORDS && self.nodes > 0 {
            let Some(item) = seq.next_element_seed(&mut *self)? else {
                return Ok(items.into());
            };
            items.push(item);
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {
            self.clipped = true;
        }
        Ok(items.into())
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        let mut count = 0;
        while let Some(key) = map.next_key::<String>()? {
            if count < MAX_RECORDS && self.nodes > 0 && key.len() <= MAX_FIELD_BYTES {
                fields.insert(key, map.next_value_seed(&mut *self)?);
            } else {
                self.clipped = true;
                map.next_value::<IgnoredAny>()?;
            }
            count += 1;
        }
        Ok(fields.into())
    }
}

fn json_records(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.into_iter().filter(Value::is_object).collect(),
        Value::Object(mut map) => {
            let record_key = map.iter().find_map(|(key, value)| {
                value
                    .as_array()
                    .filter(|items| !items.is_empty() && items.iter().all(Value::is_object))
                    .map(|_| key.clone())
            });
            if let Some(key) = record_key
                && let Some(Value::Array(items)) = map.remove(&key)
            {
                return items;
            }
            vec![Value::Object(map)]
        }
        _ => Vec::new(),
    }
}

fn render_delimited(
    body: &str,
    delimiter: char,
    output: &mut Output,
    input_clipped: bool,
) -> (Vec<Value>, bool) {
    let (rows, truncated) = parse_delimited(body, delimiter);
    let truncated = truncated || input_clipped;
    let Some(first) = rows.first() else {
        return (Vec::new(), truncated);
    };
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut used = HashSet::new();
    let headers: Vec<String> = (0..width)
        .map(|index| {
            let label = first
                .get(index)
                .map(|cell| super::normalise(cell))
                .filter(|cell| !cell.is_empty())
                .unwrap_or_else(|| format!("column_{}", index + 1));
            let mut header = label.clone();
            let mut suffix = 2;
            while !used.insert(header.clone()) {
                header = format!("{label}_{suffix}");
                suffix += 1;
            }
            header
        })
        .collect();
    push_table_row(headers.iter().map(String::as_str), output);
    output.push(&format!("\n|{}", " --- |".repeat(width)));
    let records = rows
        .into_iter()
        .skip(1)
        .map(|mut row| {
            row.resize(width, String::new());
            if !output.truncated {
                output.push("\n");
                push_table_row(row.iter().map(String::as_str), output);
            }
            Value::Object(
                headers
                    .iter()
                    .cloned()
                    .zip(row.into_iter().map(Value::String))
                    .collect(),
            )
        })
        .collect();
    (records, truncated)
}

fn push_table_row<'a>(cells: impl Iterator<Item = &'a str>, output: &mut Output) {
    output.push("|");
    for cell in cells {
        if output.truncated {
            break;
        }
        output.push(" ");
        output.push(&table_cell(cell));
        output.push(" |");
    }
}

fn parse_delimited(body: &str, delimiter: char) -> (Vec<Vec<String>>, bool) {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut truncated = false;
    let mut quoted = false;
    let mut at_start = true;
    let mut field_clipped = false;
    let mut column = 0;
    let mut chars = body.chars().peekable();
    while let Some(mut character) = chars.next() {
        if quoted && character == '"' {
            if chars.next_if_eq(&'"').is_none() {
                quoted = false;
                continue;
            }
            character = '"';
        } else if !quoted {
            if character == '"' && at_start {
                quoted = true;
                at_start = false;
                continue;
            }
            if character == delimiter || character == '\n' {
                if column < MAX_COLUMNS {
                    row.push(cell.trim().to_string());
                }
                cell.clear();
                field_clipped = false;
                at_start = true;
                if character == delimiter {
                    column += 1;
                    truncated |= column >= MAX_COLUMNS;
                } else {
                    column = 0;
                    if row.iter().any(|cell| !cell.is_empty()) {
                        if rows.len() > MAX_RECORDS {
                            return (rows, true);
                        }
                        rows.push(std::mem::take(&mut row));
                    }
                    row.clear();
                }
                continue;
            }
        }
        at_start = false;
        if column < MAX_COLUMNS && !field_clipped {
            if cell.len() + character.len_utf8() <= MAX_FIELD_BYTES {
                cell.push(character);
            } else {
                truncated = true;
                field_clipped = true;
            }
        }
    }
    if column < MAX_COLUMNS {
        row.push(cell.trim().to_string());
    }
    if row.iter().any(|cell| !cell.is_empty()) {
        if rows.len() > MAX_RECORDS {
            truncated = true;
        } else {
            rows.push(row);
        }
    }
    (rows, truncated)
}

fn render_xml(body: &str, output: &mut Output, input_clipped: bool) -> (Vec<Value>, bool) {
    let (entries, truncated) = xml_entries(body);
    let truncated = truncated || input_clipped;
    if entries.is_empty() {
        push_fenced("xml", body.trim(), output);
    }
    let records = entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            if !output.truncated {
                if index > 0 {
                    output.push("\n\n");
                }
                let title = entry.get("title").map(String::as_str);
                let fallback;
                let title = if let Some(title) = title {
                    title
                } else {
                    fallback = format!("Entry {}", index + 1);
                    &fallback
                };
                output.push(&format!("## {}", escape_inline(title)));
                if let Some(link) = entry.get("link") {
                    output.push(&format!("\n[link]({})", link_destination(link)));
                }
                for (key, value) in &entry {
                    if output.truncated {
                        break;
                    }
                    if !matches!(*key, "title" | "link") && !value.is_empty() {
                        output.push(&format!("\n- **{key}**: {value}"));
                    }
                }
            }
            Value::Object(
                entry
                    .into_iter()
                    .map(|(key, value)| (key.into(), value.into()))
                    .collect(),
            )
        })
        .collect();
    (records, truncated)
}

type XmlEntry = BTreeMap<&'static str, String>;

struct XmlField {
    name: &'static str,
    depth: usize,
    text: String,
    clipped: bool,
}

impl XmlField {
    fn push(&mut self, value: &str) {
        if !self.clipped {
            let prefix = byte_prefix(value, MAX_FIELD_BYTES - self.text.len());
            self.text.push_str(prefix);
            self.clipped = prefix.len() < value.len();
        }
    }
}

fn xml_entries(body: &str) -> (Vec<XmlEntry>, bool) {
    use quick_xml::events::Event;

    let mut reader = quick_xml::Reader::from_str(body);
    let mut entries = Vec::new();
    let mut entry: Option<(usize, XmlEntry)> = None;
    let mut field: Option<XmlField> = None;
    let mut depth = 0;
    let mut clipped = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return (entries, true);
                }
                let local = start.local_name();
                let name = local.as_ref();
                if entry.is_none() && is_xml_entry(name) {
                    if entries.len() == MAX_XML_ENTRIES {
                        return (entries, true);
                    }
                    entry = Some((depth, BTreeMap::new()));
                } else if let Some((entry_depth, entry)) = &mut entry
                    && depth == *entry_depth + 1
                    && let Some(name) = simple_xml_field(name)
                {
                    let has_href =
                        name == "link" && capture_link_attributes(&start, entry, &mut clipped);
                    if !has_href {
                        field = Some(XmlField {
                            name,
                            depth,
                            text: String::new(),
                            clipped: false,
                        });
                    }
                }
            }
            Ok(Event::Empty(empty)) => {
                let local = empty.local_name();
                if let Some((entry_depth, entry)) = &mut entry {
                    if depth == *entry_depth && local.as_ref().eq_ignore_ascii_case("link") {
                        capture_link_attributes(&empty, entry, &mut clipped);
                    }
                } else if is_xml_entry(local.as_ref()) {
                    if entries.len() == MAX_XML_ENTRIES {
                        return (entries, true);
                    }
                    entries.push(BTreeMap::new());
                }
            }
            Ok(Event::Text(value)) => {
                if let Some(field) = &mut field {
                    field.push(value.as_ref());
                }
            }
            Ok(Event::CData(value)) => {
                if let Some(field) = &mut field {
                    field.push(value.as_ref());
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if let Some(field) = &mut field {
                    if let Ok(Some(ch)) = reference.resolve_char_ref() {
                        field.push(ch.encode_utf8(&mut [0; 4]));
                    } else {
                        let name = reference.as_ref();
                        if let Some(value) = quick_xml::escape::resolve_xml_entity(name) {
                            field.push(value);
                        } else {
                            field.push("&");
                            field.push(name);
                            field.push(";");
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                if field.as_ref().is_some_and(|field| field.depth == depth)
                    && let Some(field) = field.take()
                    && let Some((_, entry)) = &mut entry
                {
                    clipped |= field.clipped;
                    let text = super::normalise(&field.text);
                    if !text.is_empty() {
                        entry.insert(field.name, text);
                    }
                }
                if entry
                    .as_ref()
                    .is_some_and(|(entry_depth, _)| *entry_depth == depth)
                    && let Some((_, entry)) = entry.take()
                {
                    entries.push(entry);
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    (entries, clipped)
}

fn is_xml_entry(name: &str) -> bool {
    name.eq_ignore_ascii_case("item") || name.eq_ignore_ascii_case("entry")
}

fn capture_link_attributes(
    element: &quick_xml::events::BytesStart<'_>,
    entry: &mut XmlEntry,
    clipped: &mut bool,
) -> bool {
    let mut href = None;
    let mut alternate = true;
    for attribute in element.attributes().flatten() {
        let key = attribute.key.local_name();
        if !matches!(key.as_ref(), "href" | "rel") {
            continue;
        }
        if attribute.value.len() > MAX_FIELD_BYTES {
            *clipped = true;
            continue;
        }
        let value = attribute
            .normalized_value(quick_xml::XmlVersion::Explicit1_0)
            .unwrap_or_default();
        if key.as_ref() == "href" {
            href = Some(value.into_owned());
        } else {
            alternate = value.is_empty()
                || value
                    .split_whitespace()
                    .any(|part| part.eq_ignore_ascii_case("alternate"));
        }
    }
    let Some(href) = href.filter(|href| !href.is_empty()) else {
        return false;
    };
    if alternate {
        entry.insert("link", href);
    } else {
        entry.entry("link").or_insert(href);
    }
    true
}

fn simple_xml_field(name: &str) -> Option<&'static str> {
    if name.len() > "description".len() {
        return None;
    }
    match name.to_ascii_lowercase().as_str() {
        "title" => Some("title"),
        "link" => Some("link"),
        "description" => Some("description"),
        "summary" => Some("summary"),
        "content" | "encoded" => Some("content"),
        "published" | "pubdate" => Some("published"),
        "updated" => Some("updated"),
        "author" => Some("author"),
        "guid" | "id" => Some("id"),
        "category" => Some("category"),
        _ => None,
    }
}
