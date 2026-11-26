//! A bounded Python interpreter: CPython 3.12 compiled to WebAssembly (WASI
//! preview 1) and executed by wasmtime.
//!
//! Isolation comes from the WebAssembly capability model rather than from
//! the operating system:
//!
//! * **No network.** WASI preview 1 has no socket API; the module cannot
//!   open connections.
//! * **No host files** except one directory, preopened read-only at `/data`,
//!   that holds copies of the current task's attachment. Credentials,
//!   source code and other tasks' files are not reachable.
//! * **No environment variables** from the host; only the ones set here.
//! * **CPU** is bounded by wasmtime fuel (deterministic instruction budget),
//!   **memory** by a `StoreLimits` cap on linear memory, **output** by a
//!   capped in-memory pipe, and **wall time** by epoch interruption.
//!
//! # Deadlines and cancellation
//!
//! One background thread advances the engine's epoch every [`TICK`]. Every
//! run installs its *own* epoch callback, which is consulted once per tick
//! and interrupts only that run when its deadline has passed or its caller
//! has gone away. Runs therefore have independent deadlines: an earlier
//! design incremented the shared engine's epoch when one run's deadline
//! expired, which interrupted every other run in flight too (review finding
//! P1-03).
//!
//! Dropping the future returned by [`PythonSandbox::run`] does not stop a
//! blocking thread by itself. A guard held by the future sets the run's
//! cancellation flag when it is dropped, and the epoch callback turns that
//! into a trap within one tick. A semaphore bounds how many interpreters run
//! at once (each may use up to the memory cap), and the permit is held by
//! the blocking thread itself, so a cancelled run keeps its slot until it has
//! actually stopped.
//!
//! The interpreter is pure Python: no NumPy or pandas. That is a capability
//! limit, documented for the model in the tool description.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use thiserror::Error;
use wasmtime::{
    Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline,
};
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

/// SHA-256 of `python-3.12.0.wasm` from
/// vmware-labs/webassembly-language-runtimes release `python/3.12.0+20231211-040d5a6`.
pub const PYTHON_WASM_SHA256: &str =
    "e5dc5a398b07b54ea8fdb503bf68fb583d533f10ec3f930963e02b9505f7a763";

/// Epoch tick: the granularity of wall-time limits and cancellation.
pub const TICK: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct SandboxLimits {
    pub fuel: u64,
    pub max_memory_bytes: usize,
    pub max_output_bytes: usize,
    pub wall_time: Duration,
    /// Interpreters running at the same time, across all tasks.
    pub max_concurrent_runs: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            // Roughly a few seconds of interpreter work.
            fuel: 20_000_000_000,
            max_memory_bytes: 256 * 1024 * 1024,
            max_output_bytes: 64 * 1024,
            wall_time: Duration::from_secs(30),
            max_concurrent_runs: 2,
        }
    }
}

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("the Python runtime could not be loaded: {0}")]
    Load(String),
    #[error("the Python runtime checksum does not match the pinned value")]
    Checksum,
    #[error("sandbox setup failed: {0}")]
    Setup(String),
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct PythonOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// Set when execution was stopped by a limit or by cancellation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_exceeded: Option<String>,
}

struct SandboxState {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

/// Advances the engine epoch every [`TICK`] until dropped.
struct EpochTicker {
    stop: Arc<AtomicBool>,
}

impl EpochTicker {
    fn start(engine: Engine) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("wasm-epoch".to_owned())
            .spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(TICK);
                    engine.increment_epoch();
                }
            })
            .expect("spawning the epoch thread");
        Self { stop }
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Sets the run's cancellation flag when the awaiting future is dropped.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

const STOP_NONE: u8 = 0;
const STOP_DEADLINE: u8 = 1;
const STOP_CANCELLED: u8 = 2;

/// A compiled interpreter shared by all tasks. Cloning is cheap.
#[derive(Clone)]
pub struct PythonSandbox {
    engine: Engine,
    module: Module,
    linker: Arc<Linker<SandboxState>>,
    limits: SandboxLimits,
    permits: Arc<tokio::sync::Semaphore>,
    _ticker: Arc<EpochTicker>,
}

impl PythonSandbox {
    /// Load and compile the interpreter, verifying its checksum first.
    /// Compilation takes a few seconds; do it once at startup.
    pub fn load(path: &Path, limits: SandboxLimits) -> Result<Self, SandboxError> {
        use sha2::Digest;
        let bytes = std::fs::read(path)
            .map_err(|error| SandboxError::Load(format!("{}: {error}", path.display())))?;
        if hex::encode(sha2::Sha256::digest(&bytes)) != PYTHON_WASM_SHA256 {
            return Err(SandboxError::Checksum);
        }
        let mut config = Config::new();
        config.consume_fuel(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(|error| SandboxError::Load(error.to_string()))?;
        let module =
            Module::new(&engine, &bytes).map_err(|error| SandboxError::Load(error.to_string()))?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p1::add_to_linker_sync(&mut linker, |state: &mut SandboxState| {
            &mut state.wasi
        })
        .map_err(|error| SandboxError::Setup(error.to_string()))?;
        Ok(Self {
            _ticker: Arc::new(EpochTicker::start(engine.clone())),
            permits: Arc::new(tokio::sync::Semaphore::new(
                limits.max_concurrent_runs.max(1),
            )),
            engine,
            module,
            linker: Arc::new(linker),
            limits,
        })
    }

    /// The same compiled interpreter with different per-run limits. The
    /// concurrency semaphore stays shared.
    pub fn with_limits(&self, limits: SandboxLimits) -> Self {
        Self {
            limits,
            ..self.clone()
        }
    }

    pub fn limits(&self) -> &SandboxLimits {
        &self.limits
    }

    /// Run `code` with `data_dir` (if any) mounted read-only at `/data`.
    pub async fn run(
        &self,
        code: &str,
        data_dir: Option<PathBuf>,
    ) -> Result<PythonOutcome, SandboxError> {
        self.run_until(code, data_dir, None).await
    }

    /// Like [`run`](Self::run), but never past `deadline` (the task's own
    /// deadline), whichever of it and the sandbox wall time comes first.
    /// The wall time is measured from when the interpreter starts, after
    /// waiting for a free slot.
    pub async fn run_until(
        &self,
        code: &str,
        data_dir: Option<PathBuf>,
        deadline: Option<Instant>,
    ) -> Result<PythonOutcome, SandboxError> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| SandboxError::Setup(error.to_string()))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(cancel.clone());
        let sandbox = self.clone();
        let code = code.to_owned();
        let run_deadline = Instant::now() + self.limits.wall_time;
        let run_deadline = deadline.map_or(run_deadline, |task| task.min(run_deadline));
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            sandbox.run_blocking(&code, data_dir.as_deref(), run_deadline, cancel)
        })
        .await
        .map_err(|error| SandboxError::Setup(error.to_string()))?
    }

    fn run_blocking(
        &self,
        code: &str,
        data_dir: Option<&Path>,
        deadline: Instant,
        cancel: Arc<AtomicBool>,
    ) -> Result<PythonOutcome, SandboxError> {
        let stdout = MemoryOutputPipe::new(self.limits.max_output_bytes);
        let stderr = MemoryOutputPipe::new(self.limits.max_output_bytes);
        let mut builder = WasiCtxBuilder::new();
        builder
            .stdout(stdout.clone())
            .stderr(stderr.clone())
            .args(&["python", "-I", "-S", "-c", code])
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONIOENCODING", "utf-8");
        if let Some(dir) = data_dir {
            builder
                .preopened_dir(dir, "/data", FsPerms::ReadOnly)
                .map_err(|error| SandboxError::Setup(error.to_string()))?;
        }
        let state = SandboxState {
            wasi: builder.build_p1(),
            limits: StoreLimitsBuilder::new()
                .memory_size(self.limits.max_memory_bytes)
                .instances(1)
                .build(),
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(self.limits.fuel)
            .map_err(|error| SandboxError::Setup(error.to_string()))?;
        // Consulted once per tick; interrupts only this store.
        let stop = Arc::new(AtomicU8::new(STOP_NONE));
        let stop_reason = stop.clone();
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |_| {
            if cancel.load(Ordering::Relaxed) {
                stop_reason.store(STOP_CANCELLED, Ordering::Relaxed);
                Ok(UpdateDeadline::Interrupt)
            } else if Instant::now() >= deadline {
                stop_reason.store(STOP_DEADLINE, Ordering::Relaxed);
                Ok(UpdateDeadline::Interrupt)
            } else {
                Ok(UpdateDeadline::Continue(1))
            }
        });

        let outcome = self
            .linker
            .instantiate(&mut store, &self.module)
            .and_then(|instance| instance.get_typed_func::<(), ()>(&mut store, "_start"))
            .and_then(|start| start.call(&mut store, ()));

        let (exit_code, limit_exceeded) = match outcome {
            Ok(()) => (0, None),
            Err(error) => {
                if let Some(exit) = error.downcast_ref::<wasmtime_wasi::I32Exit>() {
                    (exit.0, None)
                } else if let Some(trap) = error.downcast_ref::<wasmtime::Trap>() {
                    let reason = match trap {
                        wasmtime::Trap::OutOfFuel => "CPU budget exhausted".to_owned(),
                        wasmtime::Trap::Interrupt => match stop.load(Ordering::Relaxed) {
                            STOP_CANCELLED => "cancelled".to_owned(),
                            _ => "wall-time limit reached".to_owned(),
                        },
                        other => format!("trap: {other}"),
                    };
                    (-1, Some(reason))
                } else {
                    (-1, Some(format!("{error:#}").chars().take(500).collect()))
                }
            }
        };
        Ok(PythonOutcome {
            exit_code,
            stdout: String::from_utf8_lossy(&stdout.contents()).into_owned(),
            stderr: String::from_utf8_lossy(&stderr.contents()).into_owned(),
            limit_exceeded,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interpreter is a 25 MB download kept out of Git
    /// (`scripts/fetch-python-wasm.sh`). Without it these tests print a skip
    /// notice and pass vacuously, unless `REQUIRE_PYTHON_SANDBOX=1` is set
    /// (as `scripts/check.sh` does), in which case they fail.
    fn base() -> Option<PythonSandbox> {
        static BASE: std::sync::OnceLock<Option<PythonSandbox>> = std::sync::OnceLock::new();
        BASE.get_or_init(|| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/python-3.12.0.wasm");
            if !path.exists() {
                assert!(
                    std::env::var_os("REQUIRE_PYTHON_SANDBOX").is_none(),
                    "REQUIRE_PYTHON_SANDBOX is set but {} is missing",
                    path.display()
                );
                eprintln!("skipping: {} not present", path.display());
                return None;
            }
            Some(PythonSandbox::load(&path, SandboxLimits::default()).expect("loads"))
        })
        .clone()
    }

    fn sandbox(limits: SandboxLimits) -> Option<PythonSandbox> {
        base().map(|base| base.with_limits(limits))
    }

    /// A sandbox with its own semaphore, for tests that rely on slot counts.
    fn isolated(limits: SandboxLimits) -> Option<PythonSandbox> {
        base().map(|base| PythonSandbox {
            permits: Arc::new(tokio::sync::Semaphore::new(limits.max_concurrent_runs)),
            ..base.with_limits(limits)
        })
    }

    const BUSY_FOR_TWO_SECONDS: &str =
        "import time\nt = time.time()\nwhile time.time() - t < 2: pass\nprint('DONE')";

    #[tokio::test]
    async fn runs_python_and_captures_output() {
        let Some(sandbox) = sandbox(SandboxLimits::default()) else {
            return;
        };
        let outcome = sandbox
            .run("print(sum(range(101)))", None)
            .await
            .expect("runs");
        assert_eq!(outcome.exit_code, 0, "{outcome:?}");
        assert_eq!(outcome.stdout.trim(), "5050");
    }

    #[tokio::test]
    async fn cannot_open_network_connections_or_host_files() {
        let Some(sandbox) = sandbox(SandboxLimits::default()) else {
            return;
        };
        let code = r#"
import os
try:
    import socket
    socket.create_connection(("example.com", 80), timeout=2)
    print("NET-OK")
except Exception as e:
    print("NET-BLOCKED", type(e).__name__)
for p in ["/etc/passwd", "/Users", "/home", "../Cargo.toml", "/data"]:
    try:
        print(p, os.listdir(p) if os.path.isdir(p) else open(p).read()[:20])
    except Exception as e:
        print(p, "BLOCKED", type(e).__name__)
print("ENV", sorted(os.environ))
"#;
        let outcome = sandbox.run(code, None).await.expect("runs");
        assert!(!outcome.stdout.contains("NET-OK"), "{outcome:?}");
        assert!(
            outcome.stdout.contains("/etc/passwd BLOCKED"),
            "{outcome:?}"
        );
        assert!(
            outcome
                .stdout
                .contains("ENV ['PYTHONDONTWRITEBYTECODE', 'PYTHONIOENCODING']"),
            "only the two variables set by the sandbox are visible: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn infinite_loops_are_stopped() {
        let Some(sandbox) = sandbox(SandboxLimits {
            fuel: 2_000_000_000,
            ..SandboxLimits::default()
        }) else {
            return;
        };
        let outcome = sandbox.run("while True: pass", None).await.expect("runs");
        assert!(outcome.limit_exceeded.is_some(), "{outcome:?}");
    }

    #[tokio::test]
    async fn memory_is_capped() {
        let Some(sandbox) = sandbox(SandboxLimits {
            max_memory_bytes: 64 * 1024 * 1024,
            ..SandboxLimits::default()
        }) else {
            return;
        };
        let outcome = sandbox
            .run("x = bytearray(200 * 1024 * 1024)\nprint('allocated')", None)
            .await
            .expect("runs");
        assert!(!outcome.stdout.contains("allocated"), "{outcome:?}");
        assert_ne!(outcome.exit_code, 0);
    }

    #[tokio::test]
    async fn data_directory_is_read_only() {
        let Some(sandbox) = sandbox(SandboxLimits::default()) else {
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("input.csv"), "a,b\n1,2\n").expect("write");
        let code = "print(open('/data/input.csv').read().strip())\ntry:\n    open('/data/new.txt','w').write('x')\n    print('WROTE')\nexcept Exception as e:\n    print('READONLY', type(e).__name__)";
        let outcome = sandbox
            .run(code, Some(dir.path().to_path_buf()))
            .await
            .expect("runs");
        assert!(outcome.stdout.contains("a,b\n1,2"), "{outcome:?}");
        assert!(outcome.stdout.contains("READONLY"), "{outcome:?}");
        assert!(!dir.path().join("new.txt").exists());
    }

    /// Regression for P1-03: one run reaching its deadline must not
    /// interrupt another run that is still within its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_runs_have_independent_deadlines() {
        let unlimited_fuel = SandboxLimits {
            fuel: u64::MAX / 4,
            ..SandboxLimits::default()
        };
        let Some(short) = isolated(SandboxLimits {
            wall_time: Duration::from_secs(1),
            ..unlimited_fuel.clone()
        }) else {
            return;
        };
        let long = short.with_limits(SandboxLimits {
            wall_time: Duration::from_secs(20),
            ..unlimited_fuel
        });
        let looping = tokio::spawn(async move { short.run("while True: pass", None).await });
        let busy = long.run(BUSY_FOR_TWO_SECONDS, None).await.expect("runs");
        let looping = looping.await.expect("joins").expect("runs");
        assert_eq!(
            looping.limit_exceeded.as_deref(),
            Some("wall-time limit reached")
        );
        assert_eq!(busy.limit_exceeded, None, "{busy:?}");
        assert_eq!(busy.stdout.trim(), "DONE");
    }

    #[tokio::test]
    async fn the_sandbox_keeps_working_after_a_timeout() {
        let Some(sandbox) = sandbox(SandboxLimits {
            fuel: u64::MAX / 4,
            wall_time: Duration::from_millis(500),
            ..SandboxLimits::default()
        }) else {
            return;
        };
        for _ in 0..2 {
            let stopped = sandbox.run("while True: pass", None).await.expect("runs");
            assert_eq!(
                stopped.limit_exceeded.as_deref(),
                Some("wall-time limit reached")
            );
            let ok = sandbox.run("print(6 * 7)", None).await.expect("runs");
            assert_eq!(ok.stdout.trim(), "42", "{ok:?}");
        }
    }

    /// Dropping the future (task timeout, operator abort) stops the
    /// interpreter within a tick, long before its own wall time, and frees
    /// its slot: with one slot, the next run can only start once the
    /// cancelled one has really stopped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_the_future_stops_the_computation() {
        let Some(sandbox) = isolated(SandboxLimits {
            fuel: u64::MAX / 4,
            wall_time: Duration::from_secs(60),
            max_concurrent_runs: 1,
            ..SandboxLimits::default()
        }) else {
            return;
        };
        let started = Instant::now();
        let running = {
            let sandbox = sandbox.clone();
            tokio::spawn(async move { sandbox.run("while True: pass", None).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        running.abort();
        let next = sandbox.run("print('next')", None).await.expect("runs");
        assert_eq!(next.stdout.trim(), "next");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the cancelled loop kept its slot for {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_task_deadline_shortens_the_wall_time() {
        let Some(sandbox) = sandbox(SandboxLimits {
            fuel: u64::MAX / 4,
            ..SandboxLimits::default()
        }) else {
            return;
        };
        let started = Instant::now();
        let outcome = sandbox
            .run_until(
                "while True: pass",
                None,
                Some(Instant::now() + Duration::from_millis(400)),
            )
            .await
            .expect("runs");
        assert_eq!(
            outcome.limit_exceeded.as_deref(),
            Some("wall-time limit reached")
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn output_is_bounded() {
        let Some(sandbox) = sandbox(SandboxLimits {
            max_output_bytes: 4_096,
            ..SandboxLimits::default()
        }) else {
            return;
        };
        let outcome = sandbox
            .run(
                "import sys\nfor _ in range(10000): sys.stdout.write('x' * 100)\n",
                None,
            )
            .await
            .expect("runs");
        assert!(outcome.stdout.len() <= 4_096, "{}", outcome.stdout.len());
        assert!(outcome.stderr.len() <= 4_096);
    }

    #[tokio::test]
    async fn path_traversal_and_other_tasks_files_are_unreachable() {
        let Some(sandbox) = sandbox(SandboxLimits::default()) else {
            return;
        };
        let mine = tempfile::tempdir().expect("tempdir");
        let other = tempfile::tempdir().expect("tempdir");
        std::fs::write(mine.path().join("mine.txt"), "MINE").expect("write");
        std::fs::write(other.path().join("secret.txt"), "OTHER-TASK").expect("write");
        let other_name = other
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("name");
        let code = format!(
            r#"
import os
targets = ["/data/../{other_name}/secret.txt", "/data/../../etc/passwd",
           "{other_path}/secret.txt", "/data/./../data/mine.txt", "/data/mine.txt"]
for p in targets:
    try:
        print(p, "READ", open(p).read())
    except Exception as e:
        print(p, "BLOCKED", type(e).__name__)
"#,
            other_path = other.path().display()
        );
        let outcome = sandbox
            .run(&code, Some(mine.path().to_path_buf()))
            .await
            .expect("runs");
        assert!(!outcome.stdout.contains("OTHER-TASK"), "{outcome:?}");
        assert!(!outcome.stdout.contains("root:"), "{outcome:?}");
        assert!(
            outcome.stdout.contains("/data/mine.txt READ MINE"),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_missing_or_altered_interpreter_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("python.wasm");
        assert!(matches!(
            PythonSandbox::load(&missing, SandboxLimits::default()),
            Err(SandboxError::Load(_))
        ));
        std::fs::write(&missing, b"\0asm not really").expect("write");
        assert!(matches!(
            PythonSandbox::load(&missing, SandboxLimits::default()),
            Err(SandboxError::Checksum)
        ));
    }
}
