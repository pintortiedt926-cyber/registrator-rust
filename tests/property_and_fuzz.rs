#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::time::Duration;

use proptest::prelude::*;
use registrator_rust::config::parse_cli;
use registrator_rust::discovery::metadata::{extract_service_metadata, parse_escaped_comma};
use registrator_rust::discovery::template::{CompiledTemplate, DisabledHttpFetcher, Value};
use registrator_rust::model::{ContainerConfig, ContainerSnapshot};
use registrator_rust::registry::ParsedRegistryUri;

/// Direct translation of upstream Go `bridge/util.go:recParseEscapedComma`
/// (bounded length in proptest so recursion depth stays small).
fn go_reference_rec_parse_escaped_comma(input: &str) -> Vec<String> {
    if input.is_empty() {
        return Vec::new();
    }
    if let Some(rest) = input.strip_prefix(',') {
        return go_reference_rec_parse_escaped_comma(rest);
    }
    let mut s = input.to_owned();
    let mut offset = 0usize;
    while offset < s.len() {
        let Some(index) = s[offset..].find(',') else {
            break;
        };
        if s.as_bytes()[offset + index - 1] != b'\\' {
            let mut tail = go_reference_rec_parse_escaped_comma(&s[offset + index + 1..]);
            tail.push(s[..offset + index].to_owned());
            return tail;
        }
        s.remove(offset + index - 1);
        offset += index;
    }
    vec![s]
}

proptest! {
    #[test]
    fn prop_escaped_comma_matches_go_reference(s in "[a-z0-9,\\\\\\-_:/ ]{0,80}") {
        let iterative = parse_escaped_comma(&s);
        let reference = go_reference_rec_parse_escaped_comma(&s);
        prop_assert_eq!(iterative, reference);
    }

    #[test]
    fn prop_escaped_comma_unicode_never_panics(s in ".*") {
        let _ = parse_escaped_comma(&s);
    }

    #[test]
    fn prop_metadata_port_specific_always_wins_over_global(
        global_env in "[a-z0-9_-]{1,16}",
        global_lbl in "[a-z0-9_-]{1,16}",
        port_val in "[a-z0-9_-]{1,16}",
        port in 1u16..65535u16,
    ) {
        let p = port.to_string();
        let mut cfg = ContainerConfig {
            env: vec![
                format!("SERVICE_NAME={global_env}"),
                format!("SERVICE_{p}_NAME={port_val}"),
                format!("SERVICE_NAME={global_env}_after"),
            ],
            ..Default::default()
        };
        cfg.labels.insert("SERVICE_NAME".to_owned(), global_lbl);
        let parsed = extract_service_metadata(&cfg, &p);
        prop_assert_eq!(parsed.values.get("name").map(String::as_str), Some(port_val.as_str()));
        prop_assert!(parsed.from_port.contains("name"));
    }

    #[test]
    fn prop_uri_parser_never_panics_and_rejects_crlf(raw in ".*") {
        let res = ParsedRegistryUri::parse(&raw);
        if raw.contains('\r') || raw.contains('\n') || raw.contains('\0') {
            prop_assert!(res.is_err());
        }
    }

    #[test]
    fn prop_cli_parser_never_panics(args in prop::collection::vec(".*", 0..12)) {
        let env = BTreeMap::new();
        let _ = parse_cli(&args, &env);
    }

    #[test]
    fn prop_inspect_json_never_panics(raw in prop::collection::vec(any::<u8>(), 0..512)) {
        let _ = ContainerSnapshot::from_inspect_json(&raw);
    }

    #[test]
    fn prop_template_parser_never_panics(src in "[a-zA-Z0-9{}.$|()\"'`=,:\\-_/ \\t\\n]{0,120}") {
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
        if let Ok(tmpl) = CompiledTemplate::parse(&src) {
            let root = Value::Map(BTreeMap::new());
            let _ = rt.block_on(tmpl.execute_value(
                &root,
                &DisabledHttpFetcher,
                Duration::from_millis(50),
            ));
        }
    }
}
