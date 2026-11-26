//! Chapters 5 and 9: observing and bounding the loop with an `AgentHook`.
//!
//!     cargo run --example 03_observing_hooks
//!
//! The hook prints every model call and tool dispatch, and refuses a
//! second identical tool call: a deterministic limit the model cannot
//! talk its way around.

use std::collections::HashSet;
use std::sync::Mutex;

use rig::AgentBuilder;
use rig::agent::{
    AgentHook, DispatchAction, DispatchEvent, HookContext, OutcomeAction, OutcomeEvent,
};
use rig::effect::EffectKind;
use rig::test_utils::{MockCompletionModel, MockTurn};
use rig::tool::{Tool, ToolContext};

#[derive(Default)]
struct Observer {
    seen: Mutex<HashSet<String>>,
}

impl AgentHook for Observer {
    async fn on_dispatch(&self, _: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        let EffectKind::ToolCall { name, args } = event.kind else {
            return DispatchAction::proceed();
        };
        let first_time = self
            .seen
            .lock()
            .map(|mut seen| seen.insert(format!("{name}{args}")))
            .unwrap_or(true);
        println!(
            "turn {} → {name} {args}{}",
            event.turn,
            if first_time {
                ""
            } else {
                "  (duplicate: skipped)"
            }
        );
        if first_time {
            DispatchAction::proceed()
        } else {
            DispatchAction::skip("duplicate call; reuse the earlier result")
        }
    }

    async fn on_outcome(&self, _: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        if let Some(response) = event.completion() {
            println!(
                "turn {} ← model replied ({:?} output tokens)",
                event.turn, response.usage.output_tokens
            );
        } else if let Some(result) = event.tool_result() {
            println!(
                "turn {} ← tool {}: {}",
                event.turn,
                result.status_name(),
                result.output().render()
            );
        }
        OutcomeAction::proceed()
    }
}

struct Clock;

impl Tool for Clock {
    const NAME: &'static str = "clock";
    type Args = serde_json::Value;
    type Output = &'static str;
    type Error = std::convert::Infallible;
    fn description(&self) -> String {
        "Current time".to_owned()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn call(
        &self,
        _: &mut ToolContext,
        _: serde_json::Value,
    ) -> Result<&'static str, Self::Error> {
        Ok("12:00")
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = MockCompletionModel::from_turns([
        MockTurn::tool_call("c1", "clock", serde_json::json!({})),
        MockTurn::tool_call("c2", "clock", serde_json::json!({})),
        MockTurn::text("It is noon."),
    ]);
    let agent = AgentBuilder::new(model)
        .tool(Clock)
        .add_hook(Observer::default())
        .build();
    let response = agent.prompt("What time is it?").max_turns(5).await?;
    println!("final: {}", response.output());
    Ok(())
}
