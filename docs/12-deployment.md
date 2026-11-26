# 12 — Deployment

## Image

`Dockerfile` has three stages:

1. **builder.** `rust:1.100-slim-bookworm`. Dependencies are compiled in their own cached layer, then `cargo build --release --locked`. `rust-toolchain.toml` is deliberately not copied, so rustup does not download components.
2. **python-wasm.** `ADD --checksum=sha256:e5dc…a763` fetches CPython 3.12 for WASI. BuildKit refuses the build if the checksum differs.
3. **runtime.** `debian:bookworm-slim` plus `ca-certificates`, user `user` with UID 1000 (Hugging Face runs containers as UID 1000), the binary and the interpreter (mode 0444 in a 0755 directory). It listens on `0.0.0.0:7860` and logs JSON.

No secrets exist at build time. API keys reach the app only as runtime environment variables (Space secrets).

```bash
docker build -t gaia-agent .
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

## Owner checklist

This is **not done**; every step needs you.

1. Review the branch: `git log --oneline main..rust-rig-agent`, `cargo test -- --skip sandbox`, `cargo test sandbox` (after `scripts/fetch-python-wasm.sh`).
2. Create keys: Anthropic (required), Tavily or Brave (strongly recommended), OpenAI or Groq (audio), Gemini (video).
3. Run locally first:
   ```bash
   cp .env.example .env   # fill in the keys
   cargo run -- doctor
   cargo run -- evaluate --limit 3 --label smoke            # expect < $1 on Sonnet 5.5
   cargo run -- results --run-id <RUN_ID>
   cargo run -- evaluate --all --label full                 # expect ≈ $3–7; capped by MAX_COST_USD_PER_RUN
   cargo run -- submit --run-id <RUN_ID> --dry-run
   ```
4. Space settings → **Secrets**: `ANTHROPIC_API_KEY`, `TAVILY_API_KEY`, and optionally `OPENAI_API_KEY`/`GROQ_API_KEY` and `GEMINI_API_KEY`. **Variables** (optional): `AGENT_MODEL`, `MAX_COST_USD_PER_RUN`.
5. Deploy (pushing to the Space rebuilds it):
   ```bash
   git checkout main && git merge --ff-only rust-rig-agent
   git push origin main
   ```
6. Open `https://victornitu-final-assignment-template.hf.space`, sign in, and check that the dashboard shows all ✓.
7. Submit one reviewed run, from the web Submission page or `cargo run -- submit --run-id <RUN_ID> --confirm`. Record the score in [13-benchmark-results](13-benchmark-results.md).
8. Keep the Space public, as the course requires.
