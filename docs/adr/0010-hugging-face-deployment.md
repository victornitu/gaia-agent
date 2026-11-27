# ADR-0010 — Hugging Face deployment

- **Status:** Accepted. Source published 2026-11-27 (`v0.1.0`); hosted runtime blocked by the Space's hardware, see below
- **Decision:**
  - The Space becomes a Docker Space (`sdk: docker`, `app_port: 7860`, `hf_oauth: true`).
  - The image is multi-stage: Rust builder, checksum-verified interpreter download, slim Debian runtime with UID 1000.
  - Secrets are supplied only at runtime.
  - Run data lives in `DATA_DIR`, which is ephemeral by default.
- **Alternatives:** Keep a Gradio front-end calling a Rust binary (two runtimes); host elsewhere (the course expects a Space link).
- **Consequences:**
  - HF documents Docker Spaces as needing a paid plan to *create*. Git accepted the push of `sdk: docker` to the existing free Space.
  - The Space kept the ZeroGPU hardware inherited from the template. ZeroGPU is Gradio-only, and changing the hardware needs a PRO subscription, which the owner declined.
  - Hugging Face reports `CONFIG_ERROR` ("ZeroGPU is only available on Gradio SDK").
  - The Space (renamed `victornitu/gaia-agent`) therefore serves only as the public code link, and evaluation runs locally with the CLI, as this ADR anticipated ([12 § Hosting status](../12-deployment.md#hosting-status)).
