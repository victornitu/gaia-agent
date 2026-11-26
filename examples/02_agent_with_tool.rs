//! Chapters 2-4: a Rig agent with one typed tool, driven by a scripted model.
//!
//!     cargo run --example 02_agent_with_tool
//!
//! The script plays the model: first it calls `add`, then it answers. Rig
//! decodes the call, deserializes the arguments into `AddArgs`, runs the
//! tool and sends the result back as the next request's history.

use rig::AgentBuilder;
use rig::test_utils::{MockCompletionModel, MockTurn};
use rig::tool::{Tool, ToolContext};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct AddArgs {
    /// First addend.
    a: i64,
    /// Second addend.
    b: i64,
}

#[derive(Debug, thiserror::Error)]
#[error("overflow")]
struct Overflow;

struct Add;

impl Tool for Add {
    const NAME: &'static str = "add";
    type Args = AddArgs;
    type Output = i64;
    type Error = Overflow;

    fn description(&self) -> String {
        "Add two integers exactly.".to_owned()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(AddArgs)).unwrap_or_default()
    }

    async fn call(&self, _: &mut ToolContext, args: AddArgs) -> Result<i64, Overflow> {
        args.a.checked_add(args.b).ok_or(Overflow)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = MockCompletionModel::from_turns([
        MockTurn::tool_call("call-1", "add", serde_json::json!({"a": 40, "b": 2})),
        MockTurn::text("The sum is 42.\nFINAL ANSWER: 42"),
    ]);
    let agent = AgentBuilder::new(model.clone())
        .preamble("Use tools for arithmetic.")
        .tool(Add)
        .build();
    let response = agent.prompt("What is 40 + 2?").max_turns(4).await?;
    println!("answer: {}", response.output());
    println!("model requests: {}", model.request_count());
    for (index, request) in model.requests().iter().enumerate() {
        println!(
            "request {index}: {} messages, {} tools offered",
            request.chat_history.len(),
            request.tools.len()
        );
    }
    Ok(())
}
