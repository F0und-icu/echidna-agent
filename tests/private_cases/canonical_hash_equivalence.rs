use std::collections::BTreeSet;

use crate::domain::canonical_json::{
    canonical_array_prefix_hashes, canonical_blake3_hash, canonical_json,
};
use serde_json::{Value, json};

fn original_hash(value: &impl serde::Serialize) -> String {
    let value = serde_json::to_value(value).unwrap();
    blake3::hash(&serde_json::to_vec(&canonical_json(&value)).unwrap())
        .to_hex()
        .to_string()
}

#[test]
fn canonical_hashes_preserve_recursive_original_encoding_at_every_prefix() {
    let cases: Vec<Value> = vec![
        serde_json::from_str(
            r#"{"z":1,"a":{"z":[{"z":"中\n\\\"","a":null},true,false],"a":-0.0},"b":1.25e+40}"#,
        )
        .unwrap(),
        json!({"empty":{},"array":[[],{},null,0,-42,1.5],"long":"字\\\"\n".repeat(4000)}),
        serde_json::from_str(
            r#"[{"c":3,"b":2,"a":1},{"nested":{"y":{"k":-9007199254740991,"a":1e-25},"x":[]}}]"#,
        )
        .unwrap(),
    ];
    for case in &cases {
        assert_eq!(canonical_blake3_hash(case).unwrap(), original_hash(case));
    }
    let lengths = (0..=cases.len()).collect::<BTreeSet<_>>();
    let hashes = canonical_array_prefix_hashes(&cases, &lengths).unwrap();
    for len in lengths {
        assert_eq!(hashes[&len], original_hash(&&cases[..len]));
    }
}
