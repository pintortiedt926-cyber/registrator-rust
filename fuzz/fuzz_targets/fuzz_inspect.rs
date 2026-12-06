#![no_main]

use libfuzzer_sys::fuzz_target;
use registrator_rust::model::{ContainerEvent, ContainerSnapshot};

fuzz_target!(|data: &[u8]| {
    let _ = ContainerSnapshot::from_inspect_json(data);
    let _ = serde_json::from_slice::<ContainerEvent>(data);
});
