//! Complete serialized ToolSpecs; the pre-refactor catalog remains historical.
//! The two additions since the frozen baseline are context_read and list_ptys.

use crate::adapters::tools::ToolRegistry;
use crate::domain::agent_definition::AgentId;
use crate::domain::context::ContextWindowPolicy;
use crate::domain::events::StreamId;
use crate::domain::memory::MemoryScope;
use crate::domain::tools::{ExecutionId, ToolCall, ToolCallId};
use crate::ports::tool::{ToolExecutor, ToolExecutorError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[test]
fn complete_catalogs_preserve_tool_membership_and_current_policy_contracts() {
    let mut cases = Vec::new();
    for window in [32768, 272000, 1048576] {
        for (verified, automatic) in [(false, false), (true, false), (true, true)] {
            cases.push((
                format!("project-window-{window}-verified-{verified}-automatic-{automatic}"),
                ToolRegistry::for_project("/fixture/catalog")
                    .with_window_policy(ContextWindowPolicy::for_window(window))
                    .with_input_verification(verified)
                    .with_automatic_verification(automatic),
            ));
        }
    }
    for research in [false, true] {
        for memory in [false, true] {
            let scope = memory.then(|| MemoryScope::Agent {
                agent_id: AgentId::new("catalog-fixture").unwrap(),
            });
            cases.push((
                format!("agent-research-{research}-memory-{memory}"),
                ToolRegistry::for_agent(
                    "/fixture/catalog",
                    StreamId::new("catalog-session"),
                    scope,
                    research,
                ),
            ));
        }
    }
    let historical: BTreeMap<String, Value> =
        serde_json::from_str(include_str!("../fixtures/tools/catalog-baseline.json")).unwrap();
    let prior: BTreeMap<String, Value> =
        serde_json::from_str(include_str!("../fixtures/tools/catalog-pty-input.json")).unwrap();
    let expected: BTreeMap<String, Value> =
        serde_json::from_str(include_str!("../fixtures/tools/catalog-result-pages.json")).unwrap();
    let actual: BTreeMap<String, Value> = cases
        .into_iter()
        .map(|(label, registry)| {
            let catalog = registry.catalog();
            // Only the paged reply schemas and readback guidance may differ.
            let mut old = catalog.clone();
            for spec in &mut old {
                match spec.name.as_str() {
                    "read_file" | "read_files" | "list_files" | "search_files" => {
                        spec.output_schema = spec.output_schema["oneOf"][0].take();
                    }
                    "read_output" => {
                        spec.description = spec.description
                            .replace("paging process captures or ordered JSON result_blobs", "reading a retained process-output Blob beyond its preview")
                            .replace("the Blob ID and next_offset. Read result_blobs in order. Never rerun commands for truncated output.", "the exact output_captures Blob ID and byte offset; do not rerun a completed command for truncated output.");
                    }
                    _ => {}
                }
            }
            assert_eq!(format!("{:x}", Sha256::digest(serde_json::to_vec(&old).unwrap())), prior[&label]["sha256"], "historical contract for {label}");
            let bytes = serde_json::to_vec(&catalog).unwrap();
            (
                label,
                json!({"sha256": format!("{:x}", Sha256::digest(&bytes)), "count": catalog.len()}),
            )
        })
        .collect();
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        historical.keys().collect::<Vec<_>>()
    );
    for (name, entry) in &actual {
        assert_eq!(
            entry["count"],
            json!(historical[name]["count"].as_u64().unwrap() + 2),
            "tool membership {name}"
        );
    }
    assert_eq!(
        actual,
        expected,
        "CURRENT_CATALOG_JSON={}",
        serde_json::to_string(&actual).unwrap()
    );
}

#[test]
fn deferred_result_readback_needs_direct_search_in_the_resolved_plan() {
    use crate::domain::tools::{ToolExposure, ToolExposurePlan, ToolName};
    let registry = ToolRegistry::for_project("/fixture/catalog");
    let plan = registry
        .resolve_tool_plan(
            &ToolExposurePlan::new([
                (ToolName::new("read_output"), ToolExposure::Deferred),
                (ToolName::new("tool_search"), ToolExposure::Hidden),
            ]),
            &Default::default(),
        )
        .unwrap();
    assert!(!plan.can_read_output());
}

#[test]
fn every_catalog_entry_resolves_its_own_argument_contract() {
    let registry = ToolRegistry::for_project("/fixture/catalog");
    let catalog = registry.catalog();
    assert!(catalog.windows(2).all(|pair| pair[0].name < pair[1].name));
    for spec in catalog {
        let call = ToolCall::new(
            ToolCallId::new("catalog-invalid-input"),
            spec.name.clone(),
            Value::Null,
        );
        let error = registry
            .plan(ExecutionId::new("catalog-plan"), call)
            .unwrap_err();
        assert!(
            matches!(error, ToolExecutorError::InvalidArguments { tool_name, .. } if tool_name == spec.name.as_str()),
            "{} must dispatch to its own argument normalizer",
            spec.name
        );
    }
}
