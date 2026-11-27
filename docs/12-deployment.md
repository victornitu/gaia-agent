# 12 — Deployment

## Image

`Dockerfile` has three stages:

1. **builder.** `rust:1.100-slim-bookworm`, pinned by multi-architecture index digest. Dependencies are compiled in their own cached layer, then `cargo build --release --locked`. `build.rs` records a **digest of the build inputs** (`GAIA_SOURCE_SHA256`, computed from the copied sources, so it is available on Hugging Face too), the compiler version, and `GAIA_SOURCE_COMMIT` (a build argument; `unknown` when Hugging Face builds the image, since it passes no arguments) into every run's experiment identity and every attempt. `rust-toolchain.toml` is deliberately not copied, so rustup does not download components.
2. **python-wasm.** `ADD --checksum=sha256:e5dc…a763` fetches CPython 3.12 for WASI. BuildKit refuses the build if the checksum differs.
3. **runtime.** `debian:bookworm-slim` (digest-pinned) plus `ca-certificates` (not version-pinned: security updates are wanted), user `user` with UID 1000 (Hugging Face runs containers as UID 1000), the binary and the interpreter (mode 0444 in a 0755 directory), and `LICENSE` plus `THIRD-PARTY-NOTICES.txt` in `/usr/share/doc/gaia-agent/` (the notices cover every crate in the binary and the interpreter's components). It listens on `0.0.0.0:7860` and logs JSON. Operational logs carry no answers.

No secrets exist at build time. API keys reach the app only as runtime environment variables (Space secrets).

```bash
docker build --build-arg GAIA_SOURCE_COMMIT=$(git rev-parse HEAD) -t gaia-agent .
docker run --rm -p 7860:7860 --env-file .env -e AUTH_MODE=disabled gaia-agent   # read-only UI
docker run --rm --env-file .env gaia-agent gaia-agent doctor
```

`AUTH_MODE=local-dev` is refused in a container that binds `0.0.0.0`. To try admin features locally, run the binary on loopback instead: `AUTH_MODE=local-dev cargo run -- serve`.

## Space configuration

`README.md` front matter:

```yaml
sdk: docker
app_port: 7860
hf_oauth: true
hf_oauth_expiration_minutes: 480
```

On startup Hugging Face injects `SPACE_ID`, `SPACE_HOST`, `SPACE_AUTHOR_NAME`, `OAUTH_CLIENT_ID`, `OAUTH_CLIENT_SECRET` and `OPENID_PROVIDER_URL`. From these the app derives:

- the auth mode (Hugging Face);
- the admins (`SPACE_AUTHOR_NAME`);
- the submission username and `agent_code` URL (`https://huggingface.co/spaces/$SPACE_ID/tree/main`);
- the OAuth redirect URI (`https://$SPACE_HOST/oauth/callback`).

The only scopes used are `openid profile`.

## Constraints (verified 2026-11-26)

| Constraint | Consequence here |
| --- | --- |
| Outbound traffic only to ports 80, 443, 8080 | Matches the SSRF port allow-list; all APIs used are on 443 |
| Disk is ephemeral | Runs vanish on restart. **Export each run** (`/runs/<id>/export`, or `results --json`) or mount a Storage Bucket and set `DATA_DIR` to it |
| Sessions in memory | A restart signs you out; running tasks are lost but resumable (`Interrupted`) |
| Free CPU Basic: 2 vCPU, 16 GB | Plenty: the agent is I/O-bound; wasmtime compiles the interpreter at startup (a few seconds) |
| Free Spaces sleep when idle | A long evaluation keeps it awake through outbound activity; the UI may need a refresh after waking |
| Docker Spaces "require a paid plan to create" | Unverified whether changing `sdk:` on an existing Space is affected. **Check before pushing.** |
| Iframe cookies | Sign-in opens in a new tab; use the direct `*.hf.space` URL if cookies are blocked |

An alternative that keeps the Space free: run the evaluation and submission locally with the CLI. The Space only needs to exist and be public, because `agent_code` must link to the code.

## Verification

See also [11-testing](11-testing.md#second-review-baseline). Second-review pass (2026-11-27):

| Platform | Build | Checks |
| --- | --- | --- |
| linux/arm64 (native Docker) | exit 0; 251 MB (`docker image ls`) | `aarch64`, uid 1000; `LICENSE` and `THIRD-PARTY-NOTICES.txt` in `/usr/share/doc/gaia-agent/`; `doctor`: sources `8aaf1e3f…` (same digest as the local macOS build, without `.git`), sandbox loaded, live `GET /questions` → 20; `smoke` calculator, chess, document, python passed, completion `not_configured`; HTTP `/healthz`, `/`, `/questions` 200, `/runs` and `/runs/<id>/submit` 401, form `POST …/abort` 401; CSP header present |
| linux/amd64 (`docker buildx`, emulated) | exit 0; listed at 59.7 MB by `docker image ls` (buildx-loaded image; the figure is not comparable with the arm64 one) | `x86_64`, uid 1000; notices present; `doctor`: the **same** sources digest `8aaf1e3f…`, sandbox loaded, `GET /questions` → 20; offline `smoke` checks passed (Python executed through wasmtime's x86-64 code); HTTP 200 public, 401 `/runs` |
| Hugging Face Space | not done | not done |

Earlier pass (2026-11-26):

| Platform | Build | Smoke test |
| --- | --- | --- |
| linux/arm64 (local Docker) | exit 0, 247 MB | `doctor`: sandbox loaded, live `GET /questions` → 20; HTTP: 200 public, 401 protected, CSP present; uid 1000 |
| linux/amd64 (QEMU emulation on the arm64 host) | exit 0 (`docker buildx build --platform linux/amd64`), 229 MB | `uname -m` = x86_64; uid 1000; `doctor`: sandbox loaded (wasmtime compiled the interpreter to x86-64), live `GET /questions` → 20; HTTP `/healthz` 200, `/` 200, `/questions` 200, `/runs` 401. The sandbox **test suite** was not run on amd64 (an emulated Rust test build was not attempted); Python execution on amd64 is therefore untested |
| Hugging Face Space | not done | not done |

## Owner checklist

This is **not done**; every step needs you.

1. Review the branch: `git log --oneline main..rust-rig-agent`, then `scripts/fetch-python-wasm.sh && scripts/check.sh`.
2. Create keys: Anthropic (required), Tavily or Brave (strongly recommended), OpenAI or Groq (audio), Gemini (video).
3. Run locally first (see [13-benchmark-results](13-benchmark-results.md) for the staged protocol):
   ```bash
   cp .env.example .env   # fill in the keys and the per-call cost estimates
   cargo run -- doctor
   cargo run -- smoke --capability all --max-cost-usd 0.25    # stages B-E, synthetic inputs
   cargo run -- evaluate --task-id <A> --task-id <B> --task-id <C> --label smoke-3
   cargo run -- results --run-id <RUN_ID>
   cargo run -- evaluate --all --label full
   cargo run -- submit --run-id <RUN_ID>                    # dry run: prints the candidate digest
   ```
4. Space settings → **Secrets**: `ANTHROPIC_API_KEY`, `TAVILY_API_KEY`, and optionally `OPENAI_API_KEY`/`GROQ_API_KEY` and `GEMINI_API_KEY`. **Variables**: `SEARCH_COST_USD_PER_CALL` (and the other per-call estimates for enabled services; without them the default `refuse` policy blocks runs), optionally `AGENT_MODEL`, `MAX_COST_USD_PER_RUN`, `MAX_COST_USD_PER_TASK`.
5. Deploy (pushing to the Space rebuilds it):
   ```bash
   git checkout main && git merge --ff-only rust-rig-agent
   git push origin main
   ```
6. Open `https://victornitu-final-assignment-template.hf.space`, sign in, and check that the dashboard shows all ✓.
7. Set `AGENT_CODE_URL=https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/<commit>` to the commit that produced the run (the dry run prints it and warns otherwise), so the link shows exactly the evaluated code. Then submit one reviewed run: from the web Submission page (it shows the candidate digest your approval binds to), or `cargo run -- submit --run-id <RUN_ID> --confirm --candidate <DIGEST>` with the digest printed by the dry run. Record the server's response verbatim in [13-benchmark-results](13-benchmark-results.md).
8. Keep the Space public, as the course requires.

## Inference gateways and containers

A custom inference endpoint (`AGENT_PROTOCOL`, `AGENT_BASE_URL`, ...) is configured like any other variable, and `AGENT_API_KEY` as a secret. Networking constraints:

- Inside a container, `127.0.0.1` is the container itself. On macOS Docker Desktop use `http://host.docker.internal:4000` (non-loopback, so HTTPS or `AGENT_ALLOW_PLAINTEXT_HTTP=true` on a trusted machine). On Linux use `--network host`, or `--add-host=host.docker.internal:host-gateway`.
- A hosted Hugging Face Space cannot reach a developer machine's loopback or private network. Do not expose a private gateway publicly to make that work. Run gateway experiments locally; the Space uses a direct provider or an organisation's properly authenticated public gateway.

```bash
docker run --rm --network host --env-file .env -e AGENT_API_KEY gaia-agent:check gaia-agent doctor   # Linux
```

Details: [20 §F](20-inference-gateways-and-api-protocols.md#f-troubleshooting).
