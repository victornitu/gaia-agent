# ADR-0007 — Code execution policy

- **Status:** Accepted; isolation tests **executed** on macOS arm64 and Linux arm64 (2026-11-26)
- **Context:** One question attaches Python code, and data processing is easier in Python. Running untrusted code on the host is unacceptable. Docker-in-Docker and gVisor aren't available on Spaces.
- **Decision:** Expose `run_python` only when the CPython 3.12 WASI build (VMware Labs, SHA-256 pinned) is present. It is executed by wasmtime with:
  - no network (WASI preview 1 has no sockets);
  - read-only `/data` holding copies of the task attachment only;
  - an empty environment;
  - a fuel limit (CPU), a memory limit, a capped output pipe and a wall-clock deadline.
  - **Amended 2026-11-26** (review P1-03). The original design incremented the *shared* engine epoch at each run's deadline, which interrupted every concurrent run (reproduced).
    - Now one ticker thread advances the epoch every 50 ms, and each store's own `epoch_deadline_callback` traps only that store when *its* deadline passes or its future is dropped (cancellation).
    - A semaphore bounds concurrent interpreters, its permit held by the blocking thread itself.
    - `run_python` passes the task deadline.
- **Alternatives:** No code execution (the model reasons about code: workable but error-prone); a subprocess with rlimits (shares the host filesystem and network); a remote sandbox service (cost, keys, data sharing).
- **Consequences:** Standard library only. A 25 MB download at build time. Isolation is verified by 12 tests (network, files, traversal, environment, read-only data, memory, CPU, output, concurrent deadlines, cancellation, recovery, missing or altered interpreter). `REQUIRE_PYTHON_SANDBOX=1` makes their absence a failure.
