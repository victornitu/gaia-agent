//! Records the source revision in the binary, for experiment provenance.
//!
//! `GAIA_SOURCE_COMMIT` (for example a Docker build argument) takes
//! precedence; otherwise `git` is asked. Inside a Docker build there is no
//! `.git`, so the value is `unknown` unless the argument is passed. Dirtiness
//! is evaluated when the build script runs, which Cargo repeats only when
//! the files below change: treat it as a hint, not proof.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-env-changed=GAIA_SOURCE_COMMIT");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    println!("cargo:rerun-if-changed=src");
    let (commit, dirty) = match std::env::var("GAIA_SOURCE_COMMIT") {
        Ok(commit) if !commit.trim().is_empty() => (commit.trim().to_owned(), "unknown".to_owned()),
        _ => match git(&["rev-parse", "HEAD"]) {
            Some(commit) => {
                let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                    .map(|status| (!status.is_empty()).to_string())
                    .unwrap_or_else(|| "unknown".to_owned());
                (commit, dirty)
            }
            None => ("unknown".to_owned(), "unknown".to_owned()),
        },
    };
    println!("cargo:rustc-env=GAIA_SOURCE_COMMIT={commit}");
    println!("cargo:rustc-env=GAIA_SOURCE_DIRTY={dirty}");
}
