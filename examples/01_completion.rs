//! Chapter 1: one completion request, no agent loop.
//!
//! Runs offline with Rig's scripted mock model:
//!     cargo run --example 01_completion
//! With a real model (costs a fraction of a cent):
//!     ANTHROPIC_API_KEY=... cargo run --example 01_completion -- anthropic/claude-haiku-5-5

use rig::DynModel;
use rig::catalog::Catalog;
use rig::completion::CompletionRequest;
use rig::operation::Completion;
use rig::test_utils::MockCompletionModel;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model: DynModel<Completion> = match std::env::args().nth(1) {
        // `Catalog::connect` picks the provider wire from the vendor prefix
        // and reads the vendor's key (ANTHROPIC_API_KEY, OPENAI_API_KEY, ...).
        Some(reference) => Catalog::builtin().connect(reference.as_str())?,
        None => MockCompletionModel::text("Ferris is the Rust mascot, a crab.").into(),
    };
    let request = CompletionRequest::new("In one sentence: who is Ferris?").max_tokens(100);
    let response = model.call(request).await?;
    println!("text:  {}", response.text());
    println!("usage: {:?}", response.usage);
    Ok(())
}
