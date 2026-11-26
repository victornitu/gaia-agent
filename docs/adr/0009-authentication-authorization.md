# ADR-0009 — Authentication and authorization

- **Status:** Accepted; live sign-in untested
- **Decision:**
  - Sign-in uses Hugging Face OIDC via the `openidconnect` crate: discovery, authorization code with PKCE S256, state, nonce and ID-token verification, wired to our reqwest client with redirects disabled.
  - The client secret is used if present (HF marks it deprecated).
  - Sessions live server-side in memory (`tower-sessions`), with an `HttpOnly; Secure; SameSite=None` cookie for the Space iframe; the session id is rotated at sign-in.
  - Authorization means the username is in `ADMIN_USERS`, which defaults to `SPACE_AUTHOR_NAME`.
  - Every POST carries a per-session CSRF token.
  - `AUTH_MODE=local-dev` is refused on Spaces and off loopback.
- **Alternatives:** Gradio-style login (not available in Rust); trusting headers (spoofable); public access (spends the owner's budget).
- **Consequences:** Restarts sign users out; a single replica only.
