#![no_main]

use std::collections::BTreeMap;
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use registrator_rust::discovery::template::{CompiledTemplate, DisabledHttpFetcher, Value};

fuzz_target!(|data: &[u8]| {
    if let Ok(src) = std::str::from_utf8(data)
        && let Ok(tmpl) = CompiledTemplate::parse(src)
        && let Ok(rt) = tokio::runtime::Builder::new_current_thread().build()
    {
        let root = Value::Map(BTreeMap::new());
        let _ = rt.block_on(tmpl.execute_value(
            &root,
            &DisabledHttpFetcher,
            Duration::from_millis(25),
        ));
    }
});
