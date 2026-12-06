#![no_main]

use libfuzzer_sys::fuzz_target;
use registrator_rust::discovery::metadata::{extract_service_metadata, parse_escaped_comma};
use registrator_rust::model::ContainerConfig;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = parse_escaped_comma(text);
        let mut cfg = ContainerConfig::default();
        for line in text.lines() {
            cfg.env.push(line.to_owned());
            if let Some((k, v)) = line.split_once('=') {
                cfg.labels.insert(k.to_owned(), v.to_owned());
            }
        }
        let _ = extract_service_metadata(&cfg, "80");
    }
});
