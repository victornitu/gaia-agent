# 00 — Implementation plan and status

A working document, updated as the project progresses. Last update: 2026-11-27.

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

The original history (21 commits) is preserved. Development happened on the branch `rust-rig-agent`. On 2026-11-27 the branch was fast-forwarded into `main` (no merge commit, nothing rewritten) and the Space was renamed to **`victornitu/gaia-agent`** (<https://huggingface.co/spaces/victornitu/gaia-agent>; the old name redirects). `rust-rig-agent` stays until the official submission is done.

## Phases

| Phase | Content | Status |
| --- | --- | --- |
| 1 Discovery | Repository, toolchain, Rig 0.47.1 source, scoring API, Hugging Face docs | ✅ done |
| 2 Architecture | Plan, architecture and ADRs | ✅ done |
| 3 Minimal end-to-end | Cargo project, Rig provider, agent, GAIA client, tools, single-question CLI | ✅ done; a live run is blocked on credentials |
| 4 Capabilities | Search, fetch, Wikipedia revisions, calculator, attachments, Python sandbox, video, chess, governor | ✅ done |
| 5 Evaluation | Runner, persistence, resume, cost budget, summary, submission state machine | ✅ done |
| 6 Web app | Dashboard, questions, runs, inspector, submission review | ✅ done |
| 7 Deployment | Dockerfile, Space metadata, OAuth, container smoke test | ✅ built and smoke-tested locally; source published to the Space. ⛔ Hosted runtime blocked: the Space is on ZeroGPU hardware, which is Gradio-only (state `CONFIG_ERROR`), and changing hardware needs a PRO subscription (see [12](12-deployment.md#hosting-status)) |
| 8 Hardening | Security tests, quality gates, `cargo audit` | ✅ done (see [11-testing](11-testing.md)) |
| 8b Independent review | Verify and remediate P1/P2 findings; regression tests; `cargo deny`; `scripts/check.sh` | ✅ done (see [17](17-independent-review-and-remediation.md)) |
| 8c Second independent review | Shared task ledger, durable attempt lifecycle, scheduler, authoritative history, fail-closed storage, build provenance, copyleft replacement, `smoke` command | ✅ done (see [19](19-second-independent-review.md)) |
| 9 Benchmarking | Smoke run, full run, comparison experiments | ✅ live smoke checks on three protocols, a full 20-question baseline, and the **official score: 75%** (15/20; 15/15 submitted answers correct), see [13](13-benchmark-results.md); comparisons not started |
| 11 Release | Tag `v0.1.0`, integrate into `main`, rename the Space, documentation, submission dry run | ✅ done 2026-11-27 |
| 10 Education | Docs, learning guide, journal, ADRs, examples | ✅ done |

## Status at v0.1.0 (2026-11-27)

- **Evaluated implementation:** tag `v0.1.0` → `4b7651b46e776668d3d53dbb76150e14edaf7b69`, publicly at <https://huggingface.co/spaces/victornitu/gaia-agent/tree/4b7651b46e776668d3d53dbb76150e14edaf7b69>.
- **Baseline and official result:** run `20261127T162418Z-b606bf`, submitted once (attempt 1, succeeded). **75% official score**: 15 of 20 correct, 15 of 15 submitted answers correct, including the one produced by the forced-answer reserve. The 5 unanswered questions were blocked by the official attachment endpoint (HTTP 404). Estimated spend $1.85.
- **Operations:** local execution with the CLI. The Space is the public source repository only. It does not run (`CONFIG_ERROR`: ZeroGPU is Gradio-only).

## Owner actions remaining

1. ✅ **Official submission** (2026-11-27, attempt 1): 75%. Response recorded verbatim in [13](13-benchmark-results.md#official-result).
2. ✅ **`rust-rig-agent`** deleted after the score was recorded: it was fully contained in `main`, and its last commit is preserved by the tag `v0.1.0`.
3. **Optional:** the follow-up experiments F1–F11 in [16](16-limitations-and-roadmap.md#follow-up-improvements-recorded-at-the-v010-release-not-started), each as a new run.

## Blocked items and owner actions (historical, before the live runs)

1. **Credentials.** No `ANTHROPIC_API_KEY` (or other model key) and no search key were available to any session so far. Every live step is therefore unexecuted: the smoke evaluation, the full benchmark, comparisons and the official score. Steps to unblock: [12-deployment § Owner checklist](12-deployment.md#owner-checklist).
2. **Python sandbox tests.** In the original session, the permission policy refused to execute the downloaded interpreter. In the remediation session (2026-11-26) all sandbox tests ran, 12 after the remediation, on macOS arm64 and in a Linux arm64 container. See [17](17-independent-review-and-remediation.md).
3. **Deployment.** Pushing to the public Space and submitting to the leaderboard both need your explicit approval. Note that Hugging Face's docs say Docker Spaces "require a paid plan to create"; whether converting an existing Space counts as creating one is unverified (see [01-research](01-research.md#open-questions)).

## Next steps once unblocked (historical; steps 1, 2, 4 up to the dry run, and 5 are done)

1. `cargo run -- doctor`: everything you need should show ✓.
2. The live smoke checks and the three-question controlled evaluation: stages B–F of [13](13-benchmark-results.md#staged-plan) (estimated well under $1 on Sonnet 5.5), then inspect the traces.
3. Fix general failure modes, never per-question ones (see [14-learning-guide ch. 14–15](14-learning-guide.md)). A fix changes the experiment identity, so evaluate in a new run.
4. `cargo run -- evaluate --all --label full`, then `submit` (dry run, prints the candidate digest), review, and `submit --confirm --candidate <DIGEST>`.
5. Record the results in [13-benchmark-results](13-benchmark-results.md).
