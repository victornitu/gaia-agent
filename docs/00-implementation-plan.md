# 00 — Implementation plan and status

A working document, updated as the project progresses. Last update: 2026-11-26.

## Starting point

The repository was a clone of the course Space `victornitu/Final_Assignment_Template`, a Python/Gradio template:

| Template piece | What it did | Replaced by |
| --- | --- | --- |
| `app.py` `BasicAgent` | Returned `"This is a default answer."` | `src/agent/` — one Rig agent per task with eight typed tools |
| `run_and_submit_all` | Fetched questions, ran the agent and submitted in a single button click | Separate steps: `evaluate` (persisted, resumable) → review → explicit `submit` (`src/eval/`) |
| `gr.LoginButton` / `gr.OAuthProfile` | Gradio-managed Hugging Face OAuth | `src/web/auth.rs` — OpenID Connect with PKCE, state and nonce; admin allow-list |
| `requests` calls | Untyped HTTP, timeouts of 15 s and 60 s | `src/gaia.rs` — typed client for the verified OpenAPI schema |
| `gr.DataFrame` results | Shown once, never stored | `data/runs/<id>/` JSON records; web inspector |
| `sdk: gradio` | Gradio Space | `sdk: docker`, Rust binary in a multi-stage image |

The original history (21 commits) is preserved; work happens on the branch `rust-rig-agent`.

## Phases

| Phase | Content | Status |
| --- | --- | --- |
| 1 Discovery | Repository, toolchain, Rig 0.47.1 source, scoring API, Hugging Face docs | ✅ done |
| 2 Architecture | Plan, architecture and ADRs | ✅ done |
| 3 Minimal end-to-end | Cargo project, Rig provider, agent, GAIA client, tools, single-question CLI | ✅ done; a live run is blocked on credentials |
| 4 Capabilities | Search, fetch, Wikipedia revisions, calculator, attachments, Python sandbox, video, chess, governor | ✅ done |
| 5 Evaluation | Runner, persistence, resume, cost budget, summary, submission state machine | ✅ done |
| 6 Web app | Dashboard, questions, runs, inspector, submission review | ✅ done |
| 7 Deployment | Dockerfile, Space metadata, OAuth, container smoke test | ✅ built and smoke-tested locally; ⏳ push needs owner approval |
| 8 Hardening | Security tests, quality gates, `cargo audit` | ✅ done (see [11-testing](11-testing.md)) |
| 9 Benchmarking | Smoke run, full run, comparison experiments | ⛔ blocked: no model or search credentials in this environment |
| 10 Education | Docs, learning guide, journal, ADRs, examples | ✅ done |

## Blocked items and owner actions

1. **Credentials.** No `ANTHROPIC_API_KEY` (or other model key) and no search key were available to the development session. Every live step is therefore unexecuted: the smoke evaluation, the full benchmark, comparisons and the official score. Steps to unblock: [12-deployment § Owner checklist](12-deployment.md#owner-checklist).
2. **Python sandbox tests.** The development session's permission policy refused to execute the downloaded WebAssembly interpreter locally. The sandbox code compiles, and its tests are in `src/sandbox.rs`, but they have **not been run**. Run them yourself with `cargo test sandbox`.
3. **Deployment.** Pushing to the public Space and submitting to the leaderboard both need your explicit approval. Note that Hugging Face's docs say Docker Spaces "require a paid plan to create"; whether converting an existing Space counts as creating one is unverified (see [01-research](01-research.md#open-questions)).

## Next steps once unblocked

1. `cargo run -- doctor`: everything you need should show ✓.
2. `cargo run -- evaluate --limit 3 --label smoke` (about $0.30–$1 on Sonnet 5.5), then inspect the traces.
3. Fix general failure modes, never per-question ones (see [14-learning-guide ch. 14–15](14-learning-guide.md)).
4. `cargo run -- evaluate --all --label full`, then `submit --dry-run`, review, and `submit --confirm`.
5. Record the results in [13-benchmark-results](13-benchmark-results.md).
