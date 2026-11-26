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
//!   capped in-memory pipe, and **wall time** by an epoch deadline.
//!
//! The interpreter is pure Python: no NumPy or pandas. That is a capability
//! limit, documented for the model in the tool description.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use thiserror::Error;
use wasmtime::{Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

/// SHA-256 of `python-3.12.0.wasm` from
/// vmware-labs/webassembly-language-runtimes release `python/3.12.0+20231211-040d5a6`.
pub const PYTHON_WASM_SHA256: &str =
    "e5dc5a398b07b54ea8fdb503bf68fb583d533f10ec3f930963e02b9505f7a763";

#[derive(Clone, Debug)]
pub struct SandboxLimits {
    pub fuel: u64,
    pub max_memory_bytes: usize,
    pub max_output_bytes: usize,
    pub wall_time: Duration,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            // Roughly a few seconds of interpreter work.
            fuel: 20_000_000_000,
            max_memory_bytes: 256 * 1024 * 1024,
            max_output_bytes: 64 * 1024,
            wall_time: Duration::from_secs(30),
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
    /// Set when execution was stopped by a limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_exceeded: Option<String>,
}

struct SandboxState {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

/// A compiled interpreter shared by all tasks. Cloning is cheap.
#[derive(Clone)]
pub struct PythonSandbox {
    engine: Engine,
    module: Module,
    linker: Arc<Linker<SandboxState>>,
    limits: SandboxLimits,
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
            engine,
            module,
            linker: Arc::new(linker),
            limits,
        })
    }

    /// Run `code` with `data_dir` (if any) mounted read-only at `/data`.
    pub async fn run(
        &self,
        code: &str,
        data_dir: Option<PathBuf>,
    ) -> Result<PythonOutcome, SandboxError> {
        let sandbox = self.clone();
        let code = code.to_owned();
        // Advance the epoch after the wall-time limit so a run blocked in a
        // host call or burning fuel slowly still stops.
        let engine = self.engine.clone();
        let wall_time = self.limits.wall_time;
        let ticker = tokio::spawn(async move {
            tokio::time::sleep(wall_time).await;
            engine.increment_epoch();
        });
        let result =
            tokio::task::spawn_blocking(move || sandbox.run_blocking(&code, data_dir.as_deref()))
                .await
                .map_err(|error| SandboxError::Setup(error.to_string()))?;
        ticker.abort();
        result
    }

    fn run_blocking(
        &self,
        code: &str,
        data_dir: Option<&Path>,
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
        store.set_epoch_deadline(1);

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
                        wasmtime::Trap::Interrupt => "wall-time limit reached".to_owned(),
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

    /// The interpreter is a 25 MB download kept out of Git; these tests run
    /// when it is present (`scripts/fetch-python-wasm.sh`).
    fn sandbox(limits: SandboxLimits) -> Option<PythonSandbox> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/python-3.12.0.wasm");
        if !path.exists() {
            eprintln!("skipping: {} not present", path.display());
            return None;
        }
        Some(PythonSandbox::load(&path, limits).expect("loads"))
    }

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
print("ENV", sorted(k for k in os.environ if "KEY" in k or "TOKEN" in k))
"#;
        let outcome = sandbox.run(code, None).await.expect("runs");
        assert!(!outcome.stdout.contains("NET-OK"), "{outcome:?}");
        assert!(
            outcome.stdout.contains("/etc/passwd BLOCKED"),
            "{outcome:?}"
        );
        assert!(outcome.stdout.contains("ENV []"), "{outcome:?}");
    }

    #[tokio::test]
    async fn infinite_loops_are_stopped() {
        let limits = SandboxLimits {
            fuel: 2_000_000_000,
            ..SandboxLimits::default()
        };
        let Some(sandbox) = sandbox(limits) else {
            return;
        };
        let outcome = sandbox.run("while True: pass", None).await.expect("runs");
        assert!(outcome.limit_exceeded.is_some(), "{outcome:?}");
    }

    #[tokio::test]
    async fn memory_is_capped() {
        let limits = SandboxLimits {
            max_memory_bytes: 64 * 1024 * 1024,
            ..SandboxLimits::default()
        };
        let Some(sandbox) = sandbox(limits) else {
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
}
