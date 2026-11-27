//! Records build provenance in the binary, for experiment identity:
//!
//! * `GAIA_SOURCE_SHA256`: a digest of every build input (see
//!   `src/provenance.rs`). Always available, `.git` or not.
//! * `GAIA_SOURCE_COMMIT` / `GAIA_SOURCE_DIRTY`: the Git revision, when
//!   known. A `GAIA_SOURCE_COMMIT` environment variable (for example a
//!   Docker build argument) takes precedence; otherwise `git` is asked.
//!   Without either the value is `unknown`. Dirtiness is a hint: the content
//!   digest is what identifies the sources.
//! * `GAIA_RUSTC_VERSION`: the compiler that built the binary.

#[allow(dead_code)]
#[path = "src/provenance.rs"]
mod provenance;

use std::path::Path;
use std::process::Command;

fn run(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-env-changed=GAIA_SOURCE_COMMIT");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    for input in provenance::INPUT_FILES.iter().chain(provenance::INPUT_DIRS) {
        println!("cargo:rerun-if-changed={input}");
    }
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_owned());
    let digest = provenance::source_digest(Path::new(&root))
        .unwrap_or_else(|error| panic!("cannot digest the build inputs: {error}"));
    let (commit, dirty) = match std::env::var("GAIA_SOURCE_COMMIT") {
        Ok(commit) if !commit.trim().is_empty() => (commit.trim().to_owned(), "unknown".to_owned()),
        _ => match run("git", &["rev-parse", "HEAD"]) {
            Some(commit) => {
                let dirty = run("git", &["status", "--porcelain", "--untracked-files=no"])
                    .map(|status| (!status.is_empty()).to_string())
                    .unwrap_or_else(|| "unknown".to_owned());
                (commit, dirty)
            }
            None => ("unknown".to_owned(), "unknown".to_owned()),
        },
    };
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let rustc_version = run(&rustc, &["-V"]).unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=GAIA_SOURCE_SHA256={digest}");
    println!("cargo:rustc-env=GAIA_SOURCE_COMMIT={commit}");
    println!("cargo:rustc-env=GAIA_SOURCE_DIRTY={dirty}");
    println!("cargo:rustc-env=GAIA_RUSTC_VERSION={rustc_version}");
}
