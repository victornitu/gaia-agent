# ADR-0007 — Code execution policy

- **Status:** Accepted; isolation tests written but **not yet executed**
- **Context:** One question attaches Python code, and data processing is easier in Python. Running untrusted code on the host is unacceptable. Docker-in-Docker and gVisor aren't available on Spaces.
- **Decision:** Expose `run_python` only when the CPython 3.12 WASI build (VMware Labs, SHA-256 pinned) is present. It is executed by wasmtime with:
  - no network (WASI preview 1 has no sockets);
  - read-only `/data` holding copies of the task attachment only;
  - an empty environment;
  - a fuel limit (CPU), a memory limit, a capped output pipe and an epoch deadline (wall clock).
- **Alternatives:** No code execution (the model reasons about code: workable but error-prone); a subprocess with rlimits (shares the host filesystem and network); a remote sandbox service (cost, keys, data sharing).
- **Consequences:** Standard library only. A 25 MB download at build time. The isolation claims rest on WASI semantics until `cargo test sandbox` is run.
