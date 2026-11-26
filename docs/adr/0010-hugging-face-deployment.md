# ADR-0010 — Hugging Face deployment

- **Status:** Accepted; deployment awaits owner approval
- **Decision:**
  - The Space becomes a Docker Space (`sdk: docker`, `app_port: 7860`, `hf_oauth: true`).
  - The image is multi-stage: Rust builder, checksum-verified interpreter download, slim Debian runtime with UID 1000.
  - Secrets are supplied only at runtime.
  - Run data lives in `DATA_DIR`, which is ephemeral by default.
- **Alternatives:** Keep a Gradio front-end calling a Rust binary (two runtimes); host elsewhere (the course expects a Space link).
- **Consequences:** HF documents Docker Spaces as needing a paid plan to *create*; whether converting is affected is unverified. Evaluation can always run locally with the CLI, with the Space serving as the public code link.
