//! Zero-dependency config file loader for `--config <file>`.

use std::fs;
use std::io::Read as _;

use crate::getopt::OptError;
use crate::parse::{ArgKind, OptId, find_compiled_option, option_exists_any_build};

/// Upper bound on config file size (1 MiB) to guard against device/binary inputs.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// A parsed directive from a `--config` file preserving explicit boolean `false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigEntry {
    pub id: OptId,
    pub long: &'static str,
    pub value: ConfigValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfigValue {
    Bool(bool),
    Value(String),
}

/// Reads `path` from disk and parses it into synthetic `--long [value]` tokens.
pub fn load_file(path: &str) -> Result<Vec<String>, OptError> {
    Ok(entries_to_tokens(&load_entries(path)?))
}

/// Reads `path` from disk and parses it into typed config entries.
pub(crate) fn load_entries(path: &str) -> Result<Vec<ConfigEntry>, OptError> {
    let file = fs::File::open(path).map_err(|err| OptError::InvalidValue {
        option: "--config".into(),
        message: format!("cannot read config file '{path}': {err}"),
        show_usage: false,
    })?;
    let mut raw = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|err| OptError::InvalidValue {
            option: "--config".into(),
            message: format!("cannot read config file '{path}': {err}"),
            show_usage: false,
        })?;
    if raw.len() as u64 > MAX_CONFIG_BYTES {
        return Err(OptError::InvalidValue {
            option: "--config".into(),
            message: format!("config file '{path}' exceeds {MAX_CONFIG_BYTES} byte limit"),
            show_usage: false,
        });
    }
    let contents = String::from_utf8(raw).map_err(|_| OptError::InvalidValue {
        option: "--config".into(),
        message: format!("config file '{path}' is not valid UTF-8"),
        show_usage: false,
    })?;
    parse_entries(&contents, path)
}

/// Parses config file text into synthetic `--long [value]` argv tokens.
pub fn parse_str(contents: &str, source: &str) -> Result<Vec<String>, OptError> {
    Ok(entries_to_tokens(&parse_entries(contents, source)?))
}

/// Converts typed config entries to CLI tokens, resolving repeated booleans last-wins.
fn entries_to_tokens(entries: &[ConfigEntry]) -> Vec<String> {
    let mut last_bool: Vec<(OptId, usize, bool)> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        if let ConfigValue::Bool(enabled) = entry.value {
            if let Some(slot) = last_bool.iter_mut().find(|(id, _, _)| *id == entry.id) {
                *slot = (entry.id, idx, enabled);
            } else {
                last_bool.push((entry.id, idx, enabled));
            }
        }
    }
    let mut tokens = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        match &entry.value {
            ConfigValue::Bool(_) => {
                if last_bool
                    .iter()
                    .any(|(id, last_idx, on)| *id == entry.id && *last_idx == idx && *on)
                {
                    tokens.push(format!("--{}", entry.long));
                }
            }
            ConfigValue::Value(v) => {
                tokens.push(format!("--{}", entry.long));
                tokens.push(v.clone());
            }
        }
    }
    tokens
}

/// Parses config file text into typed directives preserving explicit `false` values.
pub(crate) fn parse_entries(contents: &str, source: &str) -> Result<Vec<ConfigEntry>, OptError> {
    let mut entries = Vec::new();
    for (idx, raw_line) in contents.lines().enumerate() {
        let line_no = idx + 1;
        let line = if line_no == 1 {
            raw_line.strip_prefix('\u{FEFF}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') {
            parse_section_header(trimmed, source, line_no)?;
            continue;
        }
        let (raw_key, rest) = split_key_rest(trimmed);
        let key = raw_key.strip_prefix("--").unwrap_or(raw_key);
        if key.is_empty() {
            return Err(syntax_err(
                source,
                line_no,
                "expected 'key = value' or flag name",
            ));
        }
        let normalized = key.replace('_', "-");
        if normalized == "config" {
            return Err(syntax_err(
                source,
                line_no,
                "nested 'config' is not allowed inside a config file",
            ));
        }
        if normalized == "help" || normalized == "version" {
            return Err(syntax_err(
                source,
                line_no,
                &format!("'{key}' cannot be set in a config file"),
            ));
        }
        let Some(spec) = find_compiled_option(&normalized) else {
            let msg = if option_exists_any_build(&normalized) {
                format!("option '{key}' is not enabled in this build")
            } else {
                format!("unknown option '{key}'")
            };
            return Err(syntax_err(source, line_no, &msg));
        };
        debug_assert!(spec.id != OptId::Config);
        let (had_eq, value) = parse_value(rest, source, line_no)?;
        match spec.kind {
            ArgKind::None => match value {
                None if !had_eq => entries.push(ConfigEntry {
                    id: spec.id,
                    long: spec.long,
                    value: ConfigValue::Bool(true),
                }),
                None => {
                    return Err(syntax_err(
                        source,
                        line_no,
                        &format!("missing boolean value for '{key}'"),
                    ));
                }
                Some(v) => match parse_bool(&v) {
                    Some(enabled) => entries.push(ConfigEntry {
                        id: spec.id,
                        long: spec.long,
                        value: ConfigValue::Bool(enabled),
                    }),
                    None => {
                        return Err(syntax_err(
                            source,
                            line_no,
                            &format!(
                                "invalid boolean value '{v}' for '{key}' (expected true/false)"
                            ),
                        ));
                    }
                },
            },
            ArgKind::Required => match value {
                Some(v) => entries.push(ConfigEntry {
                    id: spec.id,
                    long: spec.long,
                    value: ConfigValue::Value(v),
                }),
                None => {
                    return Err(syntax_err(
                        source,
                        line_no,
                        &format!("option '{key}' requires a value"),
                    ));
                }
            },
        }
    }
    Ok(entries)
}

fn parse_section_header(line: &str, source: &str, line_no: usize) -> Result<(), OptError> {
    let Some(close) = line.find(']') else {
        return Err(syntax_err(source, line_no, "malformed section header"));
    };
    let name = line[1..close].trim();
    let tail = line[close + 1..].trim();
    if name.is_empty() || (!tail.is_empty() && !tail.starts_with('#') && !tail.starts_with(';')) {
        return Err(syntax_err(source, line_no, "malformed section header"));
    }
    Ok(())
}

fn split_key_rest(line: &str) -> (&str, &str) {
    let end = line
        .find(|c: char| c == '=' || c.is_ascii_whitespace())
        .unwrap_or(line.len());
    (&line[..end], &line[end..])
}

fn parse_value(
    rest: &str,
    source: &str,
    line_no: usize,
) -> Result<(bool, Option<String>), OptError> {
    let mut s = rest.trim_start();
    let had_eq = if let Some(after) = s.strip_prefix('=') {
        s = after.trim_start();
        true
    } else {
        false
    };
    if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
        return Ok((had_eq, None));
    }
    if let Some(after_open) = s.strip_prefix('"') {
        let value = parse_double_quoted(after_open, source, line_no)?;
        return Ok((had_eq, Some(value)));
    }
    if let Some(after_open) = s.strip_prefix('\'') {
        let value = parse_single_quoted(after_open, source, line_no)?;
        return Ok((had_eq, Some(value)));
    }
    let clean = strip_inline_comment(s).trim_end();
    if clean.is_empty() {
        Ok((had_eq, None))
    } else {
        Ok((had_eq, Some(clean.to_owned())))
    }
}

fn parse_double_quoted(s: &str, source: &str, line_no: usize) -> Result<String, OptError> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                let tail = chars.as_str().trim();
                if !tail.is_empty() && !tail.starts_with('#') && !tail.starts_with(';') {
                    return Err(syntax_err(
                        source,
                        line_no,
                        "unexpected trailing characters after quoted value",
                    ));
                }
                return Ok(out);
            }
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => {
                    return Err(syntax_err(source, line_no, "unterminated quoted string"));
                }
            },
            c => out.push(c),
        }
    }
    Err(syntax_err(source, line_no, "unterminated quoted string"))
}

fn parse_single_quoted(s: &str, source: &str, line_no: usize) -> Result<String, OptError> {
    let Some((value, tail)) = s.split_once('\'') else {
        return Err(syntax_err(source, line_no, "unterminated quoted string"));
    };
    let tail = tail.trim();
    if !tail.is_empty() && !tail.starts_with('#') && !tail.starts_with(';') {
        return Err(syntax_err(
            source,
            line_no,
            "unexpected trailing characters after quoted value",
        ));
    }
    Ok(value.to_owned())
}

/// Strips a trailing `#` or `;` comment when preceded by whitespace.
fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if (b == b'#' || b == b';') && idx > 0 && bytes[idx - 1].is_ascii_whitespace() {
            return &s[..idx];
        }
    }
    s
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn syntax_err(source: &str, line_no: usize, detail: &str) -> OptError {
    OptError::InvalidValue {
        option: "--config".into(),
        message: format!("{source}:{line_no}: {detail}"),
        show_usage: false,
    }
}
