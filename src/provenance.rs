//! Build-content identity: a deterministic digest of every input that
//! shapes the compiled application (review finding R2-P2-05).
//!
//! A Git revision names a commit, but says nothing about an uncommitted
//! tree, and is absent where `.git` is (a Docker build, a source archive).
//! This digest is computed from the files themselves, so it is available in
//! every build and changes whenever a build input changes:
//!
//! * `Cargo.toml`, `Cargo.lock` (dependency versions and checksums) and
//!   `build.rs`;
//! * every file under `src/` and `templates/` (compile-time templates and
//!   the stylesheet are embedded in the binary).
//!
//! Excluded: credentials and `.env`, evaluation data, `target/`, docs,
//! tests, examples, hidden files and editor backups: none of them reach the
//! binary. The toolchain is recorded separately (`rustc -V`), because a
//! Docker build and a local build of the same sources should share this
//! digest.
//!
//! What it is not: a reproducible-build guarantee. Two builds with the same
//! digest compiled the same sources with the recorded toolchain; their
//! binaries are not proven bit-for-bit identical.
//!
//! This file is also compiled into `build.rs`, so it depends only on `std`
//! and `sha2`.

use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Individual files that are build inputs.
pub const INPUT_FILES: &[&str] = &["Cargo.toml", "Cargo.lock", "build.rs"];
/// Directories whose every file is a build input.
pub const INPUT_DIRS: &[&str] = &["src", "templates"];

/// The build inputs under `root`, as sorted `/`-separated relative paths.
pub fn build_inputs(root: &Path) -> io::Result<Vec<String>> {
    let mut inputs = Vec::new();
    for file in INPUT_FILES {
        if root.join(file).is_file() {
            inputs.push((*file).to_owned());
        }
    }
    for dir in INPUT_DIRS {
        collect(root, &root.join(dir), &mut inputs)?;
    }
    inputs.sort();
    Ok(inputs)
}

fn collect(root: &Path, dir: &Path, inputs: &mut Vec<String>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with('~') {
            continue;
        }
        let path: PathBuf = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect(root, &path, inputs)?;
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let parts: Vec<String> = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect();
            inputs.push(parts.join("/"));
        }
    }
    Ok(())
}

/// SHA-256 over each input's relative path, length and content, in order.
pub fn source_digest(root: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    for input in build_inputs(root)? {
        let content = std::fs::read(root.join(&input))?;
        hasher.update(input.as_bytes());
        hasher.update([0]);
        hasher.update((content.len() as u64).to_le_bytes());
        hasher.update(&content);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |path: &str, content: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, content).expect("write");
        };
        write("Cargo.toml", "[package]\nname = \"x\"\n");
        write("Cargo.lock", "version = 4\n");
        write("build.rs", "fn main() {}\n");
        write("src/main.rs", "fn main() {}\n");
        write("src/agent/mod.rs", "pub fn f() {}\n");
        write("templates/base.html", "<html></html>\n");
        dir
    }

    #[test]
    fn identical_inputs_give_identical_digests() {
        let (a, b) = (tree(), tree());
        let digest = source_digest(a.path()).expect("digest");
        assert_eq!(digest.len(), 64);
        assert_eq!(digest, source_digest(b.path()).expect("digest"));
    }

    #[test]
    fn every_build_input_is_covered() {
        for input in [
            "src/agent/mod.rs",
            "Cargo.lock",
            "Cargo.toml",
            "build.rs",
            "templates/base.html",
        ] {
            let dir = tree();
            let before = source_digest(dir.path()).expect("digest");
            let path = dir.path().join(input);
            let mut content = std::fs::read_to_string(&path).expect("read");
            content.push_str("// changed\n");
            std::fs::write(&path, content).expect("write");
            assert_ne!(
                before,
                source_digest(dir.path()).expect("digest"),
                "{input}"
            );
        }
        // A new source file counts too, and so does a rename.
        let dir = tree();
        let before = source_digest(dir.path()).expect("digest");
        std::fs::rename(
            dir.path().join("src/agent/mod.rs"),
            dir.path().join("src/agent/lib.rs"),
        )
        .expect("rename");
        assert_ne!(before, source_digest(dir.path()).expect("digest"));
    }

    #[test]
    fn credentials_artifacts_and_unrelated_files_are_excluded() {
        let dir = tree();
        let before = source_digest(dir.path()).expect("digest");
        for (path, content) in [
            (".env", "ANTHROPIC_API_KEY=sk-ant-synthetic"),
            ("data/runs/x/run.json", "{}"),
            ("target/release/gaia-agent", "binary"),
            ("docs/notes.md", "notes"),
            ("tests/extra.rs", "#[test] fn t() {}"),
            ("src/.main.rs.swp", "editor"),
            ("src/main.rs~", "backup"),
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, content).expect("write");
        }
        assert_eq!(before, source_digest(dir.path()).expect("digest"));
    }

    #[test]
    fn no_git_metadata_is_needed() {
        let dir = tree();
        assert!(!dir.path().join(".git").exists());
        assert!(source_digest(dir.path()).is_ok());
    }
}
