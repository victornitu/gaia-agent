# 11 — Testing

No test needs credentials, network access to paid services, or the real scoring API. Model behaviour is scripted with Rig's `MockCompletionModel`, and HTTP services are faked with `wiremock`.

## Inventory (84 tests)

| Target | Count | Covers |
| --- | --- | --- |
| Unit, `src/**` | 55 | config parsing and validation, secret redaction in `Debug`, local-dev refusal; SSRF IP classification (v4, v6, mapped, 6to4, NAT64, Teredo) and URL validation; the resolver refusing localhost; scoring-API types and task-id safety; file detection, DOCX extraction, zip listing, zip-bomb refusal, safe file names, corrupt PDFs; tool paging and search; calculator and dates; chess mate-in-1 and 2 and invalid FEN; YouTube URL canonicalisation; HTML-to-text; answer extraction and normalisation; duplicate-call keys; run-id validation and store recovery; submission validation; admin checks and constant-time comparison; redaction; **sandbox (5)** |
| `tests/agent.rs` | 14 | Successful tool use; invalid tool arguments; identical-call skipping; tool budget; token budget → forced answer; turn limit → forced answer; format retry; never-answers → NoAnswer; provider error → Failed; SSRF from model-chosen URLs; injected instructions vs the tool set; untrusted page content arrives only as a tool result; task timeout; attachment reading |
| `tests/evaluation.rs` | 9 | Full run persisted with a summary; resume re-runs only missing and failed tasks; attachment download failure; cancellation; cost budget (with real catalog prices); payload contains only answered tasks and refuses foreign ids; successful submission recorded and not repeated (exactly one POST); timeout → Uncertain and blocks retries; 422 → Failed and may retry |
| `tests/web.rs` | 6 | Public pages escape untrusted HTML; CSP and security headers; every run and action route returns 401 anonymously; forged identity headers and cookies are ignored in HF mode; CSRF required even for the local admin; invalid run ids → 404 |

## Quality gates (2026-11-26, macOS arm64, Rust 1.100.0)

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | exit 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test -- --skip sandbox` | exit 0; **79 passed**, 0 failed, 5 filtered out |
| `cargo test sandbox` | **not run**: the development session's permission policy blocked executing the downloaded WASI interpreter on the host |
| `cargo build --release --locked` | exit 0 |
| `cargo audit` | exit 0, with 1 justified ignore (RUSTSEC-2023-0071) and 8 unmaintained warnings; see [10-security](10-security-and-threat-model.md) |
| `cargo build --examples` + `cargo run --example 0{1,2,3}_*` | exit 0; outputs as in [14-learning-guide](14-learning-guide.md) |
| `docker build` | exit 0, linux/arm64 image (~246 MB) |
| Container smoke test | `/healthz` 200, `/` 200, `/questions` 200 (live API), `/runs` 401; runs as uid 1000; `doctor` inside the container shows the sandbox loaded (checksum OK) and the live scoring API reachable |

`cargo deny` is installed but not configured; adding a `deny.toml` licence policy is on the roadmap.

## Running the sandbox tests yourself

```bash
scripts/fetch-python-wasm.sh     # verifies the SHA-256
cargo test sandbox -- --nocapture
```

These tests run Python inside wasmtime. They check that opening a socket and reading `/etc/passwd` fail, that the environment holds no keys, that `while True: pass` is stopped, that a 200 MB allocation fails under a 64 MB cap, and that `/data` is readable but not writable.

## What is not covered

- Live provider behaviour, which needs credentials. Record-and-replay with `rig-cassette` is the next step.
- The live OIDC flow against huggingface.co.
- `wikipedia`, `web_search` and `youtube_video` against their real APIs. Their parsing is simple JSON, but untested.
- Load and concurrency beyond `EVAL_CONCURRENCY=1` in the tests.
