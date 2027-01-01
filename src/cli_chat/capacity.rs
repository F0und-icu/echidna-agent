//! Per-session, numerical feedback. No durable state or model inputs.

use crate::app::agent_loop::ContextReading;
use crate::chat_display::{Event, JsonLines};

pub(super) fn emit(
    session_id: &str,
    phase: &'static str,
    report: Option<&ContextReading>,
) -> std::io::Result<()> {
    if let Some(display) = JsonLines::current() {
        display.send(Event::ContextCapacity {
            session_id,
            phase,
            report,
        })?;
    }
    Ok(())
}

pub(super) fn show_stopped(report: ContextReading) {
    let limit = report.budget.input_token_limit();
    console_println!(
        "[original stopped candidate] stage={} estimate={}/{} input tokens; over by {} tokens; planner demand={}; delivery={}. Local estimates overlap; do not add them. Image token cost is unknown.",
        report.stage,
        report.needed,
        limit,
        report.needed.saturating_sub(u64::from(limit)),
        report.components.demand(),
        report
            .delivery
            .map_or_else(|| "unavailable".to_owned(), |n| n.to_string())
    );
    show_components("original stopped candidate", report.components);
}

pub(super) fn show_components(
    label: &str,
    detail: crate::domain::context::ContextCapacityBreakdown,
) {
    let available = detail.fragment_budget.map_or_else(
        || "unavailable: tool schema exceeds B".to_owned(),
        |value| value.to_string(),
    );
    console_println!(
        "[{label} components] tool schema={} tokens; fragment budget after tools={available}; instructions={}, Memory={}, Summary={}, current/protected input={}, History/results={}, Turn updates/results={}, Research/project facts={}; required fragments={}; image items={}, opaque references={}. Component values are local fragment estimates, not Provider token counts; History and updates may contain mixed item kinds.",
        detail.tool_schema_tokens,
        detail.instructions,
        detail.memory,
        detail.summary,
        detail.input,
        detail.history,
        detail.turn_updates,
        detail.project_facts,
        detail.required_fragments,
        detail.images,
        detail.opaque_items
    );
}
