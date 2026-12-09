//! Usage survives a real AgentLoop sample without entering conversation History.

use std::sync::Arc;

use crate::adapters::mock_model::{MockModelFixture, MockModelProvider};
use crate::adapters::project_event_store::Project;
use crate::adapters::project_snapshot::LocalProjectSnapshot;
use crate::adapters::tools::ToolRegistry;
use crate::app::agent_loop::{
    AgentLoop, AgentTurnOutcome, ChatDurabilityCheckpoint, CliRuntimeStages, CurrentContextState,
    ViewImageFollowUpFuture,
};
use crate::app::cancellation::AgentCancellation;
use crate::app::model_request_budget::ModelRequestBudget;
use crate::domain::events::StreamId;
use crate::domain::model::{
    CapabilityMappingVersion, ContentItem, ModelCapabilities, ModelEvent, ModelUsage,
};
use crate::domain::request_audit::{
    RequestAdapterVersion, RequestAuditBinding, RequestAuditRunContext,
};
use crate::domain::world_state::ProjectSnapshotContext;
use crate::ports::model::ModelResponseCompletion;
use crate::ports::tool::ToolExecutor;

#[tokio::test]
async fn model_sample_retains_final_usage_separately_from_history_and_assistant_text() {
    let usage = ModelUsage {
        input_tokens: 1_000,
        output_tokens: 200,
        cached_input_tokens: Some(750),
        reasoning_output_tokens: Some(150),
    };
    let mut first = usage;
    first.input_tokens = 2_000;
    for with_usage in [true, false] {
        let root = crate::support::TemporaryDirectory::new("model-sample-usage");
        let project = Project::initialize(root.path()).unwrap();
        let tools = ToolRegistry::for_project(root.path());
        let mut events = vec![ModelEvent::TextDelta {
            text: "Answer.".to_owned(),
        }];
        if with_usage {
            events.insert(0, ModelEvent::Usage { usage: first });
            events.push(ModelEvent::Usage { usage });
        }
        let provider = MockModelProvider::new(MockModelFixture {
            capabilities: ModelCapabilities {
                text_input: true,
                image_input: false,
                streaming: true,
                tool_call: true,
                structured_output: false,
                incremental_input: false,
                usage_reporting: true,
                max_output_tokens: None,
                reasoning_effort: None,
                context_window: 272000,
                capability_mapping_version: CapabilityMappingVersion::new(1),
            },
            events,
            completion: ModelResponseCompletion::without_response_id(),
        });
        let mut agent = AgentLoop::new(&provider, &tools);
        let audit_context = RequestAuditRunContext::new(
            RequestAuditBinding::new(project.project_id().clone(), StreamId::new("session:usage"))
                .unwrap(),
            RequestAdapterVersion::new("fixture").unwrap(),
        );
        let snapshot = LocalProjectSnapshot::new(&project)
            .inspect(&tools.specs(), &[], "fixture")
            .unwrap();
        let current = CurrentContextState::new(
            None,
            ProjectSnapshotContext::new(snapshot.snapshot).unwrap(),
            None,
        );
        let mut recorded_usage = None;
        let mut durability = |checkpoint: ChatDurabilityCheckpoint<'_>| {
            if let ChatDurabilityCheckpoint::Usage { usage, .. } = checkpoint {
                recorded_usage = Some(usage);
            }
            Ok(())
        };
        let mut follow_up =
            |_| -> ViewImageFollowUpFuture<'_> { Box::pin(async { unreachable!() }) };
        let mut text_delta = |_: &str| Ok(());
        let mut starts = 0;
        let mut tool_start = |_: &crate::domain::tools::ToolExecutionPlan| starts += 1;
        let mut refresh = || Ok(current.clone());
        let outcome = agent
            .run_turn_audited_with_context_refresh_and_vision_stages(
                "Question.",
                Vec::new(),
                AgentCancellation::new(),
                &audit_context,
                &mut |_| Ok(()),
                CliRuntimeStages::new(
                    &mut follow_up,
                    &mut text_delta,
                    &mut tool_start,
                    &mut durability,
                    &mut refresh,
                    Arc::new(ModelRequestBudget::new(2)),
                ),
                None,
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, AgentTurnOutcome::Completed { assistant_text, .. } if assistant_text == "Answer.")
        );
        assert_eq!(recorded_usage, with_usage.then_some(usage));
        assert_eq!(starts, 0);
        assert_eq!(
            agent.history().items(),
            &[
                ContentItem::user_text("Question."),
                ContentItem::assistant_text("Answer.")
            ]
        );
    }
}
