//! The shared cases (spec/conformance/vectors.json), for the tests.

use serde_json::Value;
use std::sync::OnceLock;

pub fn vectors() -> &'static Value {
    static VECTORS: OnceLock<Value> = OnceLock::new();
    VECTORS.get_or_init(|| {
        serde_json::from_str(include_str!("../spec/conformance/vectors.json"))
            .expect("vectors.json")
    })
}
