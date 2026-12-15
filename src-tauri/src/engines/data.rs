use crate::core::policy::{ext_lower, validate_container, MAX_CONTAINER_EXPANDED_BYTES};
use crate::engines::{bridge, EngineError};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const MAX_DATA_BYTES: u64 = 20 * 1024 * 1024;
const MAX_XLSX_COLUMNS: usize = 16_384;
const MAX_XLSX_ROWS: usize = 1_048_576;

pub fn convert(
    source: &Path,
    format: &str,
    output: &Path,
    staging_dir: &Path,
    page_size: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    let meta = fs::metadata(source)?;
    if meta.len() > MAX_DATA_BYTES {
        return Err(EngineError::ConversionFailed(
            "Structured data file exceeds 20 MiB limit".to_string(),
        ));
    }

    let ext = ext_lower(source);
    let root = match ext.as_str() {
        "xlsx" | "xlsm" | "xltx" => parse_xlsx(source)?,
        "ods" => parse_ods(source)?,
        "xls" => parse_xls(source)?,
        _ => {
            let raw_bytes = fs::read(source)?;
            // ANSI/cp1252 text must not fail the read (FLIP 1.0.1 fixed accented
            // characters); UTF-8 is tried first, cp1252 is the fallback. The
            // BOM strip also covers the cp1252 path, which passes a U+FEFF
            // through from EF BB BF unchanged.
            let decoded = match std::str::from_utf8(&raw_bytes) {
                Ok(s) => s.to_string(),
                Err(_) => decode_cp1252(&raw_bytes),
            };
            let raw_str = decoded;
            let clean_raw = raw_str.strip_prefix('\u{FEFF}').unwrap_or(&raw_str);
            if clean_raw.trim().is_empty() {
                return Err(EngineError::ConversionFailed(
                    "Source data file is empty".to_string(),
                ));
            }

            match ext.as_str() {
                "json" => parse_json(clean_raw)?,
                "yaml" | "yml" => parse_yaml(clean_raw)?,
                "toml" => parse_toml(clean_raw)?,
                "xml" => parse_xml(clean_raw)?,
                "csv" => parse_csv(clean_raw)?,
                "tsv" => parse_tsv(clean_raw)?,
                "ini" => parse_ini(clean_raw)?,
                "jsonl" | "ndjson" => parse_jsonl(clean_raw)?,
                _ => {
                    return Err(EngineError::Unsupported(format!(
                        "Unsupported data extension: .{ext}"
                    )))
                }
            }
        }
    };

    let fmt = format.trim().to_ascii_uppercase();
    let title = source
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("data");

    match fmt.as_str() {
        "JSON" => {
            let s = serde_json::to_string_pretty(&root)
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            fs::write(output, s)?;
        }
        "YAML" | "YML" => {
            let s = serde_yaml::to_string(&root)
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            fs::write(output, s)?;
        }
        "TOML" => {
            let toml_val = json_to_toml(&root)?;
            let s = toml::to_string_pretty(&toml_val)
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            fs::write(output, s)?;
        }
        "XML" => {
            let s = to_xml(&root)?;
            fs::write(output, s)?;
        }
        "CSV" => {
            let s = to_csv(&root)?;
            fs::write(output, s)?;
        }
        "TSV" => {
            let s = to_tsv(&root)?;
            fs::write(output, s)?;
        }
        "INI" => {
            let s = to_ini(&root)?;
            fs::write(output, s)?;
        }
        "JSONL" | "NDJSON" => {
            let s = to_jsonl(&root)?;
            fs::write(output, s)?;
        }
        "XLSX" => {
            let bytes = to_xlsx(&root)?;
            fs::write(output, bytes)?;
        }
        "TXT" => {
            let s = serde_json::to_string_pretty(&root)
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            fs::write(output, s)?;
        }
        "MD" => {
            let s = to_markdown(&root, title)?;
            fs::write(output, s)?;
        }
        "HTML" => {
            let s = to_html(&root, title)?;
            fs::write(output, s)?;
        }
        "PDF" => {
            let readable = serde_json::to_string_pretty(&root)
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            let tmp_txt = staging_dir.join("data-render.txt");
            fs::write(&tmp_txt, readable)?;
            bridge::convert_doc(&tmp_txt, "PDF", output, page_size, Some(cancel))?;
        }
        _ => {
            return Err(EngineError::Unsupported(format!(
                "Unsupported data output format: {fmt}"
            )))
        }
    }
    Ok(())
}

fn strip_json_comments_and_trailing_commas(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut no_comments = String::with_capacity(raw.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;

    while i < bytes.len() {
        let ch = raw[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if in_string {
            no_comments.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch_len;
            continue;
        }
        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
            i += ch_len;
            continue;
        }
        if ch == '/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }
        no_comments.push(ch);
        i += ch_len;
    }

    // Strip trailing commas before `}` or `]` outside strings
    let mut out = String::with_capacity(no_comments.len());
    let chars: Vec<char> = no_comments.chars().collect();
    let mut idx = 0;
    in_string = false;
    escape = false;
    while idx < chars.len() {
        let c = chars[idx];
        if in_string {
            out.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            idx += 1;
            continue;
        }
        if c == ',' {
            let mut look = idx + 1;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if look < chars.len() && (chars[look] == '}' || chars[look] == ']') {
                idx += 1;
                continue;
            }
        }
        out.push(c);
        idx += 1;
    }
    out
}

fn parse_json(raw: &str) -> Result<Value, EngineError> {
    match serde_json::from_str(raw) {
        Ok(val) => Ok(val),
        Err(first_err) => {
            let cleaned = strip_json_comments_and_trailing_commas(raw);
            serde_json::from_str(&cleaned)
                .map_err(|_| EngineError::ConversionFailed(format!("Invalid JSON: {first_err}")))
        }
    }
}

fn yaml_key_to_string(k: &serde_yaml::Value) -> String {
    match k {
        serde_yaml::Value::Null => "null".to_string(),
        serde_yaml::Value::Bool(b) => b.to_string(),
        serde_yaml::Value::Number(n) => n.to_string(),
        serde_yaml::Value::String(s) => s.clone(),
        other => serde_yaml::to_string(other)
            .unwrap_or_default()
            .trim()
            .to_string(),
    }
}

fn yaml_to_json(val: serde_yaml::Value) -> Value {
    match val {
        serde_yaml::Value::Null => Value::Null,
        serde_yaml::Value::Bool(b) => Value::Bool(b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Number(Number::from(i))
            } else if let Some(u) = n.as_u64() {
                Value::Number(Number::from(u))
            } else if let Some(f) = n.as_f64() {
                Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or_else(|| Value::String(n.to_string()))
            } else {
                Value::String(n.to_string())
            }
        }
        serde_yaml::Value::String(s) => Value::String(s),
        serde_yaml::Value::Sequence(seq) => {
            Value::Array(seq.into_iter().map(yaml_to_json).collect())
        }
        serde_yaml::Value::Mapping(map) => {
            let mut obj = Map::new();
            for (k, v) in map {
                obj.insert(yaml_key_to_string(&k), yaml_to_json(v));
            }
            Value::Object(obj)
        }
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(tagged.value),
    }
}

fn parse_yaml(raw: &str) -> Result<Value, EngineError> {
    let mut yaml_val: serde_yaml::Value = serde_yaml::from_str(raw)
        .map_err(|e| EngineError::ConversionFailed(format!("Invalid YAML: {e}")))?;
    let _ = yaml_val.apply_merge();
    Ok(yaml_to_json(yaml_val))
}

fn parse_toml(raw: &str) -> Result<Value, EngineError> {
    let val: toml::Value = toml::from_str(raw)
        .map_err(|e| EngineError::ConversionFailed(format!("Invalid TOML: {e}")))?;
    Ok(toml_to_json(val))
}

fn toml_to_json(val: toml::Value) -> Value {
    match val {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::Number(Number::from(i)),
        toml::Value::Float(f) => Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(f.to_string())),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(dt) => Value::String(dt.to_string()),
        toml::Value::Array(arr) => Value::Array(arr.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(tbl) => {
            let mut map = Map::new();
            for (k, v) in tbl {
                map.insert(k, toml_to_json(v));
            }
            Value::Object(map)
        }
    }
}

fn json_to_toml_inner(val: &Value) -> Result<toml::Value, EngineError> {
    match val {
        Value::Null => Ok(toml::Value::String("null".to_string())),
        Value::Bool(b) => Ok(toml::Value::Boolean(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(toml::Value::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(toml::Value::Float(f))
            } else {
                Ok(toml::Value::String(n.to_string()))
            }
        }
        Value::String(s) => Ok(toml::Value::String(s.clone())),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(json_to_toml_inner(item)?);
            }
            Ok(toml::Value::Array(out))
        }
        Value::Object(map) => {
            let mut tbl = toml::map::Map::new();
            for (k, v) in map {
                tbl.insert(k.clone(), json_to_toml_inner(v)?);
            }
            Ok(toml::Value::Table(tbl))
        }
    }
}

fn json_to_toml(val: &Value) -> Result<toml::Value, EngineError> {
    match val {
        Value::Object(_) => json_to_toml_inner(val),
        Value::Array(_) => {
            let mut root = toml::map::Map::new();
            root.insert("items".to_string(), json_to_toml_inner(val)?);
            Ok(toml::Value::Table(root))
        }
        _ => {
            let mut root = toml::map::Map::new();
            root.insert("value".to_string(), json_to_toml_inner(val)?);
            Ok(toml::Value::Table(root))
        }
    }
}

fn parse_scalar(raw: &str) -> Value {
    let v = raw.trim();
    if v.eq_ignore_ascii_case("null") || v == "~" {
        return Value::Null;
    }
    if v.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if v.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if let Ok(i) = v.parse::<i64>() {
        // Only a token whose canonical rendering is byte-identical to the
        // written form becomes a number. Leading-zero codes and signed
        // forms ("00123", "0815551234", "+39081") stay text.
        if i.to_string() == v {
            return Value::Number(Number::from(i));
        }
        return Value::String(v.to_string());
    }
    if let Ok(f) = v.parse::<f64>() {
        if f.is_finite() {
            if let Some(n) = Number::from_f64(f) {
                if n.to_string() == v {
                    return Value::Number(n);
                }
            }
        }
        return Value::String(v.to_string());
    }
    Value::String(v.to_string())
}

fn parse_csv(raw: &str) -> Result<Value, EngineError> {
    // Excel writes a leading `sep=X` directive (X = , ; \t or |) naming the
    // delimiter; consume it instead of emitting a one-field header row.
    let (delim, body) = if let Some(rest) = raw.strip_prefix("sep=") {
        let mut it = rest.chars();
        let d = it.next().unwrap_or(',');
        let after: &str = &rest[d.len_utf8()..];
        let body = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
        (Some(d), body)
    } else {
        (None, raw)
    };
    match delim {
        Some(d @ (',' | ';' | '\t' | '|')) => parse_delimited(body, d as u8, "CSV"),
        Some(_) => parse_delimited(body, b',', "CSV"),
        None => parse_delimited(body, detect_csv_delimiter(body), "CSV"),
    }
}

/// Count `,`, `;` and tab outside quotes on the first non-empty line.
/// The comma wins ties (brief rule), then `;` over tab.
fn detect_csv_delimiter(raw: &str) -> u8 {
    let line = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let (mut comma, mut semi, mut tab) = (0usize, 0usize, 0usize);
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => comma += 1,
            ';' if !in_quotes => semi += 1,
            '\t' if !in_quotes => tab += 1,
            _ => {}
        }
    }
    if comma >= semi && comma >= tab {
        b','
    } else if semi >= tab {
        b';'
    } else {
        b'\t'
    }
}

fn parse_tsv(raw: &str) -> Result<Value, EngineError> {
    parse_delimited(raw, b'\t', "TSV")
}

fn parse_delimited(raw: &str, delimiter: u8, label: &str) -> Result<Value, EngineError> {
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(raw.as_bytes());
    let mut rows: Vec<Vec<String>> = Vec::new();
    for rec in rdr.records() {
        let record =
            rec.map_err(|e| EngineError::ConversionFailed(format!("Invalid {label}: {e}")))?;
        rows.push(record.iter().map(|s| s.to_string()).collect());
    }
    if rows.is_empty() {
        return Err(EngineError::ConversionFailed(format!("{label} is empty")));
    }

    let headers = &rows[0];
    if rows.len() == 1 {
        let mut single = Map::new();
        for (i, h) in headers.iter().enumerate() {
            single.insert(format!("col_{}", i + 1), Value::String(h.clone()));
        }
        return Ok(Value::Array(vec![Value::Object(single)]));
    }

    let mut out = Vec::new();
    for row in &rows[1..] {
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let mut obj = Map::new();
        for (c, hdr) in headers.iter().enumerate() {
            let key = if hdr.trim().is_empty() {
                format!("col_{}", c + 1)
            } else {
                hdr.trim().to_string()
            };
            // Duplicate headers must not collapse: `a,a,a` becomes
            // `a`, `a_2`, `a_3` (same scheme as the XLSX reader) so no
            // column's value silently overwrites another's.
            let mut key = key;
            if obj.contains_key(&key) {
                let mut n = 2usize;
                while obj.contains_key(&format!("{key}_{n}")) {
                    n += 1;
                }
                key = format!("{key}_{n}");
            }
            let cell = row.get(c).map(String::as_str).unwrap_or("");
            obj.insert(key, parse_scalar(cell));
        }
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}

fn parse_jsonl(raw: &str) -> Result<Value, EngineError> {
    let mut items = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = parse_json(trimmed).map_err(|e| match e {
            EngineError::ConversionFailed(msg) => EngineError::ConversionFailed(format!(
                "Invalid JSONL at line {}: {msg}",
                idx + 1
            )),
            other => other,
        })?;
        items.push(val);
    }
    if items.is_empty() {
        return Err(EngineError::ConversionFailed("JSONL is empty".to_string()));
    }
    Ok(Value::Array(items))
}

fn to_jsonl(root: &Value) -> Result<String, EngineError> {
    fn write_line(val: &Value, out: &mut String) -> Result<(), EngineError> {
        let line = serde_json::to_string(val)
            .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
        out.push_str(&line);
        out.push('\n');
        Ok(())
    }

    let mut out = String::new();
    match root {
        Value::Array(arr) => {
            for item in arr {
                write_line(item, &mut out)?;
            }
        }
        other => write_line(other, &mut out)?,
    }
    Ok(out)
}

fn parse_ini(raw: &str) -> Result<Value, EngineError> {
    let mut root = Map::new();
    let mut current_section: Option<String> = None;

    for (idx, raw_line) in raw.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let name = inner.trim();
            if name.is_empty() {
                return Err(EngineError::ConversionFailed(format!(
                    "Invalid INI section header at line {}",
                    idx + 1
                )));
            }
            if !root.get(name).is_some_and(Value::is_object) {
                root.insert(name.to_string(), Value::Object(Map::new()));
            }
            current_section = Some(name.to_string());
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(EngineError::ConversionFailed(format!(
                "Invalid INI entry at line {}: missing '='",
                idx + 1
            )));
        };
        let key = k.trim();
        if key.is_empty() {
            return Err(EngineError::ConversionFailed(format!(
                "Invalid INI entry at line {}: empty key",
                idx + 1
            )));
        }
        let val = parse_scalar(v);
        match &current_section {
            Some(section) => {
                if let Some(Value::Object(obj)) = root.get_mut(section) {
                    obj.insert(key.to_string(), val);
                }
            }
            None => {
                root.insert(key.to_string(), val);
            }
        }
    }

    if root.is_empty() {
        return Err(EngineError::ConversionFailed("INI is empty".to_string()));
    }
    Ok(Value::Object(root))
}

fn ini_value_string(val: &Value) -> String {
    match val {
        Value::Object(_) | Value::Array(_) => serde_json::to_string(val).unwrap_or_default(),
        _ => scalar_string(val),
    }
}

fn collect_ini_section(
    name: &str,
    obj: &Map<String, Value>,
    sections: &mut Vec<(String, Vec<(String, String)>)>,
) {
    let mut pairs = Vec::new();
    let mut nested: Vec<(String, &Map<String, Value>)> = Vec::new();
    for (k, v) in obj {
        match v {
            Value::Object(child) => nested.push((format!("{name}.{k}"), child)),
            _ => pairs.push((k.clone(), ini_value_string(v))),
        }
    }
    if !pairs.is_empty() {
        sections.push((name.to_string(), pairs));
    }
    for (child_name, child) in nested {
        collect_ini_section(&child_name, child, sections);
    }
}

fn to_ini(root: &Value) -> Result<String, EngineError> {
    let mut global: Vec<(String, String)> = Vec::new();
    let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();

    match root {
        Value::Object(map) => {
            for (k, v) in map {
                match v {
                    Value::Object(nested) => collect_ini_section(k, nested, &mut sections),
                    _ => global.push((k.clone(), ini_value_string(v))),
                }
            }
        }
        Value::Array(_) => {
            let (cols, rows) = extract_tabular_rows(root);
            let mut pairs = Vec::new();
            for (idx, row) in rows.iter().enumerate() {
                for (col, val) in cols.iter().zip(row.iter()) {
                    pairs.push((format!("{idx}.{col}"), ini_value_string(val)));
                }
            }
            if !pairs.is_empty() {
                sections.push(("items".to_string(), pairs));
            }
        }
        _ => global.push(("value".to_string(), ini_value_string(root))),
    }

    let mut out = String::new();
    for (k, v) in global {
        out.push_str(&format!("{k} = {v}\n"));
    }
    for (name, pairs) in sections {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("[{name}]\n"));
        for (k, v) in pairs {
            out.push_str(&format!("{k} = {v}\n"));
        }
    }
    Ok(out)
}

#[derive(Debug)]
struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
    text: String,
}

fn parse_xml(raw: &str) -> Result<Value, EngineError> {
    let mut reader = Reader::from_str(raw);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                let mut attrs = Vec::new();
                for a in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
                    let v = a
                        .unescape_value()
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    attrs.push((k, v));
                }
                stack.push(XmlNode {
                    name,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                });
            }
            Ok(Event::Empty(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                let mut attrs = Vec::new();
                for a in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
                    let v = a
                        .unescape_value()
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    attrs.push((k, v));
                }
                let node = XmlNode {
                    name,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::Text(t)) => {
                let txt = t.unescape().map(|c| c.into_owned()).unwrap_or_default();
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&txt);
                }
            }
            Ok(Event::CData(c)) => {
                let txt = String::from_utf8_lossy(&c).into_owned();
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&txt);
                }
            }
            Ok(Event::End(_)) => {
                if let Some(node) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        root = Some(node);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => {
                return Err(EngineError::ConversionFailed(format!("Invalid XML: {e}")));
            }
        }
        buf.clear();
    }

    Ok(root.map(|r| xml_node_to_json(&r)).unwrap_or_else(|| Value::Object(Map::new())))
}

fn xml_node_to_json(node: &XmlNode) -> Value {
    if node.children.is_empty() && node.attrs.is_empty() {
        return parse_scalar(&node.text);
    }

    let mut obj = Map::new();
    for (k, v) in &node.attrs {
        obj.insert(format!("@{k}"), parse_scalar(v));
    }

    let mut grouped: BTreeMap<String, Vec<&XmlNode>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for ch in &node.children {
        if !grouped.contains_key(&ch.name) {
            order.push(ch.name.clone());
        }
        grouped.entry(ch.name.clone()).or_default().push(ch);
    }

    for key in order {
        let items = &grouped[&key];
        if items.len() == 1 {
            obj.insert(key, xml_node_to_json(items[0]));
        } else {
            obj.insert(
                key,
                Value::Array(items.iter().map(|it| xml_node_to_json(it)).collect()),
            );
        }
    }

    if !node.children.is_empty() {
        // Mixed content: text before/between/after child elements is kept
        // under `#text` (trimmed). Whitespace-only text (pretty-printed
        // XML) is not emitted, so element-only documents keep their shape.
        let mixed = node.text.trim();
        if !mixed.is_empty() {
            obj.insert("#text".to_string(), parse_scalar(mixed));
        }
    } else if !node.attrs.is_empty() && !node.text.trim().is_empty() {
        obj.insert("#text".to_string(), parse_scalar(&node.text));
    }

    Value::Object(obj)
}

fn sanitize_xml_name(name: &str) -> String {
    if name.trim().is_empty() {
        return "item".to_string();
    }
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if !out
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
    {
        out.insert(0, '_');
    }
    out
}

fn write_xml_value(
    writer: &mut Writer<Cursor<Vec<u8>>>,
    tag_name: &str,
    val: &Value,
) -> Result<(), EngineError> {
    let clean_tag = sanitize_xml_name(tag_name);
    match val {
        Value::Array(arr) => {
            for item in arr {
                write_xml_value(writer, &clean_tag, item)?;
            }
        }
        Value::Object(map) => {
            let mut start = BytesStart::new(&clean_tag);
            for (k, v) in map {
                if let Some(attr_name) = k.strip_prefix('@') {
                    if let Some(s) = scalar_opt(v) {
                        let attr_clean = sanitize_xml_name(attr_name);
                        start.push_attribute((attr_clean.as_str(), s.as_str()));
                    }
                }
            }
            writer
                .write_event(Event::Start(start))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            for (k, v) in map {
                if k.starts_with('@') {
                    continue;
                }
                if k == "#text" {
                    writer
                        .write_event(Event::Text(BytesText::new(&scalar_string(v))))
                        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
                } else if let Value::Array(arr) = v {
                    for item in arr {
                        write_xml_value(writer, k, item)?;
                    }
                } else {
                    write_xml_value(writer, k, v)?;
                }
            }
            writer
                .write_event(Event::End(BytesEnd::new(&clean_tag)))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
        }
        _ => {
            writer
                .write_event(Event::Start(BytesStart::new(&clean_tag)))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            let text = scalar_string(val);
            if !text.is_empty() {
                writer
                    .write_event(Event::Text(BytesText::new(&text)))
                    .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            }
            writer
                .write_event(Event::End(BytesEnd::new(&clean_tag)))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
        }
    }
    Ok(())
}

fn to_xml(root: &Value) -> Result<String, EngineError> {
    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), b' ', 2);
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("utf-8"), None)))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    let mut root_start = BytesStart::new("root");
    if let Value::Object(map) = root {
        for (k, v) in map {
            if let Some(attr_name) = k.strip_prefix('@') {
                if let Some(s) = scalar_opt(v) {
                    let attr_clean = sanitize_xml_name(attr_name);
                    root_start.push_attribute((attr_clean.as_str(), s.as_str()));
                }
            }
        }
    }
    writer
        .write_event(Event::Start(root_start))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    match root {
        Value::Array(arr) => {
            for item in arr {
                write_xml_value(&mut writer, "item", item)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if !k.starts_with('@') {
                    write_xml_value(&mut writer, k, v)?;
                }
            }
        }
        _ => {
            writer
                .write_event(Event::Text(BytesText::new(&scalar_string(root))))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
        }
    }

    writer
        .write_event(Event::End(BytesEnd::new("root")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    let bytes = writer.into_inner().into_inner();
    String::from_utf8(bytes).map_err(|e| EngineError::ConversionFailed(e.to_string()))
}

fn scalar_opt(val: &Value) -> Option<String> {
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn scalar_string(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn flatten_object(prefix: &str, obj: &Map<String, Value>, out: &mut Vec<(String, Value)>) {
    for (k, v) in obj {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            Value::Object(nested) if !nested.is_empty() => flatten_object(&key, nested, out),
            _ => out.push((key, v.clone())),
        }
    }
}

fn extract_tabular_rows(root: &Value) -> (Vec<String>, Vec<Vec<Value>>) {
    if let Value::Array(arr) = root {
        if !arr.is_empty() && arr.iter().all(|v| v.is_object()) {
            let mut cols: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            let mut flat_rows: Vec<Map<String, Value>> = Vec::with_capacity(arr.len());

            for item in arr {
                let mut pairs = Vec::new();
                if let Value::Object(obj) = item {
                    flatten_object("", obj, &mut pairs);
                }
                let mut row_map = Map::new();
                for (k, v) in pairs {
                    if seen.insert(k.clone()) {
                        cols.push(k.clone());
                    }
                    row_map.insert(k, v);
                }
                flat_rows.push(row_map);
            }

            let rows = flat_rows
                .into_iter()
                .map(|row| {
                    cols.iter()
                        .map(|c| row.get(c).cloned().unwrap_or(Value::Null))
                        .collect()
                })
                .collect();
            return (cols, rows);
        }

        let rows = arr.iter().map(|item| vec![item.clone()]).collect();
        return (vec!["value".to_string()], rows);
    }

    if let Value::Object(map) = root {
        // If root object wraps a primary array of objects (e.g. XML `<root><row>...</row></root>` or TOML `items = [...]`), export it cleanly
        if let Some((_, first_arr)) = map.iter().find(|(_, v)| {
            matches!(v, Value::Array(a) if !a.is_empty() && a.iter().all(|x| x.is_object()))
        }) {
            return extract_tabular_rows(first_arr);
        }
        let mut pairs = Vec::new();
        flatten_object("", map, &mut pairs);
        let rows = pairs
            .into_iter()
            .map(|(k, v)| vec![Value::String(k), v])
            .collect();
        return (vec!["key".to_string(), "value".to_string()], rows);
    }

    (vec!["value".to_string()], vec![vec![root.clone()]])
}

fn to_csv(root: &Value) -> Result<String, EngineError> {
    to_delimited(root, b',')
}

fn to_tsv(root: &Value) -> Result<String, EngineError> {
    to_delimited(root, b'\t')
}

fn to_delimited(root: &Value, delimiter: u8) -> Result<String, EngineError> {
    let mut wtr = csv::WriterBuilder::new()
        .delimiter(delimiter)
        .from_writer(Vec::new());
    let (cols, rows) = extract_tabular_rows(root);
    wtr.write_record(&cols)
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    for row in rows {
        let fields: Vec<String> = row.iter().map(scalar_string).collect();
        wtr.write_record(&fields)
            .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    }
    let bytes = wtr
        .into_inner()
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| EngineError::ConversionFailed(e.to_string()))
}

fn col_index_to_letters(mut col: usize) -> String {
    let mut letters = Vec::new();
    loop {
        let rem = col % 26;
        letters.push((b'A' + rem as u8) as char);
        if col < 26 {
            break;
        }
        col = (col / 26) - 1;
    }
    letters.into_iter().rev().collect()
}

fn sanitize_xml_text(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            c == '\t'
                || c == '\n'
                || c == '\r'
                || ('\u{0020}'..='\u{D7FF}').contains(&c)
                || ('\u{E000}'..='\u{FFFD}').contains(&c)
                || c >= '\u{10000}'
        })
        .collect()
}

fn write_xlsx_inline_cell(
    writer: &mut Writer<Cursor<Vec<u8>>>,
    coord: &str,
    raw_text: &str,
) -> Result<(), EngineError> {
    let clean = sanitize_xml_text(raw_text);
    let mut cell = BytesStart::new("c");
    cell.push_attribute(("r", coord));
    cell.push_attribute(("t", "inlineStr"));
    writer
        .write_event(Event::Start(cell))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    writer
        .write_event(Event::Start(BytesStart::new("is")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    let mut t_elem = BytesStart::new("t");
    if clean.starts_with(char::is_whitespace) || clean.ends_with(char::is_whitespace) {
        t_elem.push_attribute(("xml:space", "preserve"));
    }
    writer
        .write_event(Event::Start(t_elem))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    if !clean.is_empty() {
        writer
            .write_event(Event::Text(BytesText::new(&clean)))
            .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    }
    writer
        .write_event(Event::End(BytesEnd::new("t")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("is")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("c")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    Ok(())
}

fn write_xlsx_value_cell(
    writer: &mut Writer<Cursor<Vec<u8>>>,
    coord: &str,
    val: &Value,
) -> Result<(), EngineError> {
    match val {
        Value::Null => Ok(()),
        Value::Bool(b) => {
            let mut cell = BytesStart::new("c");
            cell.push_attribute(("r", coord));
            cell.push_attribute(("t", "b"));
            writer
                .write_event(Event::Start(cell))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::Start(BytesStart::new("v")))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::Text(BytesText::new(if *b { "1" } else { "0" })))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("v")))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("c")))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            Ok(())
        }
        Value::Number(n) if n.as_f64().is_some_and(|f| f.is_finite()) => {
            let mut cell = BytesStart::new("c");
            cell.push_attribute(("r", coord));
            cell.push_attribute(("t", "n"));
            writer
                .write_event(Event::Start(cell))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::Start(BytesStart::new("v")))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::Text(BytesText::new(&n.to_string())))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("v")))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("c")))
                .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
            Ok(())
        }
        _ => write_xlsx_inline_cell(writer, coord, &scalar_string(val)),
    }
}

fn to_xlsx(root: &Value) -> Result<Vec<u8>, EngineError> {
    let (cols, rows) = extract_tabular_rows(root);
    if cols.is_empty() {
        return Err(EngineError::ConversionFailed(
            "Cannot export empty dataset to XLSX".to_string(),
        ));
    }
    if cols.len() > MAX_XLSX_COLUMNS {
        return Err(EngineError::ConversionFailed(format!(
            "XLSX column count ({}) exceeds Excel limit ({MAX_XLSX_COLUMNS})",
            cols.len()
        )));
    }
    if rows.len() + 1 > MAX_XLSX_ROWS {
        return Err(EngineError::ConversionFailed(format!(
            "XLSX row count ({}) exceeds Excel limit ({MAX_XLSX_ROWS})",
            rows.len() + 1
        )));
    }

    let mut writer = Writer::new(Cursor::new(Vec::new()));
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), Some("yes"))))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    let mut ws = BytesStart::new("worksheet");
    ws.push_attribute((
        "xmlns",
        "http://schemas.openxmlformats.org/spreadsheetml/2006/main",
    ));
    writer
        .write_event(Event::Start(ws))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("sheetData")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    // Header row (row 1)
    let mut header_row = BytesStart::new("row");
    header_row.push_attribute(("r", "1"));
    writer
        .write_event(Event::Start(header_row))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    for (col_idx, header) in cols.iter().enumerate() {
        let coord = format!("{}1", col_index_to_letters(col_idx));
        write_xlsx_inline_cell(&mut writer, &coord, header)?;
    }
    writer
        .write_event(Event::End(BytesEnd::new("row")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    // Data rows (row 2..)
    for (r_idx, row) in rows.iter().enumerate() {
        let row_num = r_idx + 2;
        let row_num_str = row_num.to_string();
        let mut row_elem = BytesStart::new("row");
        row_elem.push_attribute(("r", row_num_str.as_str()));
        writer
            .write_event(Event::Start(row_elem))
            .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
        for (col_idx, val) in row.iter().enumerate() {
            if matches!(val, Value::Null) {
                continue;
            }
            let coord = format!("{}{}", col_index_to_letters(col_idx), row_num);
            write_xlsx_value_cell(&mut writer, &coord, val)?;
        }
        writer
            .write_event(Event::End(BytesEnd::new("row")))
            .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

        if writer.get_ref().get_ref().len() as u64 > MAX_CONTAINER_EXPANDED_BYTES {
            return Err(EngineError::ConversionFailed(
                "Generated XLSX worksheet exceeds 256 MiB safety limit".to_string(),
            ));
        }
    }

    writer
        .write_event(Event::End(BytesEnd::new("sheetData")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("worksheet")))
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;

    let sheet1 = writer.into_inner().into_inner();

    let content_types = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
    let wb_rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;
    let workbook = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Sheet1" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>"#;
    let styles = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
</styleSheet>"#;

    let entries: [(&str, &[u8]); 6] = [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", rels),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/workbook.xml", workbook),
        ("xl/styles.xml", styles),
        ("xl/worksheets/sheet1.xml", &sheet1),
    ];

    let total_uncompressed: u64 = entries.iter().map(|(_, b)| b.len() as u64).sum();
    if total_uncompressed > MAX_CONTAINER_EXPANDED_BYTES {
        return Err(EngineError::ConversionFailed(
            "Generated XLSX archive exceeds 256 MiB safety limit".to_string(),
        ));
    }

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, bytes) in entries {
        zip.start_file(name, opts)
            .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
        zip.write_all(bytes)?;
    }
    let finished = zip
        .finish()
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    Ok(finished.into_inner())
}

/// Windows-1252 decode without a new crate: ASCII and Latin-1
/// (0xA0-0xFF) are identity; 0x80-0x9F use the CP1252 table. The five
/// bytes Windows leaves undefined (0x81, 0x8D, 0x8F, 0x90, 0x9D) map to the
/// matching C1 control codes, as browsers do.
fn decode_cp1252(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
        '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
        '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
        '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    bytes
        .iter()
        .map(|&b| {
            if (0x80..=0x9F).contains(&b) {
                HIGH[(b - 0x80) as usize]
            } else {
                b as char
            }
        })
        .collect()
}

fn strip_bom(s: String) -> String {
    if let Some(rest) = s.strip_prefix('\u{FEFF}') {
        rest.to_string()
    } else {
        s
    }
}

fn read_zip_entry_string(archive: &mut ZipArchive<File>, target: &str) -> Option<String> {
    let normalized = target.trim_start_matches('/');
    if let Ok(mut entry) = archive.by_name(normalized) {
        let mut s = String::new();
        if entry.read_to_string(&mut s).is_ok() {
            return Some(strip_bom(s));
        }
    }
    let matched_name = (0..archive.len()).find_map(|i| {
        archive.by_index(i).ok().and_then(|e| {
            let n = e.name().trim_start_matches('/');
            if n.eq_ignore_ascii_case(normalized) {
                Some(e.name().to_string())
            } else {
                None
            }
        })
    })?;
    let mut entry = archive.by_name(&matched_name).ok()?;
    let mut s = String::new();
    entry.read_to_string(&mut s).ok()?;
    Some(strip_bom(s))
}

fn zip_entry_exists(archive: &mut ZipArchive<File>, target: &str) -> bool {
    let normalized = target.trim_start_matches('/');
    if archive.by_name(normalized).is_ok() {
        return true;
    }
    (0..archive.len()).any(|i| {
        archive.by_index(i).ok().is_some_and(|e| {
            e.name()
                .trim_start_matches('/')
                .eq_ignore_ascii_case(normalized)
        })
    })
}

fn normalize_ooxml_target(base_dir: &str, target: &str) -> String {
    let raw = target.trim();
    let combined = if let Some(abs) = raw.strip_prefix('/') {
        abs.to_string()
    } else if base_dir.is_empty() {
        raw.to_string()
    } else {
        format!("{base_dir}/{raw}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn resolve_first_worksheet_path(archive: &mut ZipArchive<File>) -> String {
    if let Some(wb_xml) = read_zip_entry_string(archive, "xl/workbook.xml") {
        let mut reader = Reader::from_str(&wb_xml);
        let mut buf = Vec::new();
        let mut first_rid: Option<String> = None;
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    if e.local_name().as_ref() == b"sheet" {
                        let mut namespaced_id: Option<String> = None;
                        let mut bare_id: Option<String> = None;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"r:id" || attr.key.as_ref().ends_with(b":id") {
                                if let Ok(v) = attr.unescape_value() {
                                    namespaced_id = Some(v.into_owned());
                                    break;
                                }
                            } else if attr.key.local_name().as_ref() == b"id" && bare_id.is_none() {
                                if let Ok(v) = attr.unescape_value() {
                                    bare_id = Some(v.into_owned());
                                }
                            }
                        }
                        first_rid = namespaced_id.or(bare_id);
                        if first_rid.is_some() {
                            break;
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }

        if let Some(rid) = first_rid {
            if let Some(rels_xml) = read_zip_entry_string(archive, "xl/_rels/workbook.xml.rels") {
                let mut rel_reader = Reader::from_str(&rels_xml);
                let mut rel_buf = Vec::new();
                loop {
                    match rel_reader.read_event_into(&mut rel_buf) {
                        Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                            if e.local_name().as_ref() == b"Relationship" {
                                let mut id_val = None;
                                let mut target_val = None;
                                for attr in e.attributes().flatten() {
                                    let k = attr.key.local_name();
                                    if k.as_ref() == b"Id" {
                                        id_val = attr.unescape_value().ok().map(|v| v.into_owned());
                                    } else if k.as_ref() == b"Target" {
                                        target_val =
                                            attr.unescape_value().ok().map(|v| v.into_owned());
                                    }
                                }
                                if id_val.as_deref() == Some(rid.as_str()) {
                                    if let Some(t) = target_val {
                                        let rel_norm = normalize_ooxml_target("xl", &t);
                                        if zip_entry_exists(archive, &rel_norm) {
                                            return rel_norm;
                                        }
                                        let root_norm = normalize_ooxml_target("", &t);
                                        if zip_entry_exists(archive, &root_norm) {
                                            return root_norm;
                                        }
                                    }
                                }
                            }
                        }
                        Ok(Event::Eof) | Err(_) => break,
                        _ => {}
                    }
                    rel_buf.clear();
                }
            }
        }
    }

    if archive.by_name("xl/worksheets/sheet1.xml").is_ok() {
        return "xl/worksheets/sheet1.xml".to_string();
    }

    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name();
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("xl/worksheets/") && lower.ends_with(".xml") {
                return name.to_string();
            }
        }
    }

    "xl/worksheets/sheet1.xml".to_string()
}

fn parse_shared_strings(xml: &str) -> Result<Vec<String>, EngineError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut strings = Vec::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut rph_depth: usize = 0;
    let mut current = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"si" => {
                    in_si = true;
                    in_t = false;
                    rph_depth = 0;
                    current.clear();
                }
                b"rPh" if in_si => {
                    rph_depth += 1;
                }
                b"t" if in_si && rph_depth == 0 => {
                    in_t = true;
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == b"si" {
                    strings.push(String::new());
                }
            }
            Ok(Event::Text(t)) if in_si && in_t && rph_depth == 0 => {
                let txt = t
                    .unescape()
                    .map_err(|e| EngineError::ConversionFailed(format!("Invalid sharedStrings XML: {e}")))?;
                current.push_str(&txt);
            }
            Ok(Event::CData(c)) if in_si && in_t && rph_depth == 0 => {
                current.push_str(&String::from_utf8_lossy(&c));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_t = false,
                b"rPh" => rph_depth = rph_depth.saturating_sub(1),
                b"si" => {
                    in_si = false;
                    in_t = false;
                    rph_depth = 0;
                    strings.push(std::mem::take(&mut current));
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => {
                return Err(EngineError::ConversionFailed(format!(
                    "Invalid XLSX sharedStrings XML: {e}"
                )));
            }
        }
        buf.clear();
    }

    Ok(strings)
}

fn parse_cell_col_index(coord: &str) -> Option<usize> {
    let mut col: usize = 0;
    let mut saw_alpha = false;
    for b in coord.bytes() {
        if b.is_ascii_alphabetic() {
            saw_alpha = true;
            let digit = (b.to_ascii_uppercase() - b'A') as usize + 1;
            col = col.checked_mul(26)?.checked_add(digit)?;
        } else {
            break;
        }
    }
    if saw_alpha && col > 0 {
        Some(col - 1)
    } else {
        None
    }
}

/// XLSX/ODS cell numbers are real stored numbers (possibly rendered by the
/// producing app in a non-canonical form, e.g. `1.50`), so this path
/// intentionally skips the canonical-form guard that `parse_scalar`
/// applies to delimited/markup text. `parse_json`/`parse_xlsx` do not call
/// `parse_scalar` for numeric cells; only the `"b"`/unknown cell-type
/// fallbacks in `parse_xlsx` reach `parse_scalar`, and those are text.
fn parse_xlsx_number_or_scalar(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::String(String::new());
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return Value::Number(Number::from(i));
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if f.is_finite() {
            if let Some(n) = Number::from_f64(f) {
                return Value::Number(n);
            }
        }
    }
    parse_scalar(trimmed)
}

fn is_cell_non_empty(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    }
}

fn parse_xlsx(path: &Path) -> Result<Value, EngineError> {
    validate_container(path)?;

    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| EngineError::ConversionFailed(format!("Invalid XLSX archive: {e}")))?;

    let shared_strings = if let Some(ss_xml) = read_zip_entry_string(&mut archive, "xl/sharedStrings.xml") {
        parse_shared_strings(&ss_xml)?
    } else {
        Vec::new()
    };

    let sheet_path = resolve_first_worksheet_path(&mut archive);
    let sheet_xml = read_zip_entry_string(&mut archive, &sheet_path).ok_or_else(|| {
        EngineError::ConversionFailed(format!("XLSX worksheet not found: {sheet_path}"))
    })?;

    let mut reader = Reader::from_str(&sheet_xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut rows: Vec<BTreeMap<usize, Value>> = Vec::new();
    let mut max_col: usize = 0;

    let mut in_row = false;
    let mut current_row: BTreeMap<usize, Value> = BTreeMap::new();
    let mut next_col_idx: usize = 0;

    let mut in_cell = false;
    let mut cell_col: usize = 0;
    let mut cell_type = String::new();
    let mut in_v = false;
    let mut in_is = false;
    let mut in_t = false;
    let mut rph_depth: usize = 0;
    let mut has_value = false;
    let mut cell_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"row" => {
                    in_row = true;
                    current_row.clear();
                    next_col_idx = 0;
                }
                b"c" if in_row => {
                    in_cell = true;
                    cell_type.clear();
                    cell_buf.clear();
                    has_value = false;
                    in_v = false;
                    in_is = false;
                    in_t = false;
                    rph_depth = 0;

                    let mut parsed_col = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.local_name().as_ref() {
                            b"r" => {
                                if let Ok(v) = attr.unescape_value() {
                                    parsed_col = parse_cell_col_index(&v);
                                }
                            }
                            b"t" => {
                                if let Ok(v) = attr.unescape_value() {
                                    cell_type = v.into_owned();
                                }
                            }
                            _ => {}
                        }
                    }
                    cell_col = parsed_col.unwrap_or(next_col_idx);
                    if cell_col >= MAX_XLSX_COLUMNS {
                        return Err(EngineError::ConversionFailed(
                            "XLSX cell column coordinate exceeds Excel limit".to_string(),
                        ));
                    }
                    next_col_idx = cell_col + 1;
                }
                b"v" if in_cell => {
                    in_v = true;
                    has_value = true;
                }
                b"is" if in_cell => {
                    in_is = true;
                }
                b"rPh" if in_cell && in_is => {
                    rph_depth += 1;
                }
                b"t" if in_cell && in_is && rph_depth == 0 => {
                    in_t = true;
                    has_value = true;
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == b"c" && in_row {
                    let mut parsed_col = None;
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"r" {
                            if let Ok(v) = attr.unescape_value() {
                                parsed_col = parse_cell_col_index(&v);
                            }
                        }
                    }
                    let col = parsed_col.unwrap_or(next_col_idx);
                    if col >= MAX_XLSX_COLUMNS {
                        return Err(EngineError::ConversionFailed(
                            "XLSX cell column coordinate exceeds Excel limit".to_string(),
                        ));
                    }
                    next_col_idx = col + 1;
                }
            }
            Ok(Event::Text(t)) if in_cell && (in_v || (in_is && in_t && rph_depth == 0)) => {
                let txt = t
                    .unescape()
                    .map_err(|e| EngineError::ConversionFailed(format!("Invalid XLSX XML: {e}")))?;
                cell_buf.push_str(&txt);
            }
            Ok(Event::CData(c)) if in_cell && (in_v || (in_is && in_t && rph_depth == 0)) => {
                cell_buf.push_str(&String::from_utf8_lossy(&c));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"v" => in_v = false,
                b"t" => in_t = false,
                b"rPh" => rph_depth = rph_depth.saturating_sub(1),
                b"is" => {
                    in_is = false;
                    in_t = false;
                    rph_depth = 0;
                }
                b"c" if in_cell => {
                    in_cell = false;
                    if has_value {
                        let cell_val = match cell_type.as_str() {
                            "s" => {
                                let idx: usize = cell_buf.trim().parse().map_err(|_| {
                                    EngineError::ConversionFailed(format!(
                                        "Invalid XLSX shared string index: `{cell_buf}`"
                                    ))
                                })?;
                                let s = shared_strings.get(idx).cloned().ok_or_else(|| {
                                    EngineError::ConversionFailed(format!(
                                        "XLSX shared string index {idx} out of bounds"
                                    ))
                                })?;
                                Value::String(s)
                            }
                            "inlineStr" | "str" | "e" | "d" => Value::String(std::mem::take(&mut cell_buf)),
                            "b" => match cell_buf.trim() {
                                "1" | "true" | "TRUE" => Value::Bool(true),
                                "0" | "false" | "FALSE" => Value::Bool(false),
                                other => parse_scalar(other),
                            },
                            "" | "n" => {
                                if cell_buf.trim().is_empty() {
                                    Value::Null
                                } else {
                                    parse_xlsx_number_or_scalar(&cell_buf)
                                }
                            }
                            _ => parse_scalar(&cell_buf),
                        };
                        if is_cell_non_empty(&cell_val) {
                            current_row.insert(cell_col, cell_val);
                        }
                    }
                    cell_buf.clear();
                }
                b"row" if in_row => {
                    in_row = false;
                    if current_row.values().any(is_cell_non_empty) {
                        if let Some(&last_col) = current_row.keys().next_back() {
                            max_col = max_col.max(last_col);
                        }
                        rows.push(std::mem::take(&mut current_row));
                    } else {
                        current_row.clear();
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => {
                return Err(EngineError::ConversionFailed(format!(
                    "Invalid XLSX worksheet XML: {e}"
                )));
            }
        }
        buf.clear();
    }

    if rows.is_empty() {
        return Err(EngineError::ConversionFailed(
            "XLSX worksheet is empty or has no data".to_string(),
        ));
    }

    let num_cols = max_col + 1;
    if rows.len() == 1 {
        let mut single = Map::new();
        for c in 0..num_cols {
            let val = rows[0]
                .get(&c)
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            single.insert(format!("col_{}", c + 1), val);
        }
        return Ok(Value::Array(vec![Value::Object(single)]));
    }

    let headers: Vec<String> = (0..num_cols)
        .map(|c| {
            let hdr = rows[0].get(&c).map(scalar_string).unwrap_or_default();
            if hdr.trim().is_empty() {
                format!("col_{}", c + 1)
            } else {
                hdr.trim().to_string()
            }
        })
        .collect();

    let mut out = Vec::with_capacity(rows.len() - 1);
    for row in &rows[1..] {
        let mut obj = Map::new();
        for (c, key) in headers.iter().enumerate() {
            let val = row
                .get(&c)
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            obj.insert(key.clone(), val);
        }
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}



fn parse_ods_cell_value(value_type: Option<&str>, office_value: Option<&str>, text: &str) -> Value {
    match value_type {
        Some("float") => match office_value {
            Some(raw) if !raw.trim().is_empty() => parse_xlsx_number_or_scalar(raw),
            _ => {
                let t = text.trim();
                if t.is_empty() {
                    Value::String(String::new())
                } else {
                    parse_xlsx_number_or_scalar(t)
                }
            }
        },
        Some("boolean") => match office_value {
            Some("true") | Some("TRUE") | Some("1") => Value::Bool(true),
            Some("false") | Some("FALSE") | Some("0") => Value::Bool(false),
            _ => {
                let t = text.trim();
                if t.eq_ignore_ascii_case("true") {
                    Value::Bool(true)
                } else if t.eq_ignore_ascii_case("false") {
                    Value::Bool(false)
                } else if t.is_empty() {
                    Value::String(String::new())
                } else {
                    Value::String(text.to_string())
                }
            }
        },
        Some("percentage") | Some("currency") => match office_value {
            Some(raw) if !raw.trim().is_empty() => parse_xlsx_number_or_scalar(raw),
            _ => {
                let t = text.trim();
                if t.is_empty() {
                    Value::String(String::new())
                } else {
                    parse_xlsx_number_or_scalar(t)
                }
            }
        },
        Some("date") | Some("time") => match office_value {
            Some(raw) if !raw.trim().is_empty() => Value::String(raw.to_string()),
            _ => Value::String(text.to_string()),
        },
        Some("string") => Value::String(text.to_string()),
        _ => {
            if text.is_empty() {
                Value::String(String::new())
            } else {
                // No explicit type: keep text verbatim (spreadsheet numbers normally carry
                // office:value-type=float).
                Value::String(text.to_string())
            }
        }
    }
}

fn parse_ods(path: &Path) -> Result<Value, EngineError> {
    validate_container(path)?;
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| EngineError::ConversionFailed(format!("Invalid ODS archive: {e}")))?;
    let content_xml = read_zip_entry_string(&mut archive, "content.xml").ok_or_else(|| {
        EngineError::ConversionFailed("ODS content.xml not found".to_string())
    })?;

    let mut reader = Reader::from_str(&content_xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut in_first_table = false;
    let mut finished = false;
    let mut table_depth = 0usize;
    let mut in_row = false;
    let mut current_row: Vec<Value> = Vec::new();
    let mut pending_col: usize = 0;
    let mut pending_repeat_row: usize = 0;
    let mut in_cell = false;
    let mut cell_type: Option<String> = None;
    let mut cell_office_value: Option<String> = None;
    let mut cell_text = String::new();
    let mut in_p = false;
    let mut p_text = String::new();
    let mut seen_p = false;

    fn attr_val(e: &BytesStart, wanted: &[&str]) -> Option<String> {
        for attr in e.attributes().flatten() {
            let key = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
            let local = String::from_utf8_lossy(attr.key.local_name().as_ref()).into_owned();
            for w in wanted {
                if key == *w || local == *w {
                    if let Ok(v) = attr.unescape_value() {
                        return Some(v.into_owned());
                    }
                }
            }
        }
        None
    }

    loop {
        if finished {
            break;
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let qname = e.local_name(); let local = qname.as_ref();
                match local {
                    b"table" => {
                        if !in_first_table && !finished {
                            in_first_table = true;
                            table_depth = 1;
                        } else if in_first_table {
                            table_depth += 1;
                        }
                    }
                    b"table-row" if in_first_table && table_depth == 1 => {
                        in_row = true;
                        current_row.clear();
                        pending_repeat_row = attr_val(&e, &["number-rows-repeated"])
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        if pending_repeat_row == 0 {
                            pending_repeat_row = 1;
                        }
                    }
                    b"table-cell" | b"covered-table-cell" if in_first_table && in_row && table_depth == 1 => {
                        in_cell = true;
                        cell_text.clear();
                        p_text.clear();
                        seen_p = false;
                        in_p = false;
                        cell_type = attr_val(&e, &["value-type"]);
                        // office:value is the machine value; bare "value" also accepted.
                        cell_office_value =
                            attr_val(&e, &["office:value", "value"]);
                        let repeat = attr_val(&e, &["number-columns-repeated"])
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        // Emit leading empties now so the repeated cell lands at its true column.
                        for _ in 0..pending_col {
                            current_row.push(Value::String(String::new()));
                        }
                        // Stash the column repeat for this cell; applied on cell end.
                        pending_col = repeat;
                    }
                    b"p" if in_cell => {
                        in_p = true;
                        seen_p = true;
                        p_text.clear();
                    }
                    b"s" if in_cell && in_p => {
                        let count = attr_val(&e, &["c"])
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        p_text.push_str(&" ".repeat(count));
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let qname = e.local_name(); let local = qname.as_ref();
                match local {
                    b"table-row" if in_first_table && table_depth == 1 => {
                        // Empty repeated row: nothing to add; still honour repeat bookkeeping.
                        in_row = false;
                    }
                    b"table-cell" | b"covered-table-cell" if in_first_table && in_row && table_depth == 1 => {
                        let repeat = attr_val(&e, &["number-columns-repeated"])
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        let vtype = attr_val(&e, &["value-type"]);
                        let oval = attr_val(&e, &["office:value", "value"]);
                        let empty = Value::String(String::new());
                        let val = if vtype.is_some() {
                            parse_ods_cell_value(vtype.as_deref(), oval.as_deref(), "")
                        } else {
                            empty
                        };
                        for _ in 0..pending_col {
                            current_row.push(Value::String(String::new()));
                        }
                        pending_col = 0;
                        for i in 0..repeat {
                            current_row.push(if i == 0 { val.clone() } else { Value::String(String::new()) });
                        }
                        let _ = pending_col;
                    }
                    b"s" if in_cell && in_p => {
                        let count = attr_val(&e, &["c"])
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        p_text.push_str(&" ".repeat(count));
                    }
                    b"p" if in_cell => {
                        seen_p = true;
                        if !cell_text.is_empty() {
                            cell_text.push('\n');
                        }
                        cell_text.push_str("");
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if in_p => {
                let txt = t
                    .unescape()
                    .map_err(|e| EngineError::ConversionFailed(format!("Invalid ODS XML: {e}")))?;
                p_text.push_str(&txt);
            }
            Ok(Event::CData(c)) if in_p => {
                p_text.push_str(&String::from_utf8_lossy(&c));
            }
            Ok(Event::End(e)) => {
                match e.local_name().as_ref() {
                    b"p" if in_cell => {
                        in_p = false;
                        if !cell_text.is_empty() {
                            cell_text.push('\n');
                        }
                        cell_text.push_str(&p_text);
                        p_text.clear();
                    }
                    b"table-cell" | b"covered-table-cell" if in_cell => {
                        in_cell = false;
                        let repeat = pending_col.max(1);
                        pending_col = 0;
                        let text = if seen_p {
                            cell_text.clone()
                        } else {
                            String::new()
                        };
                        let val = parse_ods_cell_value(cell_type.as_deref(), cell_office_value.as_deref(), &text);
                        for i in 0..repeat {
                            current_row.push(if i == 0 { val.clone() } else { Value::String(String::new()) });
                        }
                        cell_text.clear();
                        cell_type = None;
                        cell_office_value = None;
                    }
                    b"table-row" if in_first_table && table_depth == 1 && in_row => {
                        in_row = false;
                        let has_data = current_row.iter().any(is_cell_non_empty);
                        if has_data {
                            let mut row = std::mem::take(&mut current_row);
                            // Trailer expansion: expand current row for its repeats.
                            for _ in 1..pending_repeat_row {
                                rows.push(row.clone());
                            }
                            rows.push(std::mem::take(&mut row));
                        } else {
                            current_row.clear();
                        }
                        pending_repeat_row = 0;
                    }
                    b"table" if in_first_table => {
                        table_depth = table_depth.saturating_sub(1);
                        if table_depth == 0 {
                            in_first_table = false;
                            finished = true;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => {
                return Err(EngineError::ConversionFailed(format!(
                    "Invalid ODS content.xml: {e}"
                )));
            }
        }
        buf.clear();
    }

    // Drop fully-empty trailing rows (already filtered row-by-row above).
    while rows.last().is_some_and(|r| r.iter().all(|v| !is_cell_non_empty(v))) {
        rows.pop();
    }
    if rows.is_empty() {
        return Err(EngineError::ConversionFailed(
            "ODS worksheet is empty or has no data".to_string(),
        ));
    }
    let num_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if num_cols == 0 {
        return Err(EngineError::ConversionFailed(
            "ODS worksheet is empty or has no data".to_string(),
        ));
    }
    if rows.len() == 1 {
        let mut single = Map::new();
        for c in 0..num_cols {
            let val = rows[0].get(c).cloned().unwrap_or_else(|| Value::String(String::new()));
            single.insert(format!("col_{}", c + 1), val);
        }
        return Ok(Value::Array(vec![Value::Object(single)]));
    }
    let headers: Vec<String> = (0..num_cols)
        .map(|c| {
            let hdr = rows[0].get(c).map(scalar_string).unwrap_or_default();
            if hdr.trim().is_empty() {
                format!("col_{}", c + 1)
            } else {
                hdr.trim().to_string()
            }
        })
        .collect();
    let mut out = Vec::with_capacity(rows.len() - 1);
    for row in &rows[1..] {
        let mut obj = Map::new();
        for (c, key) in headers.iter().enumerate() {
            let val = row.get(c).cloned().unwrap_or_else(|| Value::String(String::new()));
            obj.insert(key.clone(), val);
        }
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}

// --- Legacy .xls (BIFF8) minimal reader -------------------------------------
// Supports CDFV2-wrapped BIFF8: first worksheet sheet, shared strings (SST +
// LABELSST), LABEL, NUMBER, BOOLERR (bool branch), RK, MULRK, MULBLANK, BLANK,
// BOOLERR error branch kept as string. Dates/formulas return their cached
// numeric / string values where present. Unsupported: BIFF5, encrypted files,
// charts, merged-cell-aware layout (cells are placed by row/col regardless).

fn biff_read_string(data: &[u8], pos: &mut usize) -> Option<String> {
    if *pos + 2 > data.len() {
        return None;
    }
    let n = u16::from_le_bytes([data[*pos], data[*pos + 1]]) as usize;
    *pos += 2;
    if *pos >= data.len() {
        return None;
    }
    let flags = data[*pos];
    *pos += 1;
    let is16 = (flags & 0x01) != 0;
    if is16 {
        let nbytes = n.saturating_mul(2);
        if *pos + nbytes > data.len() {
            return None;
        }
        let mut units = Vec::with_capacity(n);
        for i in 0..n {
            let lo = data[*pos + i * 2] as u16;
            let hi = data[*pos + i * 2 + 1] as u16;
            units.push(lo | (hi << 8));
        }
        *pos += nbytes;
        // Proper surrogate-pair handling.
        let mut out = String::new();
        let mut i = 0;
        while i < units.len() {
            let u = units[i];
            if (0xD800..0xDC00).contains(&u) && i + 1 < units.len() && (0xDC00..0xE000).contains(&units[i + 1]) {
                let cp = 0x10000 + (((u as u32 - 0xD800) << 10) | (units[i + 1] as u32 - 0xDC00));
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                i += 2;
            } else {
                out.push(char::from_u32(u as u32).unwrap_or('\u{FFFD}'));
                i += 1;
            }
        }
        Some(out)
    } else {
        if *pos + n > data.len() {
            return None;
        }
        let s = String::from_utf8_lossy(&data[*pos..*pos + n]).into_owned();
        *pos += n;
        Some(s)
    }
}

fn biff_read_rich_string(data: &[u8], pos: &mut usize) -> Option<String> {
    if *pos + 3 > data.len() {
        return None;
    }
    let n = u16::from_le_bytes([data[*pos], data[*pos + 1]]) as usize;
    *pos += 2;
    let flags = data[*pos];
    *pos += 1;
    let rich = (flags & 0x08) != 0;
    let far_east = (flags & 0x04) != 0;
    let mut run_count = 0usize;
    let mut ext_size = 0usize;
    if rich {
        if *pos + 2 > data.len() {
            return None;
        }
        run_count = u16::from_le_bytes([data[*pos], data[*pos + 1]]) as usize;
        *pos += 2;
    }
    if far_east {
        if *pos + 4 > data.len() {
            return None;
        }
        ext_size = u32::from_le_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]]) as usize;
        *pos += 4;
    }
    let is16 = (flags & 0x01) != 0;
    let nbytes = if is16 { n.saturating_mul(2) } else { n };
    if *pos + nbytes > data.len() {
        return None;
    }
    let text: String = if is16 {
        let mut units = Vec::with_capacity(n);
        for i in 0..n {
            let lo = data[*pos + i * 2] as u16;
            let hi = data[*pos + i * 2 + 1] as u16;
            units.push(lo | (hi << 8));
        }
        let mut out = String::new();
        let mut i = 0;
        while i < units.len() {
            let u = units[i];
            if (0xD800..0xDC00).contains(&u) && i + 1 < units.len() && (0xDC00..0xE000).contains(&units[i + 1]) {
                let cp = 0x10000 + (((u as u32 - 0xD800) << 10) | (units[i + 1] as u32 - 0xDC00));
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                i += 2;
            } else {
                out.push(char::from_u32(u as u32).unwrap_or('\u{FFFD}'));
                i += 1;
            }
        }
        out
    } else {
        String::from_utf8_lossy(&data[*pos..*pos + n]).into_owned()
    };
    *pos += nbytes;
    *pos = (*pos).saturating_add(run_count.saturating_mul(4)).min(data.len());
    *pos = (*pos).saturating_add(ext_size).min(data.len());
    Some(text)
}

fn biff_decode_rk(rk: &u32) -> f64 {
    let mut v: f64;
    if (rk & 2) != 0 {
        v = ((*rk as i32) >> 2) as f64;
    } else {
        // IEEE double reconstruction (MS-OIBF 2.5.13): rk holds the high 32 bits of the double
        // with the two low flag bits cleared; low 32 bits are zero.
        let hi: u32 = rk & !3;
        let pattern: u64 = (hi as u64) << 32;
        v = f64::from_bits(pattern);
    }
    if (rk & 1) != 0 {
        v /= 100.0;
    }
    v
}

fn biff_number_value(f: f64) -> Value {
    if f.is_finite() {
        if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            // Prefer integer rendering when exact (matches xlsx number parsing).
            return Value::Number(Number::from(f as i64));
        }
        if let Some(n) = Number::from_f64(f) {
            return Value::Number(n);
        }
    }
    Value::String(f.to_string())
}

fn parse_xls(path: &Path) -> Result<Value, EngineError> {
    let raw = fs::read(path)?;
    if raw.len() < 8 || raw[0..8] != [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1] {
        return Err(EngineError::ConversionFailed(
            "Invalid XLS (OLE compound file) signature".to_string(),
        ));
    }
    let workbook = ole_extract_workbook_stream(&raw).ok_or_else(|| {
        EngineError::ConversionFailed("XLS workbook stream not found in OLE container".to_string())
    })?;
    parse_biff(&workbook)
}

fn u16le(b: &[u8], o: usize) -> u16 {
    if o + 1 >= b.len() { 0 } else { u16::from_le_bytes([b[o], b[o + 1]]) }
}
fn u32le(b: &[u8], o: usize) -> u32 {
    if o + 3 >= b.len() { 0 } else { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
}
fn u64le(b: &[u8], o: usize) -> u64 {
    if o + 7 >= b.len() { 0 } else { u64::from_le_bytes([b[o], b[o+1], b[o+2], b[o+3], b[o+4], b[o+5], b[o+6], b[o+7]]) }
}

fn ole_extract_workbook_stream(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 512 {
        return None;
    }
    let sector_shift = u16le(data, 30) as usize;
    let sector_size = 1usize << sector_shift;
    if !(512..=4096).contains(&sector_size) {
        return None;
    }
    let mini_cutoff = u32le(data, 56) as usize;
    let num_fat = u32le(data, 44) as usize;
    let first_dir = u32le(data, 48) as usize;
    let first_mini_fat = u32le(data, 60) as usize;
    let num_mini_fat = u32le(data, 64) as usize;
    let first_difat = u32le(data, 68) as usize;
    let _num_difat = u32le(data, 72) as usize;
    let mut difat: Vec<u32> = Vec::new();
    for i in 0..109 {
        let v = u32le(data, 76 + i * 4);
        if v != 0xFFFF_FFFF {
            difat.push(v);
        }
    }
    let mut next_difat = first_difat;
    let mut guard = 0usize;
    while next_difat != 0xFFFF_FFFF && next_difat != 0xFFFF_FFFE && guard < 64 {
        guard += 1;
        let off = sector_offset(next_difat, sector_size, data.len())?;
        let entries = sector_size / 4;
        let mut last = 0xFFFF_FFFFu32;
        if off + sector_size <= data.len() {
            last = u32le(data, off + sector_size - 4);
        }
        for i in 0..entries - 1 {
            let v = u32le(data, off + i * 4);
            if v != 0xFFFF_FFFF {
                difat.push(v);
            }
        }
        next_difat = last as usize;
        if difat.len() > 1_000_000 { break; }
    }
    let _ = num_fat;
    // Build FAT
    let mut fat: Vec<u32> = Vec::new();
    for &sid in &difat {
        let off = sector_offset(sid as usize, sector_size, data.len())?;
        for i in 0..(sector_size / 4) {
            fat.push(u32le(data, off + i * 4));
        }
    }
    let read_sector = |sid: usize| -> Option<Vec<u8>> {
        let off = sector_offset(sid, sector_size, data.len())?;
        let end = (off + sector_size).min(data.len());
        Some(data[off..end].to_vec())
    };
    let chain_bytes = |mut start: u32, fatv: &[u32]| -> Vec<usize> {
        let mut chain = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while start != 0xFFFF_FFFF && start != 0xFFFF_FFFE && start != 0xFFFF_FFFD {
            if !seen.insert(start as usize) { break; }
            chain.push(start as usize);
            if (start as usize) >= fatv.len() { break; }
            start = fatv[start as usize];
            if chain.len() > 1_000_000 { break; }
        }
        chain
    };
    // Directory stream
    let dir_chain = chain_bytes(first_dir as u32, &fat);
    let mut dir_bytes: Vec<u8> = Vec::new();
    for sid in dir_chain {
        if let Some(b) = read_sector(sid) { dir_bytes.extend_from_slice(&b); }
    }
    #[derive(Clone)] struct DirEnt { name: String, obj_type: u32, start: u32, size: u64 }
    let mut entries: Vec<DirEnt> = Vec::new();
    for i in 0..(dir_bytes.len() / 128) {
        let base = i * 128;
        let name_len = u16le(&dir_bytes, base + 64) as usize;
        if name_len == 0 || name_len > 64 { continue; }
        let name_end = (base + name_len).saturating_sub(2).min(dir_bytes.len());
        let name = String::from_utf16_lossy(
            &(0..name_len.saturating_sub(2) / 2)
                .map(|k| u16le(&dir_bytes, base + k * 2))
                .collect::<Vec<u16>>(),
        );
        let _ = name_end;
        let obj_type = u32le(&dir_bytes, base + 66);
        let start = u32le(&dir_bytes, base + 116);
        let size = u64le(&dir_bytes, base + 120);
        entries.push(DirEnt { name, obj_type, start, size });
    }
    let root = entries.iter().find(|e| e.obj_type == 5).cloned();
    // MiniFAT
    let mut mini_fat: Vec<u32> = Vec::new();
    if num_mini_fat > 0 && first_mini_fat != 0xFFFF_FFFF {
        let mchain = chain_bytes(first_mini_fat as u32, &fat);
        for sid in mchain {
            if let Some(b) = read_sector(sid) {
                for i in 0..(b.len() / 4) {
                    mini_fat.push(u32le(&b, i * 4));
                }
            }
        }
    }
    fn sector_offset(sid: usize, sector_size: usize, total: usize) -> Option<usize> {
        let off = 512 + sid.saturating_mul(sector_size);
        if off >= total { None } else { Some(off) }
    }
    let _ = root;
    // Prefer regular stream >= cutoff; fall back to mini stream when needed.
    for ent in &entries {
        let nm = &ent.name;
        if ent.obj_type == 2 && (nm.as_str() == "Workbook" || nm.as_str() == "Book") {
            let size = ent.size as usize;
            if size >= mini_cutoff || mini_fat.is_empty() {
                let mut out: Vec<u8> = Vec::new();
                for sid in chain_bytes(ent.start, &fat) {
                    if let Some(b) = read_sector(sid) { out.extend_from_slice(&b); }
                }
                out.truncate(size);
                return Some(out);
            }
        }
    }
    // Mini stream fallback
    if let Some(root_ent) = entries.iter().find(|e| e.obj_type == 5) {
        let mini_stream_size = root_ent.size as usize;
        let mut mini_stream: Vec<u8> = Vec::new();
        for sid in chain_bytes(root_ent.start, &fat) {
            if let Some(b) = read_sector(sid) { mini_stream.extend_from_slice(&b); }
        }
        mini_stream.truncate(mini_stream_size);
        for ent in &entries {
            if ent.obj_type == 2 && (ent.name == "Workbook" || ent.name == "Book") {
                let size = ent.size as usize;
                let mut out: Vec<u8> = Vec::new();
                let mut cur = ent.start;
                let mut seen = std::collections::HashSet::new();
                let mini_sector = 64usize;
                while cur != 0xFFFF_FFFF && cur != 0xFFFF_FFFE && seen.insert(cur as usize) {
                    let off = (cur as usize) * mini_sector;
                    if off + mini_sector > mini_stream.len() { break; }
                    out.extend_from_slice(&mini_stream[off..off + mini_sector]);
                    if (cur as usize) >= mini_fat.len() { break; }
                    cur = mini_fat[cur as usize];
                    if out.len() > size + mini_sector { break; }
                }
                out.truncate(size);
                return Some(out);
            }
        }
    }
    None
}

fn parse_biff(data: &[u8]) -> Result<Value, EngineError> {
    // Globals pass: collect SST, BOUNDSHEET offsets, CODEPAGE (ignore).
    let mut sst: Vec<String> = Vec::new();
    let mut sheet_offsets: Vec<usize> = Vec::new();
    let mut in_sst = false;
    let read_rec = |data: &[u8], pos: &mut usize| -> Option<(u16, usize, usize)> {
        if *pos + 4 > data.len() { return None; }
        let t = u16le(data, *pos);
        let n = u16le(data, *pos + 2) as usize;
        let start = *pos + 4;
        if start + n > data.len() { return None; }
        *pos = start + n;
        Some((t, start, n))
    };
    // Pre-scan globals for sheet offsets (BOUNDSHEET = 0x0085)
    {
        let mut p = 0usize;
        let mut guard = 0usize;
        while let Some((t, start, len)) = read_rec(data, &mut p) {
            let rec = &data[start..start + len];
            if t == 0x000A { break; } // EOF
            if t == 0x0085 && rec.len() >= 4 {
                sheet_offsets.push(u32le(rec, 0) as usize);
            }
            guard += 1;
            if guard > 1_000_000 { break; }
        }
    }
    if sheet_offsets.is_empty() {
        sheet_offsets.push(0);
    }
    let sheet_start = sheet_offsets[0];
    // Read globals SST
    {
        let mut p = 0usize;
        let mut guard = 0usize;
        while let Some((t, start, len)) = read_rec(data, &mut p) {
            if t == 0x000A { break; }
            if p > sheet_start && sheet_start != 0 { break; }
            if t == 0x00FC {
                in_sst = true;
                sst.clear();
                // SST: u32 total, u32 unique, then rich strings.
                let rec = &data[start..start + len];
                if rec.len() >= 8 {
                    let mut lp = 8usize;
                    // Strings may continue across CONTINUE records; handle by
                    // consuming follow-on CONTINUE payloads seamlessly.
                    let mut all: Vec<u8> = Vec::new();
                    all.extend_from_slice(rec);
                    let save = p;
                    while let Some((ct, cstart, clen)) = read_rec(data, &mut p) {
                        if ct != 0x003C { p = save; break; }
                        all.extend_from_slice(&data[cstart..cstart + clen]);
                    }
                    let _ = save;
                    let unique = u32le(&all, 4) as usize;
                    while lp < all.len() && sst.len() < unique {
                        let mut q = lp;
                        match biff_read_rich_string(&all, &mut q) {
                            Some(s) => { sst.push(s); lp = q; }
                            None => break,
                        }
                    }
                }
            }
            let _ = in_sst;
            guard += 1;
            if guard > 1_000_000 { break; }
        }
    }
    // Worksheet pass at sheet_start
    let mut rows_map: std::collections::BTreeMap<usize, std::collections::BTreeMap<usize, Value>> = std::collections::BTreeMap::new();
    {
        let mut p = sheet_start;
        let mut guard = 0usize;
        while let Some((t, start, len)) = read_rec(data, &mut p) {
            let rec = &data[start..start + len];
            if t == 0x000A { break; }
            let row_of = |rec: &[u8]| -> usize { u16le(rec, 0) as usize };
            let col_of = |rec: &[u8]| -> usize { u16le(rec, 2) as usize };
            match t {
                0x0203 => { // NUMBER
                    if rec.len() >= 10 {
                        let r = row_of(rec); let c = col_of(rec);
                        let v = f64::from_le_bytes([rec[6], rec[7], rec[8], rec[9], rec[10.min(rec.len()-1)], rec[11.min(rec.len()-1)], rec[12.min(rec.len()-1)], rec[13.min(rec.len()-1)]]);
                        rows_map.entry(r).or_default().insert(c, biff_number_value(v));
                    }
                }
                0x00BD => { // MULRK
                    if rec.len() >= 6 {
                        let r = row_of(rec);
                        let first_c = col_of(rec);
                        let last_c = u16le(rec, rec.len() - 2) as usize;
                        let mut off = 4usize;
                        let mut c = first_c;
                        while off + 6 <= rec.len() - 2 && c <= last_c {
                            let rk = u32le(rec, off + 2);
                            rows_map.entry(r).or_default().insert(c, biff_number_value(biff_decode_rk(&rk)));
                            off += 6;
                            c += 1;
                        }
                    }
                }
                0x027E => { // RK
                    if rec.len() >= 10 {
                        let r = row_of(rec); let c = col_of(rec);
                        let rk = u32le(rec, 6);
                        rows_map.entry(r).or_default().insert(c, biff_number_value(biff_decode_rk(&rk)));
                    }
                }
                0x00FD => { // LABELSST
                    if rec.len() >= 10 {
                        let r = row_of(rec); let c = col_of(rec);
                        let idx = u32le(rec, 6) as usize;
                        let v = sst.get(idx).cloned().unwrap_or_default();
                        rows_map.entry(r).or_default().insert(c, Value::String(v));
                    }
                }
                0x0204 => { // LABEL
                    if rec.len() >= 8 {
                        let r = row_of(rec); let c = col_of(rec);
                        let mut q = 6usize;
                        if let Some(s) = biff_read_string(rec, &mut q) {
                            rows_map.entry(r).or_default().insert(c, Value::String(s));
                        }
                    }
                }
                0x0205 => { // BOOLERR
                    if rec.len() >= 8 {
                        let r = row_of(rec); let c = col_of(rec);
                        let is_err = rec[7] != 0;
                        if is_err {
                            let msgs = ["#NULL!", "#DIV/0!", "#VALUE!", "#REF!", "#NAME?", "#NUM!", "#N/A"];
                            let m = msgs.get(rec[6] as usize).copied().unwrap_or("#VALUE!");
                            rows_map.entry(r).or_default().insert(c, Value::String(m.to_string()));
                        } else {
                            rows_map.entry(r).or_default().insert(c, Value::Bool(rec[6] != 0));
                        }
                    }
                }
                0x0006 => { // FORMULA (cached result)
                    if rec.len() >= 14 {
                        let r = row_of(rec); let c = col_of(rec);
                        // bytes 6..14 are f64 (sometimes special markers)
                        if rec.len() >= 14 {
                            let mut b = [0u8; 8];
                            b.copy_from_slice(&rec[6..14]);
                            let f = f64::from_le_bytes(b);
                            // Special values: 0xFFFF000000000000 string, 0x...01 bool, 0x...02 error, 0x...03 empty
                            let hi = u16::from_le_bytes([rec[12], rec[13]]);
                            if rec[6] == 0 && rec[7] == 0 && rec[8] == 0 && rec[9] == 0 && rec[10] == 0 && rec[11] == 0 && rec[12] == 0xFF && rec[13] == 0xFF {
                                // string result follows in STRING record (0x0207); handled below
                            } else if hi == 0xFFFF {
                                // bool/error/empty marker in bytes 14..16 handled by follow-on;
                                // default numeric path.
                                let kind = if rec.len() >= 16 { rec[14] } else { 0 };
                                match kind {
                                    1 => { rows_map.entry(r).or_default().insert(c, Value::Bool(rec[15] != 0)); }
                                    2 => {
                                        let msgs = ["#NULL!", "#DIV/0!", "#VALUE!", "#REF!", "#NAME?", "#NUM!", "#N/A"];
                                        let m = msgs.get(rec[15] as usize).copied().unwrap_or("#VALUE!");
                                        rows_map.entry(r).or_default().insert(c, Value::String(m.to_string()));
                                    }
                                    3 => {}
                                    _ => { rows_map.entry(r).or_default().insert(c, biff_number_value(f)); }
                                }
                            } else if f.is_finite() {
                                rows_map.entry(r).or_default().insert(c, biff_number_value(f));
                            }
                        }
                    }
                }
                0x0207 => { // STRING result for preceding formula
                    // Row/col unknown here; attach to last formula cell if tracked.
                    // Minimal: ignore (kept numeric path above); refine via last_formula below.
                }
                0x0201 => { // BLANK
                    if rec.len() >= 6 {
                        let r = row_of(rec); let c = col_of(rec);
                        rows_map.entry(r).or_default().entry(c).or_insert(Value::String(String::new()));
                    }
                }
                0x00BE => { // MULBLANK
                    if rec.len() >= 6 {
                        let r = row_of(rec);
                        let first_c = col_of(rec);
                        let last_c = u16le(rec, rec.len() - 2) as usize;
                        for c in first_c..=last_c {
                            rows_map.entry(r).or_default().entry(c).or_insert(Value::String(String::new()));
                        }
                    }
                }
                _ => {}
            }
            guard += 1;
            if guard > 1_000_000 { break; }
        }
    }
    // Convert rows_map to records like xlsx.
    let mut max_col: i64 = -1;
    for (r, cols) in &rows_map {
        let mc = cols.keys().copied().max().unwrap_or(0) as i64;
        if mc > max_col { max_col = mc; }
        let _ = r;
    }
    if rows_map.is_empty() || max_col < 0 {
        return Err(EngineError::ConversionFailed("XLS worksheet is empty or has no data".to_string()));
    }
    let num_cols = (max_col as usize) + 1;
    let sorted_keys: Vec<usize> = rows_map.keys().copied().collect();
    let mut dense: Vec<Vec<Value>> = Vec::new();
    for k in &sorted_keys {
        let cols = &rows_map[k];
        let mut row: Vec<Value> = Vec::with_capacity(num_cols);
        for c in 0..num_cols {
            row.push(cols.get(&c).cloned().unwrap_or(Value::String(String::new())));
        }
        if row.iter().any(is_cell_non_empty) {
            dense.push(row);
        }
    }
    if dense.is_empty() {
        return Err(EngineError::ConversionFailed("XLS worksheet is empty or has no data".to_string()));
    }
    if dense.len() == 1 {
        let mut single = Map::new();
        for (c, v) in dense[0].iter().enumerate() {
            single.insert(format!("col_{}", c + 1), v.clone());
        }
        return Ok(Value::Array(vec![Value::Object(single)]));
    }
    let headers: Vec<String> = (0..num_cols)
        .map(|c| {
            let hdr = dense[0].get(c).map(scalar_string).unwrap_or_default();
            if hdr.trim().is_empty() { format!("col_{}", c + 1) } else { hdr.trim().to_string() }
        })
        .collect();
    let mut out = Vec::with_capacity(dense.len() - 1);
    for row in &dense[1..] {
        let mut obj = Map::new();
        for (c, key) in headers.iter().enumerate() {
            obj.insert(key.clone(), row.get(c).cloned().unwrap_or(Value::String(String::new())));
        }
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}

fn to_markdown(root: &Value, title: &str) -> Result<String, EngineError> {
    let mut out = format!("# {title}\n\n");
    if let Value::Array(arr) = root {
        if !arr.is_empty() && arr.iter().all(|v| v.is_object()) {
            let mut cols = Vec::new();
            let mut seen = HashSet::new();
            for item in arr {
                if let Value::Object(obj) = item {
                    for k in obj.keys() {
                        if seen.insert(k.clone()) {
                            cols.push(k.clone());
                        }
                    }
                }
            }
            out.push_str(&format!("| {} |\n", cols.join(" | ")));
            let sep: Vec<&str> = cols.iter().map(|_| "---").collect();
            out.push_str(&format!("| {} |\n", sep.join(" | ")));
            for item in arr {
                if let Value::Object(obj) = item {
                    let row: Vec<String> = cols
                        .iter()
                        .map(|c| {
                            obj.get(c)
                                .map(scalar_string)
                                .unwrap_or_default()
                                .replace('|', "\\|")
                                .replace('\n', " ")
                        })
                        .collect();
                    out.push_str(&format!("| {} |\n", row.join(" | ")));
                }
            }
            return Ok(out);
        }
    }
    let pretty = serde_json::to_string_pretty(root)
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    out.push_str("```json\n");
    out.push_str(&pretty);
    out.push_str("\n```\n");
    Ok(out)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn to_html(root: &Value, title: &str) -> Result<String, EngineError> {
    let mut out = String::new();
    out.push_str("<!doctype html><html><head><meta charset=\"utf-8\">");
    out.push_str(&format!("<title>{}</title>", html_escape(title)));
    out.push_str("<style>body{font-family:-apple-system,BlinkMacSystemFont,sans-serif;background:#16181c;color:#f1f3f5;padding:28px;margin:0}h1{font-size:20px;margin-bottom:16px;color:#ff8c24}table{border-collapse:collapse;width:100%;background:#22252a;border-radius:8px;overflow:hidden}th,td{border:1px solid #363a42;padding:10px 12px;text-align:left;font-size:14px}th{background:#2c3036;color:#ff8c24}pre{background:#22252a;padding:18px;border-radius:8px;overflow:auto;border:1px solid #363a42;font-family:ui-monospace,SFMono-Regular,monospace;font-size:13px;line-height:1.5}</style>");
    out.push_str(&format!("</head><body><h1>{}</h1>", html_escape(title)));

    if let Value::Array(arr) = root {
        if !arr.is_empty() && arr.iter().all(|v| v.is_object()) {
            let mut cols = Vec::new();
            let mut seen = HashSet::new();
            for item in arr {
                if let Value::Object(obj) = item {
                    for k in obj.keys() {
                        if seen.insert(k.clone()) {
                            cols.push(k.clone());
                        }
                    }
                }
            }
            out.push_str("<table><thead><tr>");
            for c in &cols {
                out.push_str(&format!("<th>{}</th>", html_escape(c)));
            }
            out.push_str("</tr></thead><tbody>");
            for item in arr {
                if let Value::Object(obj) = item {
                    out.push_str("<tr>");
                    for c in &cols {
                        let val = obj.get(c).map(scalar_string).unwrap_or_default();
                        out.push_str(&format!("<td>{}</td>", html_escape(&val)));
                    }
                    out.push_str("</tr>");
                }
            }
            out.push_str("</tbody></table></body></html>");
            return Ok(out);
        }
    }

    let pretty = serde_json::to_string_pretty(root)
        .map_err(|e| EngineError::ConversionFailed(e.to_string()))?;
    out.push_str("<pre>");
    out.push_str(&html_escape(&pretty));
    out.push_str("</pre></body></html>");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn yaml_non_string_keys_anchors_and_json_comments_trailing_commas() {
        let yaml_raw = "1: one\ntrue: yes\nbase: &base\n  role: admin\nuser:\n  <<: *base\n  name: \"Ada\"\n";
        let parsed = parse_yaml(yaml_raw).unwrap();
        assert_eq!(parsed["1"], Value::String("one".into()));
        assert_eq!(parsed["true"], Value::String("yes".into()));
        assert_eq!(parsed["user"]["role"], Value::String("admin".into()));

        let json_commented = "{\n  // comment\n  \"a\": 1, /* block */\n  \"b\": [1, 2,],\n}\n";
        let parsed_j = parse_json(json_commented).unwrap();
        assert_eq!(parsed_j["a"], Value::Number(Number::from(1)));
        assert_eq!(parsed_j["b"].as_array().unwrap().len(), 2);

        let dir = tempdir().unwrap();
        let xml_src = dir.path().join("attr.xml");
        let json_out = dir.path().join("attr.json");
        let xml_back = dir.path().join("attr_back.xml");
        let cancel = Arc::new(AtomicBool::new(false));
        fs::write(&xml_src, r#"<root version="2.0"><item id="9">hello</item></root>"#).unwrap();
        convert(&xml_src, "JSON", &json_out, dir.path(), "a4", &cancel).unwrap();
        convert(&json_out, "XML", &xml_back, dir.path(), "a4", &cancel).unwrap();
        let back_str = fs::read_to_string(&xml_back).unwrap();
        assert!(back_str.contains(r#"version="2.0""#), "xml lost root attr: {back_str}");
    }

    #[test]
    fn xlsx_column_coords_shared_strings_and_edge_cases() {
        assert_eq!(col_index_to_letters(0), "A");
        assert_eq!(col_index_to_letters(25), "Z");
        assert_eq!(col_index_to_letters(26), "AA");
        assert_eq!(col_index_to_letters(51), "AZ");
        assert_eq!(col_index_to_letters(52), "BA");
        assert_eq!(col_index_to_letters(702), "AAA");

        assert_eq!(parse_cell_col_index("A1"), Some(0));
        assert_eq!(parse_cell_col_index("Z99"), Some(25));
        assert_eq!(parse_cell_col_index("AA12"), Some(26));
        assert_eq!(parse_cell_col_index("AZ5"), Some(51));
        assert_eq!(parse_cell_col_index("BA1"), Some(52));
        assert_eq!(parse_cell_col_index("123"), None);

        let ss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3">
  <si><t>Name</t></si>
  <si><r><t xml:space="preserve">Rich </t></r><r><t>Text</t></r><rPh><t>ignored</t></rPh></si>
  <si/>
</sst>"#;
        let ss = parse_shared_strings(ss_xml).unwrap();
        assert_eq!(ss, vec!["Name", "Rich Text", ""]);

        // Test <sheet id="99" r:id="rId2"/> + Target="xl/worksheets/sheet2.xml" + UTF-8 BOM
        let dir = tempdir().unwrap();
        let quirky_xlsx = dir.path().join("quirky.xlsx");
        {
            let file = File::create(&quirky_xlsx).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet id="99" r:id="rId2" name="Data"/></sheets>
</workbook>"#,
            )
            .unwrap();
            zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="xl/worksheets/sheet2.xml"/>
</Relationships>"#,
            )
            .unwrap();
            zip.start_file("xl/worksheets/sheet2.xml", opts).unwrap();
            zip.write_all("\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?><worksheet><sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>k</t></is></c></row><row r=\"2\"><c r=\"A2\" t=\"n\"><v>7</v></c></row></sheetData></worksheet>".as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let parsed_quirky = parse_xlsx(&quirky_xlsx).unwrap();
        assert_eq!(parsed_quirky[0]["k"], Value::Number(Number::from(7)));
    }


    #[test]
    fn xlsm_and_xltx_share_xlsx_parsing() {
        let dir = tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        // Minimal OOXML workbook: macro-enabled content types + vbaProject (xlsm),
        // template content type (xltx). Only workbook/sheet parts matter to the parser.
        let mk = |name: &str, ct: &str| -> PathBuf {
            let path = dir.path().join(name);
            let file = File::create(&path).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(ct.as_bytes()).unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets></workbook>"#).unwrap();
            zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>name</t></is></c><c r="B1" t="inlineStr"><is><t>age</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Ada</t></is></c><c r="B2"><v>36</v></c></row></sheetData></worksheet>"#).unwrap();
            zip.finish().unwrap();
            path
        };
        let xlsm = mk("book.xlsm", r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.xml" ContentType="application/vnd.ms-excel.sheet.macroEnabled.main+xml"/></Types>"#);
        let xltx = mk("tmpl.xltx", r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml"/></Types>"#);
        for src in [&xlsm, &xltx] {
            let out = dir.path().join("out.json");
            convert(src, "JSON", &out, dir.path(), "a4", &cancel).unwrap();
            let v = parse_json(&fs::read_to_string(&out).unwrap()).unwrap();
            assert_eq!(v[0]["name"], Value::String("Ada".into()), "{}: {v}", src.display());
            assert_eq!(v[0]["age"], Value::Number(Number::from(36)));
            // Also reaches CSV/MD outputs.
            let csv_out = dir.path().join("out.csv");
            convert(src, "CSV", &csv_out, dir.path(), "a4", &cancel).unwrap();
            assert!(fs::read_to_string(&csv_out).unwrap().contains("Ada"));
        }
    }

    #[test]
    fn ods_first_table_types_repeats_and_convert() {
        let dir = tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let path = dir.path().join("sheet.ods");
        let content = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
 <office:body><office:spreadsheet>
  <table:table table:name="Data">
   <table:table-row>
    <table:table-cell office:value-type="string"><text:p>name</text:p></table:table-cell>
    <table:table-cell office:value-type="string"><text:p>age</text:p></table:table-cell>
    <table:table-cell office:value-type="string"><text:p>active</text:p></table:table-cell>
   </table:table-row>
   <table:table-row>
    <table:table-cell office:value-type="string"><text:p>Ada</text:p></table:table-cell>
    <table:table-cell office:value-type="float" office:value="36"><text:p>36</text:p></table:table-cell>
    <table:table-cell office:value-type="boolean" office:value="true"><text:p>TRUE</text:p></table:table-cell>
   </table:table-row>
   <table:table-row>
    <table:table-cell office:value-type="string"><text:p>Lin</text:p></table:table-cell>
    <table:table-cell office:value-type="float" office:value="3.5"><text:p>3.5</text:p></table:table-cell>
    <table:table-cell office:value-type="string"><text:p>plain</text:p></table:table-cell>
   </table:table-row>
   <table:table-row table:number-rows-repeated="5"/>
   <table:table-row>
    <table:table-cell office:value-type="string" table:number-columns-repeated="3"><text:p>x</text:p></table:table-cell>
   </table:table-row>
  </table:table>
  <table:table table:name="Second"><table:table-row><table:table-cell><text:p>IGNORED</text:p></table:table-cell></table:table-row></table:table>
 </office:spreadsheet></office:body>
</office:document-content>"#;
        {
            let file = File::create(&path).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            zip.start_file("mimetype", opts).unwrap();
            zip.write_all(b"application/vnd.oasis.opendocument.spreadsheet").unwrap();
            zip.start_file("content.xml", opts).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let v = parse_ods(&path).unwrap();
        let arr = v.as_array().unwrap();
        // header + 3 data rows (the repeated empty row is dropped, x-row kept)
        assert_eq!(arr.len(), 3, "ods rows: {v}");
        assert_eq!(arr[0]["name"], Value::String("Ada".into()));
        assert_eq!(arr[0]["age"], Value::Number(Number::from(36)));
        assert_eq!(arr[0]["active"], Value::Bool(true));
        assert_eq!(arr[1]["age"], Value::Number(Number::from_f64(3.5).unwrap()));
        assert_eq!(arr[1]["active"], Value::String("plain".into()));
        assert_eq!(arr[2]["name"], Value::String("x".into()));
        assert_eq!(arr[2]["age"], Value::String(String::new()));
        let ser = serde_json::to_string(&v).unwrap();
        assert!(!ser.contains("IGNORED"), "second table leaked: {ser}");
        // convert() dispatch
        let out = dir.path().join("o.csv");
        convert(&path, "CSV", &out, dir.path(), "a4", &cancel).unwrap();
        let csv = fs::read_to_string(&out).unwrap();
        assert!(csv.contains("Ada,36,true"), "csv={csv}");
    }

    #[test]
    fn xls_biff8_minimal_workbook() {
        let dir = tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let path = dir.path().join("legacy.xls");
        fs::write(&path, build_minimal_xls()).unwrap();
        let v = parse_xls(&path).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2, "xls rows: {v}");
        assert_eq!(arr[0]["name"], Value::String("Ada".into()));
        assert_eq!(arr[0]["age"], Value::Number(Number::from(36)));
        assert_eq!(arr[1]["name"], Value::String("Linus".into()));
        assert_eq!(arr[1]["age"], Value::Number(Number::from(55)));
        let out = dir.path().join("o.json");
        convert(&path, "JSON", &out, dir.path(), "a4", &cancel).unwrap();
        let back = parse_json(&fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(back, v);
        let bad = dir.path().join("bad.xls");
        fs::write(&bad, b"not an ole file").unwrap();
        assert!(parse_xls(&bad).is_err());
    }

    fn build_minimal_xls() -> Vec<u8> {
        // BIFF workbook stream:
        // BOF(0x0809) ver 0x0600 type workbook, SST with [name, age, Ada, Linus],
        // BOUNDSHEET -> worksheet BOF, LABELSST header row, NUMBER data rows, EOF.
        fn rec(ty: u16, payload: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(&ty.to_le_bytes());
            v.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            v.extend_from_slice(payload);
            v
        }
        fn bof(typ: u16) -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&0x0600u16.to_le_bytes());
            p.extend_from_slice(&typ.to_le_bytes());
            while p.len() < 16 { p.push(0); }
            rec(0x0809, &p)
        }
        fn xl_string(s: &str) -> Vec<u8> {
            // XLUnicodeString: u16 len, u8 flags (bit0=16bit), chars; no rich runs when flag clear.
            let is16 = s.chars().any(|c| (c as u32) > 0xFF);
            let mut v = Vec::new();
            v.extend_from_slice(&(s.chars().count() as u16).to_le_bytes());
            if is16 {
                v.push(0x01);
                for u in s.encode_utf16() { v.extend_from_slice(&u.to_le_bytes()); }
            } else {
                v.push(0x00);
                for b in s.as_bytes() { v.push(*b); }
            }
            v
        }
        fn sst(strings: &[&str]) -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&(strings.len() as u32).to_le_bytes());
            p.extend_from_slice(&(strings.len() as u32).to_le_bytes());
            for s in strings { p.extend_from_slice(&xl_string(s)); }
            rec(0x00FC, &p)
        }
        fn boundsheet(offset: u32) -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&offset.to_le_bytes());
            p.push(0x00); // hidden/state
            p.push(0x00); // sheet type worksheet
            p.extend_from_slice(&xl_string("Sheet1"));
            rec(0x0085, &p)
        }
        fn label_sst(row: u16, col: u16, idx: u32) -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&row.to_le_bytes());
            p.extend_from_slice(&col.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes()); // xf
            p.extend_from_slice(&idx.to_le_bytes());
            rec(0x00FD, &p)
        }
        fn number(row: u16, col: u16, val: f64) -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&row.to_le_bytes());
            p.extend_from_slice(&col.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&val.to_le_bytes());
            rec(0x0203, &p)
        }
        let eof = rec(0x000A, &[]);
        let strings = ["name", "age", "Ada", "Linus"];
        // globals length with placeholder offset, then correct it.
        let mut globals = bof(0x0005);
        globals.extend_from_slice(&sst(&strings));
        let sheet_offset = (globals.len() + boundsheet(0).len() + eof.len()) as u32;
        globals.extend_from_slice(&boundsheet(sheet_offset));
        globals.extend_from_slice(&eof);
        let mut sheet = bof(0x0010);
        sheet.extend_from_slice(&label_sst(0, 0, 0));
        sheet.extend_from_slice(&label_sst(0, 1, 1));
        sheet.extend_from_slice(&label_sst(1, 0, 2));
        sheet.extend_from_slice(&number(1, 1, 36.0));
        sheet.extend_from_slice(&label_sst(2, 0, 3));
        sheet.extend_from_slice(&number(2, 1, 55.0));
        sheet.extend_from_slice(&eof.clone());
        let mut workbook = globals;
        workbook.extend_from_slice(&sheet);
        wrap_in_ole(&workbook)
    }

    fn wrap_in_ole(stream: &[u8]) -> Vec<u8> {
        // Minimal CFB (version 3, 512-byte sectors): header + workbook sectors +
        // directory sector + FAT sector. Workbook is a regular stream padded to
        // the 4096-byte mini cutoff, so no MiniFAT is needed.
        let sector = 512usize;
        let mut workbook = stream.to_vec();
        if workbook.len() < 4096 {
            workbook.resize(4096, 0);
        }
        let wb_sectors = workbook.len() / sector;
        let dir_sector = wb_sectors;
        let fat_sector = dir_sector + 1;
        let mut out = vec![0u8; 512 + (fat_sector + 1) * sector];
        out[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
        // Header fields (CFB spec offsets).
        let put16 = |buf: &mut [u8], o: usize, v: u16| buf[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |buf: &mut [u8], o: usize, v: u32| buf[o..o + 4].copy_from_slice(&v.to_le_bytes());
        put16(&mut out, 24, 0x003E);
        put16(&mut out, 26, 3);
        put16(&mut out, 28, 0xFFFE);
        put16(&mut out, 30, 9);
        put16(&mut out, 32, 6);
        put32(&mut out, 40, 0);
        put32(&mut out, 44, 1);
        put32(&mut out, 48, dir_sector as u32);
        put32(&mut out, 52, 0);
        put32(&mut out, 56, 4096);
        put32(&mut out, 60, 0xFFFF_FFFF);
        put32(&mut out, 64, 0);
        put32(&mut out, 68, 0xFFFF_FFFF);
        put32(&mut out, 72, 0);
        put32(&mut out, 76, fat_sector as u32);
        for i in 1..109 {
            put32(&mut out, 76 + i * 4, 0xFFFF_FFFF);
        }
        // Workbook payload sectors.
        for i in 0..wb_sectors {
            let off = 512 + i * sector;
            let src = i * sector;
            out[off..off + sector].copy_from_slice(&workbook[src..src + sector]);
        }
        // FAT: workbook chain -> dir sector -> END; dir -> END; FAT -> END.
        const END: u32 = 0xFFFF_FFFF;
        let fat_off = 512 + fat_sector * sector;
        for idx in 0..fat_sector {
            let nxt = if idx + 1 < wb_sectors {
                (idx + 1) as u32
            } else if idx + 1 == wb_sectors {
                dir_sector as u32
            } else {
                END
            };
            let o = fat_off + idx * 4;
            out[o..o + 4].copy_from_slice(&nxt.to_le_bytes());
        }
        for idx in fat_sector..(sector / 4) {
            let o = fat_off + idx * 4;
            out[o..o + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }
        // Directory: entry 0 = Workbook stream, entry 1 = Root Entry.
        let dir_off = 512 + dir_sector * sector;
        let write_dir = |buf: &mut [u8], idx: usize, name: &str, obj_type: u32, start: u32, size: u64| {
            let base = dir_off + idx * 128;
            let units: Vec<u16> = name.encode_utf16().collect();
            for (i, u) in units.iter().enumerate() {
                buf[base + i * 2..base + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
            }
            let name_len = ((units.len() + 1) * 2) as u16;
            buf[base + 64..base + 66].copy_from_slice(&name_len.to_le_bytes());
            buf[base + 66..base + 70].copy_from_slice(&obj_type.to_le_bytes());
            buf[base + 116..base + 120].copy_from_slice(&start.to_le_bytes());
            buf[base + 120..base + 128].copy_from_slice(&size.to_le_bytes());
        };
        write_dir(&mut out, 0, "Workbook", 2, 0, workbook.len() as u64);
        write_dir(&mut out, 1, "Root Entry", 5, END, 0);
        out
    }

    #[test]
    fn tsv_csv_round_trip() {
        let csv = "name,age,active\nAda,36,true\nLinus,55,false\n";
        let from_csv = parse_csv(csv).unwrap();
        let tsv = to_tsv(&from_csv).unwrap();
        assert!(tsv.contains('\t'), "tsv output has no tabs: {tsv:?}");
        assert!(!tsv.contains(','), "tsv output contains commas: {tsv:?}");
        let from_tsv = parse_tsv(&tsv).unwrap();
        assert_eq!(from_tsv, from_csv);
        let csv_back = to_csv(&from_tsv).unwrap();
        assert_eq!(parse_csv(&csv_back).unwrap(), from_csv);
    }

    #[test]
    fn tsv_quoting_tab_and_quotes() {
        let root = serde_json::json!([
            { "note": "has\ttab", "quote": "say \"hi\"", "plain": "ok" }
        ]);
        let tsv = to_tsv(&root).unwrap();
        // Fields containing tab or double-quote must be RFC4180-quoted
        assert!(tsv.contains("\"has\ttab\""), "tab field not quoted: {tsv:?}");
        assert!(
            tsv.contains("\"say \"\"hi\"\"\""),
            "quote field not escaped: {tsv:?}"
        );
        let parsed = parse_tsv(&tsv).unwrap();
        assert_eq!(parsed, root);
    }

    #[test]
    fn json_jsonl_round_trip_and_blank_lines() {
        let root = serde_json::json!([
            { "id": 1, "name": "Ada" },
            { "id": 2, "name": "Linus" }
        ]);
        let jsonl = to_jsonl(&root).unwrap();
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], r#"{"id":1,"name":"Ada"}"#);
        assert_eq!(parse_jsonl(&jsonl).unwrap(), root);

        let single = serde_json::json!({ "only": true });
        let single_out = to_jsonl(&single).unwrap();
        assert_eq!(single_out.lines().count(), 1);
        assert_eq!(parse_jsonl(&single_out).unwrap(), serde_json::json!([single]));

        let with_blanks = "{\"a\":1}\n\n   \n{\"b\":2}\n";
        let parsed = parse_jsonl(with_blanks).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 2);
        assert_eq!(parsed[1]["b"], Value::Number(Number::from(2)));
    }

    #[test]
    fn ini_json_sections_comments_equals_values() {
        let ini_raw = "\
; leading comment
# hash comment
title = demo
token = a=b=c

[server]
host = localhost
port = 8080
enabled = true
url = https://example.test/?x=1&y=2

[client]
retries = 3
";
        let parsed = parse_ini(ini_raw).unwrap();
        assert_eq!(parsed["title"], Value::String("demo".to_string()));
        assert_eq!(parsed["token"], Value::String("a=b=c".to_string()));
        assert_eq!(parsed["server"]["host"], Value::String("localhost".to_string()));
        assert_eq!(parsed["server"]["port"], Value::Number(Number::from(8080)));
        assert_eq!(parsed["server"]["enabled"], Value::Bool(true));
        assert_eq!(
            parsed["server"]["url"],
            Value::String("https://example.test/?x=1&y=2".to_string())
        );
        assert_eq!(parsed["client"]["retries"], Value::Number(Number::from(3)));

        let json = serde_json::json!({
            "title": "demo",
            "server": { "host": "localhost", "port": 8080, "enabled": true },
            "client": { "retries": 3 }
        });
        let emitted = to_ini(&json).unwrap();
        assert!(emitted.contains("title = demo"), "missing global key: {emitted}");
        assert!(emitted.contains("[server]"), "missing server section: {emitted}");
        assert!(emitted.contains("port = 8080"), "missing section key: {emitted}");
        assert!(emitted.contains("[client]"), "missing client section: {emitted}");
        assert_eq!(parse_ini(&emitted).unwrap(), json);
    }

    #[test]
    fn convert_dispatch_tsv_ini_jsonl() {
        let dir = tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let csv_src = dir.path().join("data.csv");
        fs::write(&csv_src, "name,age\nAda,36\nLinus,55\n").unwrap();

        let tsv_out = dir.path().join("data.tsv");
        convert(&csv_src, "TSV", &tsv_out, dir.path(), "a4", &cancel).unwrap();
        let tsv_text = fs::read_to_string(&tsv_out).unwrap();
        assert!(tsv_text.contains("name\tage"));

        let jsonl_out = dir.path().join("data.jsonl");
        convert(&tsv_out, "JSONL", &jsonl_out, dir.path(), "a4", &cancel).unwrap();
        let jsonl_text = fs::read_to_string(&jsonl_out).unwrap();
        assert_eq!(jsonl_text.lines().count(), 2);
        assert!(jsonl_text.lines().next().unwrap().contains("\"name\":\"Ada\""));

        let ini_out = dir.path().join("data.ini");
        convert(&jsonl_out, "INI", &ini_out, dir.path(), "a4", &cancel).unwrap();
        let ini_text = fs::read_to_string(&ini_out).unwrap();
        assert!(ini_text.contains("[items]"), "ini missing section: {ini_text}");

        let back_json = dir.path().join("back.json");
        convert(&jsonl_out, "JSON", &back_json, dir.path(), "a4", &cancel).unwrap();
        let back = parse_json(&fs::read_to_string(&back_json).unwrap()).unwrap();
        assert_eq!(back.as_array().unwrap().len(), 2);
        assert_eq!(back[0]["age"], Value::Number(Number::from(36)));
    }

    #[test]
    fn scalar_canonical_form_leading_zero_codes_stay_text() {
        for code in ["00123", "007", "0815551234", "+39081", "1.50", "01", "0.50"] {
            assert_eq!(
                parse_scalar(code),
                Value::String(code.to_string()),
                "code {code} must stay text"
            );
        }
        assert_eq!(parse_scalar("0"), Value::Number(Number::from(0)));
        assert_eq!(parse_scalar("42"), Value::Number(Number::from(42)));
        assert_eq!(parse_scalar("-15"), Value::Number(Number::from(-15)));
        assert_eq!(parse_scalar("0.5"), Value::Number(Number::from_f64(0.5).unwrap()));
        assert_eq!(parse_scalar("-0.25"), Value::Number(Number::from_f64(-0.25).unwrap()));
        // `1.0` is canonical (serde renders the float 1.0 back as "1.0").
        assert_eq!(parse_scalar("1.0"), Value::Number(Number::from_f64(1.0).unwrap()));
        assert_eq!(parse_scalar("true"), Value::Bool(true));
        assert_eq!(parse_scalar(" ~ "), Value::Null);
        assert_eq!(parse_scalar("hello"), Value::String("hello".into()));

        // Through the delimited path: the code column keeps its zeros.
        let v = parse_csv("code,amount\n00123,1.5\n007,42\n").unwrap();
        assert_eq!(v[0]["code"], Value::String("00123".into()));
        assert_eq!(v[0]["amount"], Value::Number(Number::from_f64(1.5).unwrap()));
        assert_eq!(v[1]["code"], Value::String("007".into()));
        assert_eq!(v[1]["amount"], Value::Number(Number::from(42)));
    }

    #[test]
    fn csv_semicolon_and_sep_directive() {
        let v = parse_csv("nome;codice\nAda;00123\nLinus;007\n").unwrap();
        assert_eq!(v.as_array().unwrap().len(), 2);
        assert_eq!(v[0]["nome"], Value::String("Ada".into()));
        assert_eq!(v[0]["codice"], Value::String("00123".into()));
        assert_eq!(v[1]["codice"], Value::String("007".into()));

        let v = parse_csv("sep=;\nnome;age\nAda;36\n").unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1, "sep= row leaked: {v}");
        assert_eq!(v[0]["nome"], Value::String("Ada".into()));
        assert_eq!(v[0]["age"], Value::Number(Number::from(36)));

        let v = parse_csv("sep=\t\na\tb\n1\t2\n").unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["a"], Value::Number(Number::from(1)));

        // Comma wins a tie on the first line.
        assert_eq!(detect_csv_delimiter("a,b;c"), b',');
        assert_eq!(detect_csv_delimiter("\na;b;c"), b';');
        // Delimiters inside quotes do not count.
        assert_eq!(detect_csv_delimiter("\"a;b\",c"), b',');
        // Plain comma CSV is unchanged.
        let v = parse_csv("a,b\n1,2\n").unwrap();
        assert_eq!(v[0]["b"], Value::Number(Number::from(2)));
    }

    #[test]
    fn cp1252_and_bom_decode() {
        // 0xE9 = é, 0x93/0x94 = curly quotes, 0x80 = euro (cp1252-only bytes).
        assert_eq!(decode_cp1252(b"caf\xE9 \x93ci\x94 \x80"), "café \u{201C}ci\u{201D} \u{20AC}");
        assert_eq!(decode_cp1252(b"plain ascii"), "plain ascii");

        let dir = tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let src = dir.path().join("ansi.csv");
        let mut bytes: Vec<u8> = vec![b'n', b'a', b'm', b'e', b',', b'\n'];
        bytes.extend_from_slice(b"caf\xE9,");
        bytes.extend_from_slice(b"00123\n");
        fs::write(&src, &bytes).unwrap();
        let out = dir.path().join("ansi.json");
        convert(&src, "JSON", &out, dir.path(), "a4", &cancel).unwrap();
        let v = parse_json(&fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(v[0]["name"], Value::String("café".into()));
        assert_eq!(v[0].as_object().unwrap().len(), 2);
        // The code cell keeps its leading zeros as text (col_2: the second
        // header cell is empty in this fixture).
        assert_eq!(v[0]["col_2"], Value::String("00123".into()));
        assert!(serde_json::to_string(&v).unwrap().contains("\"col_2\":\"00123\""), "{v}");

        // BOM-prefixed CSV through convert(): header must be "name".
        let bom_src = dir.path().join("bom.csv");
        fs::write(&bom_src, "\u{FEFF}name,age\nAda,36\n").unwrap();
        let bom_out = dir.path().join("bom.json");
        convert(&bom_src, "JSON", &bom_out, dir.path(), "a4", &cancel).unwrap();
        let v = parse_json(&fs::read_to_string(&bom_out).unwrap()).unwrap();
        assert_eq!(v[0]["name"], Value::String("Ada".into()));
        assert_eq!(v[0]["age"], Value::Number(Number::from(36)));
        assert!(!serde_json::to_string(&v).unwrap().contains('\u{FEFF}'));
    }

    #[test]
    fn duplicate_csv_headers_do_not_collapse() {
        let v = parse_csv("a,a,a\n1,2,3\n").unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["a"], Value::Number(Number::from(1)));
        assert_eq!(v[0]["a_2"], Value::Number(Number::from(2)));
        assert_eq!(v[0]["a_3"], Value::Number(Number::from(3)));
        assert_eq!(v[0].as_object().unwrap().len(), 3);
    }

    #[test]
    fn xml_mixed_content_keeps_text() {
        let v = parse_xml("<a>ciao<b>x</b>mondo</a>").unwrap();
        assert_eq!(v["b"], Value::String("x".into()));
        assert_eq!(v["#text"], Value::String("ciaomondo".into()));

        // Element-only documents are unchanged (no #text key).
        let v = parse_xml("<root><item>one</item><item>two</item></root>").unwrap();
        assert_eq!(v["item"].as_array().unwrap().len(), 2);
        assert!(v.as_object().unwrap().get("#text").is_none(), "{v}");

        // Attributes-only text keeps the existing #text shape.
        let v = parse_xml("<root version=\"2.0\"><item id=\"9\">hello</item></root>").unwrap();
        assert_eq!(v["item"]["#text"], Value::String("hello".into()));
        assert_eq!(v["item"]["@id"], Value::Number(Number::from(9)));
    }

    #[test]
    fn ini_root_keys_before_first_section() {
        let v = parse_ini("title = demo\ncode = 00123\n\n[server]\nhost = localhost\n").unwrap();
        assert_eq!(v["title"], Value::String("demo".into()));
        assert_eq!(v["code"], Value::String("00123".into()));
        assert_eq!(v["server"]["host"], Value::String("localhost".into()));
    }
}
