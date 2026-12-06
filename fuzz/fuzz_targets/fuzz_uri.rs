#![no_main]

use libfuzzer_sys::fuzz_target;
use registrator_rust::registry::{ParsedRegistryUri, encode_clean_prefix};

fuzz_target!(|data: &[u8]| {
    if let Ok(raw) = std::str::from_utf8(data) {
        let _ = ParsedRegistryUri::parse(raw);
        let _ = encode_clean_prefix(raw);
    }
});
