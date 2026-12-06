use std::collections::{BTreeMap, BTreeSet};

use crate::model::ContainerConfig;

/// Maximum metadata entries processed per container to bound CPU/memory on adversarial inspect inputs.
pub const MAX_METADATA_ENTRIES: usize = 4096;
/// Maximum single metadata key or value size in bytes (64 KiB).
pub const MAX_METADATA_VALUE_BYTES: usize = 64 * 1024;

/// Extracted `SERVICE_*` and `SERVICE_<port>_*` metadata for a single exposed port.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedMetadata {
    pub values: BTreeMap<String, String>,
    pub from_port: BTreeSet<String>,
}

/// Reproduce upstream `bridge/util.go:recParseEscapedComma` byte-for-byte,
/// iteratively (so arbitrarily long comma chains cannot overflow the call stack).
///
/// Important upstream quirk preserved for compatibility:
/// `recParseEscapedComma` builds its output with `append(rec(rest), head)`, which
/// **reverses** the order of comma-separated tokens within a single string.
/// For example: `"foo,bar,baz"` -> `["baz", "bar", "foo"]`.
/// Empty segments (leading, trailing, or consecutive unescaped commas) are dropped.
/// An escaped comma `\,` is unescaped to `,` (a preceding `\` byte is removed even
/// if there were multiple backslashes, matching `str[offset+index-1:offset+index] != "\\"`).
#[must_use]
pub fn parse_escaped_comma(input: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut rest = input;

    while !rest.is_empty() {
        rest = rest.trim_start_matches(',');
        if rest.is_empty() {
            break;
        }

        let mut current = String::new();
        let bytes = rest.as_bytes();
        let mut cursor = 0usize;
        let mut split_at: Option<usize> = None;

        while cursor < bytes.len() {
            let Some(rel_idx) = rest[cursor..].find(',') else {
                current.push_str(&rest[cursor..]);
                break;
            };
            let abs_idx = cursor + rel_idx;
            // `rest` never starts with ',' here, so abs_idx >= 1 on the first iteration;
            // after an escaped comma cursor points right after ',', so if the very next byte
            // is ',', bytes[abs_idx - 1] is b',' != b'\\'.
            if abs_idx > 0 && bytes[abs_idx - 1] == b'\\' {
                current.push_str(&rest[cursor..abs_idx - 1]);
                current.push(',');
                cursor = abs_idx + 1;
            } else {
                current.push_str(&rest[cursor..abs_idx]);
                split_at = Some(abs_idx + 1);
                break;
            }
        }

        tokens.push(current);
        match split_at {
            Some(next) => rest = &rest[next..],
            None => break,
        }
    }

    tokens.reverse();
    tokens
}

/// Reproduce upstream `bridge/util.go:combineTags`.
///
/// Each part is parsed with `parse_escaped_comma` (reversed internally) and appended
/// in argument order: `combine_tags(&["a,b", "c,d", "udp"])` -> `["b", "a", "d", "c", "udp"]`.
#[must_use]
pub fn combine_tags(parts: &[&str]) -> Vec<String> {
    let mut tags = Vec::new();
    for part in parts {
        tags.extend(parse_escaped_comma(part));
    }
    tags
}

/// Reproduce upstream `bridge/util.go:serviceMetaData` precedence and case rules.
///
/// - `config.env` entries are evaluated first in slice order.
/// - `config.labels` entries are evaluated second in deterministic sorted key order
///   (Go iterates maps in randomized order; labels always follow env and override env).
/// - Prefix check `SERVICE_` is case-sensitive; the remainder is ASCII/Unicode lowercased
///   matching Go's `strings.ToLower`.
/// - Port-specific keys `SERVICE_<int>_<attr>` (where `<int>` parses as signed `i64`,
///   matching Go `strconv.Atoi` on 64-bit platforms) apply only when `<int>` equals `port`
///   string-wise, overwrite any previous global `<attr>`, and set `from_port` so subsequent
///   global `SERVICE_<attr>` entries are ignored. A later `SERVICE_<port>_<attr>` (e.g., in
///   labels overriding env) **does** overwrite an earlier port-specific value.
#[must_use]
pub fn extract_service_metadata(config: &ContainerConfig, port: &str) -> ParsedMetadata {
    let mut out = ParsedMetadata::default();
    let mut processed = 0usize;

    let mut apply_kv = |raw_key: &str, raw_val: &str| {
        if processed >= MAX_METADATA_ENTRIES {
            return;
        }
        processed += 1;

        let Some(stripped) = raw_key.strip_prefix("SERVICE_") else {
            return;
        };
        if raw_key.len() > MAX_METADATA_VALUE_BYTES || raw_val.len() > MAX_METADATA_VALUE_BYTES {
            return;
        }
        let key = stripped.to_lowercase();
        if out.from_port.contains(&key) {
            return;
        }
        if let Some((prefix, rest)) = key.split_once('_')
            && is_go_atoi(prefix)
        {
            if prefix != port {
                return;
            }
            out.values.insert(rest.to_owned(), raw_val.to_owned());
            out.from_port.insert(rest.to_owned());
            return;
        }
        out.values.insert(key, raw_val.to_owned());
    };

    for entry in &config.env {
        if let Some((k, v)) = entry.split_once('=') {
            apply_kv(k, v);
        }
    }
    for (k, v) in &config.labels {
        apply_kv(k, v);
    }

    out
}

/// Match Go `strconv.Atoi` on 64-bit systems (optional leading `+`/`-` + ASCII decimal digits fitting in `i64`).
fn is_go_atoi(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let digits = s
        .strip_prefix('-')
        .or_else(|| s.strip_prefix('+'))
        .unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && s.parse::<i64>().is_ok()
}

/// Match upstream `bridge/util.go:mapDefault` (missing OR empty string returns `default`).
#[must_use]
pub fn map_default<'a>(map: &'a BTreeMap<String, String>, key: &str, default: &'a str) -> &'a str {
    match map.get(key) {
        Some(v) if !v.is_empty() => v.as_str(),
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_comma_matches_upstream_exact_order() {
        assert_eq!(parse_escaped_comma(""), Vec::<String>::new());
        assert_eq!(parse_escaped_comma("foobar"), vec!["foobar"]);
        assert_eq!(parse_escaped_comma("foo,bar"), vec!["bar", "foo"]);
        assert_eq!(parse_escaped_comma("a,b,c"), vec!["c", "b", "a"]);
        assert_eq!(parse_escaped_comma(r"foo\,bar"), vec!["foo,bar"]);
        assert_eq!(parse_escaped_comma(r"foo,bar\,baz"), vec!["bar,baz", "foo"]);
        assert_eq!(parse_escaped_comma(r"\,foobar\,"), vec![",foobar,"]);
        assert_eq!(parse_escaped_comma(",,,,foo,,,bar,,,"), vec!["bar", "foo"]);
        assert_eq!(parse_escaped_comma(",,,,"), Vec::<String>::new());
        assert_eq!(parse_escaped_comma(r",,\,,"), vec![","]);
        // Double backslash before comma: Go strips the single byte immediately preceding ','.
        assert_eq!(parse_escaped_comma(r"\\,bar"), vec![r"\,bar"]);
        // Combine preserves part order while each part is reversed.
        assert_eq!(
            combine_tags(&["a,b", "c,d", "udp"]),
            vec!["b", "a", "d", "c", "udp"]
        );
    }

    #[test]
    fn escaped_comma_handles_deep_input_without_stack_overflow() {
        let deep = "a,".repeat(50_000);
        let parsed = parse_escaped_comma(&deep);
        assert_eq!(parsed.len(), 50_000);
    }

    #[test]
    fn metadata_precedence_and_case() {
        let mut cfg = ContainerConfig {
            env: vec![
                "SERVICE_NAME=env-global".to_owned(),
                "SERVICE_80_NAME=env-port80".to_owned(),
                "SERVICE_90_NAME=env-port90".to_owned(),
                "SERVICE_REGION=us-east".to_owned(),
                "service_ignored=lowercase-prefix".to_owned(),
                "SERVICE_NOEQUALS".to_owned(),
                "SERVICE_080_NAME=leading-zero".to_owned(),
                "SERVICE_80=bare-port-key".to_owned(),
            ],
            ..Default::default()
        };
        cfg.labels
            .insert("SERVICE_NAME".to_owned(), "label-global".to_owned());
        cfg.labels
            .insert("SERVICE_REGION".to_owned(), "eu-west".to_owned());

        let m80 = extract_service_metadata(&cfg, "80");
        // Port-specific env beats subsequent global label!
        assert_eq!(
            m80.values.get("name").map(String::as_str),
            Some("env-port80")
        );
        assert!(m80.from_port.contains("name"));
        assert_eq!(
            m80.values.get("region").map(String::as_str),
            Some("eu-west")
        );
        assert_eq!(
            m80.values.get("80").map(String::as_str),
            Some("bare-port-key")
        );
        assert!(!m80.values.contains_key("ignored"));

        // Port-specific label beats port-specific env!
        cfg.labels
            .insert("SERVICE_80_NAME".to_owned(), "label-port80".to_owned());
        let m80_override = extract_service_metadata(&cfg, "80");
        assert_eq!(
            m80_override.values.get("name").map(String::as_str),
            Some("label-port80")
        );
    }
}
