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
| Docker Spaces "require a paid plan to create" | Git accepted the push of `sdk: docker` to the existing free Space (2026-11-27). The Space keeps the hardware it had: see [Hosting status](#hosting-status) |
| ZeroGPU is "exclusively compatible with the Gradio SDK" (spaces-zerogpu) | A Docker Space on ZeroGPU cannot run. Changing hardware to CPU Basic needed a PRO subscription for this Space |
| Iframe cookies | Sign-in opens in a new tab; use the direct `*.hf.space` URL if cookies are blocked |

An alternative that keeps the Space free: run the evaluation and submission locally with the CLI. The Space only needs to exist and be public, because `agent_code` must link to the code.

## Hosting status

**As of 2026-11-27, the Space is the public source repository, not a running application.**

| Fact | Status |
| --- | --- |
| Space | <https://huggingface.co/spaces/victornitu/gaia-agent>, public; renamed from `victornitu/Final_Assignment_Template`, whose web and API URLs answer 307 to the new name |
| Runtime | Paused by the owner before publication. Since `main` (with `sdk: docker`) was pushed, Hugging Face reports **`CONFIG_ERROR`: "ZeroGPU is only available on Gradio SDK"**. Nothing builds or runs |
| Hardware | ZeroGPU (`zero-a10g`), inherited from the course template. Hugging Face documents ZeroGPU as Gradio-only, so the Docker image cannot run on it |
| Hardware change | Refused by Hugging Face without a PRO subscription. The owner declined to subscribe for this project |
| Consequence | Hosted runtime verification (OAuth sign-in, the web UI on the Space) is **blocked by the platform's hardware and subscription rules, not by an application regression**. The same image builds and passes `doctor` and the offline smoke checks locally ([Verification](#verification)) |
| Operational environment | Local CLI on the owner's machine, with a private inference gateway the Space could not reach anyway (see [Inference gateways and containers](#inference-gateways-and-containers)) |

Do not restart the Space, change its hardware, or create another Space to work around this. The course needs a public code link, which the public Space repository provides whatever its runtime state; see [07](07-gaia-api.md) for what the course says about `agent_code`.

## Verification

See also [11-testing](11-testing.md#second-review-baseline). Second-review pass (2026-11-27):

| Platform | Build | Checks |
| --- | --- | --- |
| linux/arm64 (native Docker) | exit 0; 251 MB (`docker image ls`) | `aarch64`, uid 1000; `LICENSE` and `THIRD-PARTY-NOTICES.txt` in `/usr/share/doc/gaia-agent/`; `doctor`: sources `8aaf1e3f…` (same digest as the local macOS build, without `.git`), sandbox loaded, live `GET /questions` → 20; `smoke` calculator, chess, document, python passed, completion `not_configured`; HTTP `/healthz`, `/`, `/questions` 200, `/runs` and `/runs/<id>/submit` 401, form `POST …/abort` 401; CSP header present |
| linux/amd64 (`docker buildx`, emulated) | exit 0; listed at 59.7 MB by `docker image ls` (buildx-loaded image; the figure is not comparable with the arm64 one) | `x86_64`, uid 1000; notices present; `doctor`: the **same** sources digest `8aaf1e3f…`, sandbox loaded, `GET /questions` → 20; offline `smoke` checks passed (Python executed through wasmtime's x86-64 code); HTTP 200 public, 401 `/runs` |
| Hugging Face Space | not done | not done |

Release pass (2026-11-27, `v0.1.0` = `4b7651b`): `scripts/check.sh --docker` exit 0 on macOS arm64 (266 tests passed); arm64 image built with `GAIA_SOURCE_COMMIT`; container `doctor` reports sources `ffc10474…cfb4e`, commit `4b7651b`, sandbox loaded, `GET /questions` → 20, and ✗ only for credentials (none are in the image). Hugging Face Space: blocked, see [Hosting status](#hosting-status).

Earlier pass (2026-11-26):

| Platform | Build | Smoke test |
| --- | --- | --- |
| linux/arm64 (local Docker) | exit 0, 247 MB | `doctor`: sandbox loaded, live `GET /questions` → 20; HTTP: 200 public, 401 protected, CSP present; uid 1000 |
| linux/amd64 (QEMU emulation on the arm64 host) | exit 0 (`docker buildx build --platform linux/amd64`), 229 MB | `uname -m` = x86_64; uid 1000; `doctor`: sandbox loaded (wasmtime compiled the interpreter to x86-64), live `GET /questions` → 20; HTTP `/healthz` 200, `/` 200, `/questions` 200, `/runs` 401. The sandbox **test suite** was not run on amd64 (an emulated Rust test build was not attempted); Python execution on amd64 is therefore untested |
| Hugging Face Space | not done | not done |

## Owner checklist

Status at `v0.1.0` (2026-11-27): every step is done.

1. ✅ Review and verify: `scripts/check.sh --docker`, exit 0.
2. ✅ Credentials, locally only, in the git-ignored `.env`: a gateway credential (`AGENT_API_KEY`) and `TAVILY_API_KEY`. None are stored on the Space.
3. ✅ Live smoke checks and the baseline run ([13](13-benchmark-results.md)).
4. ✅ Integrate and publish: `main` fast-forwarded to the evaluated commit, tag `v0.1.0`, Space renamed to `gaia-agent`, pushed over SSH (`git@hf.co:spaces/victornitu/gaia-agent`).
5. ✅ Point `AGENT_CODE_URL` at the evaluated commit, in the local `.env`:
   ```dotenv
   AGENT_CODE_URL=https://huggingface.co/spaces/victornitu/gaia-agent/tree/4b7651b46e776668d3d53dbb76150e14edaf7b69
   ```
   Then run the dry run, which prints the candidate digest and the next attempt number:
   ```bash
   ./target/release/gaia-agent submit --run-id 20261127T162418Z-b606bf --dry-run
   ```
6. ✅ Submit exactly the reviewed candidate (you type your username to confirm). Done once, attempt 1: **75%** ([13](13-benchmark-results.md#official-result)):
   ```bash
   ./target/release/gaia-agent submit --run-id 20261127T162418Z-b606bf --confirm --candidate <DIGEST> --attempt <N>
   ```
   The server's response is recorded verbatim in [13-benchmark-results](13-benchmark-results.md#official-result).
7. ✅ Keep the Space public, as the course requires. Its runtime state (`CONFIG_ERROR`) does not affect the code link.
8. ✅ `rust-rig-agent` deleted, locally and on the Space, after the score was recorded. Its last commit is the evaluated commit, preserved by the tag `v0.1.0` and contained in `main`.

## Inference gateways and containers

A custom inference endpoint (`AGENT_PROTOCOL`, `AGENT_BASE_URL`, ...) is configured like any other variable, and `AGENT_API_KEY` as a secret. Networking constraints:

- Inside a container, `127.0.0.1` is the container itself. On macOS Docker Desktop use `http://host.docker.internal:4000` (non-loopback, so HTTPS or `AGENT_ALLOW_PLAINTEXT_HTTP=true` on a trusted machine). On Linux use `--network host`, or `--add-host=host.docker.internal:host-gateway`.
- A hosted Hugging Face Space cannot reach a developer machine's loopback or private network. Do not expose a private gateway publicly to make that work. Run gateway experiments locally; the Space uses a direct provider or an organisation's properly authenticated public gateway.

```bash
docker run --rm --network host --env-file .env -e AGENT_API_KEY gaia-agent:check gaia-agent doctor   # Linux
```

Details: [20 §F](20-inference-gateways-and-api-protocols.md#f-troubleshooting).
