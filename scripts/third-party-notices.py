#!/usr/bin/env python3
"""Generate THIRD-PARTY-NOTICES.txt: every crate compiled into the
gaia-agent binary on the Docker targets, its declared licence, and the
licence texts it ships, plus the non-Rust components of the Docker image.

    scripts/third-party-notices.py            write THIRD-PARTY-NOTICES.txt
    scripts/third-party-notices.py --check    fail if the file is out of date

Licence texts come from the published crate sources in Cargo's registry
cache (run `cargo fetch --locked` first). A crate that publishes no licence
file gets the upstream text from licenses/<crate>-LICENSE when we keep one;
the script fails if any crate is left without a text. This is an inventory
for notice obligations, not legal advice.
"""

import hashlib
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUTPUT = ROOT / "THIRD-PARTY-NOTICES.txt"
TARGETS = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
# Crates that publish no licence file: the upstream project's text.
UPSTREAM = {
    "cozy-chess": "cozy-chess-LICENSE",
    "cozy-chess-types": "cozy-chess-LICENSE",
    "rig-agent": "rig-LICENSE",
    "rig-derive": "rig-LICENSE",
    "rig-http": "rig-LICENSE",
    "rig-memory": "rig-LICENSE",
    "rig-reqwest": "rig-LICENSE",
    "tower-sessions-core": "tower-sessions-LICENSE",
    "tower-sessions-memory-store": "tower-sessions-LICENSE",
    "wast": "wasm-tools-LICENSE",
}
UPSTREAM_PREFIXES = {"cranelift-": "wasmtime-LICENSE", "pulley-": "wasmtime-LICENSE",
                     "wasmtime-": "wasmtime-LICENSE"}
# Crates declaring MIT whose upstream publishes no licence file at all.
MIT_WITHOUT_FILE = {"pdf-extract", "adobe-cmap-parser", "type1-encoding-parser"}
LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense)([-._].*)?$", re.I)

IMAGE_COMPONENTS = """\
The Docker image also contains, outside the Rust binary:

* python-3.12.0.wasm (Python sandbox), downloaded and checksum-verified at
  build time from
  https://github.com/vmware-labs/webassembly-language-runtimes/releases/tag/python%2F3.12.0%2B20231211-040d5a6
  It is CPython 3.12.0 compiled to WebAssembly (WASI) with wasi-sdk 20. It
  contains:
    - CPython 3.12.0: Python Software Foundation License Version 2 and the
      other terms in CPython's LICENSE file (reproduced below);
    - wasi-libc (wasi-sdk 20): Apache-2.0 WITH LLVM-exception, with parts
      under MIT (musl) and other permissive terms,
      https://github.com/WebAssembly/wasi-libc/blob/main/LICENSE ;
    - zlib 1.2.13: zlib License, https://zlib.net/zlib_license.html ;
    - SQLite 3.42.0: public domain, https://sqlite.org/copyright.html ;
    - bzip2 1.0.8: bzip2 licence (BSD-style), https://sourceware.org/bzip2/ ;
    - libuuid 1.0.3: BSD-3-Clause, https://sourceforge.net/projects/libuuid/ ;
    - build scripts by VMware, Inc.: Apache-2.0,
      https://github.com/vmware-labs/webassembly-language-runtimes/blob/main/LICENSE
* Debian bookworm base system packages (ca-certificates and the base image):
  their copyright files are in /usr/share/doc/*/copyright inside the image.
"""


def run(*args: str) -> str:
    return subprocess.run(args, cwd=ROOT, check=True, capture_output=True, text=True).stdout


def shipped_packages() -> set[tuple[str, str]]:
    packages = set()
    for target in TARGETS:
        tree = run("cargo", "tree", "--locked", "--all-features", "-e", "normal",
                   "--target", target, "--prefix", "none", "--format", "{p}")
        for line in tree.splitlines():
            parts = line.split()
            if len(parts) >= 2 and parts[1].startswith("v"):
                packages.add((parts[0], parts[1][1:]))
    packages.discard(("gaia-agent", run("cargo", "pkgid").strip().rsplit("@", 1)[-1]))
    return {package for package in packages if package[0] != "gaia-agent"}


def upstream_file(name: str) -> str | None:
    if name in UPSTREAM:
        return UPSTREAM[name]
    for prefix, file_name in UPSTREAM_PREFIXES.items():
        if name.startswith(prefix):
            return file_name
    return None


def license_texts(directory: pathlib.Path, name: str, authors: list[str]) -> list[tuple[str, str]]:
    texts = []
    candidates = sorted(directory.iterdir()) if directory.is_dir() else []
    for path in candidates:
        if path.is_file() and LICENSE_FILE.match(path.name):
            texts.append((path.name, path.read_text(encoding="utf-8", errors="replace")))
        elif path.is_dir() and path.name.lower() in ("licenses", "license"):
            for inner in sorted(path.iterdir()):
                if inner.is_file():
                    texts.append((f"{path.name}/{inner.name}",
                                  inner.read_text(encoding="utf-8", errors="replace")))
    if texts:
        return texts
    upstream = upstream_file(name)
    if upstream:
        path = ROOT / "licenses" / upstream
        texts.append((f"upstream licence, licenses/{upstream}", path.read_text()))
    elif name in MIT_WITHOUT_FILE:
        template = (ROOT / "licenses" / "MIT-template.txt").read_text()
        holders = ", ".join(author.split(" <")[0] for author in authors) or "the authors"
        texts.append(("declared MIT, no upstream file; standard MIT text",
                      template.replace("{authors}", holders)))
    return texts


def normalize(text: str) -> str:
    return "\n".join(line.rstrip() for line in text.strip().splitlines()) + "\n"


def generate() -> str:
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1"))
    by_id = {(p["name"], p["version"]): p for p in metadata["packages"]}
    shipped = sorted(shipped_packages())
    missing = []
    rows = []
    texts: dict[str, dict] = {}
    for name, version in shipped:
        package = by_id[(name, version)]
        directory = pathlib.Path(package["manifest_path"]).parent
        found = license_texts(directory, name, package.get("authors") or [])
        if not found:
            missing.append(f"{name} {version}")
        rows.append((name, version, package.get("license") or "(none declared)",
                     package.get("repository") or ""))
        for file_name, text in found:
            body = normalize(text)
            digest = hashlib.sha256(body.encode()).hexdigest()
            entry = texts.setdefault(digest, {"text": body, "users": []})
            entry["users"].append(f"{name} {version} ({file_name})")
    if missing:
        sys.exit("no licence text for: " + ", ".join(missing)
                 + "; add the upstream text as licenses/<crate>-LICENSE")
    out = []
    out.append("THIRD-PARTY NOTICES for gaia-agent\n")
    out.append("Generated by scripts/third-party-notices.py from Cargo.lock; do not edit.\n")
    out.append("gaia-agent itself is licensed under the Apache License 2.0 (LICENSE).\n")
    out.append("This is an inventory for notice obligations, not legal advice.\n\n")
    out.append("=" * 78 + "\n1. Rust crates compiled into the gaia-agent binary\n" + "=" * 78 + "\n")
    out.append(f"Targets: {', '.join(TARGETS)}; all features; normal dependencies.\n")
    out.append(f"{len(rows)} crates. Where a crate offers a choice of licences (\"A OR B\"),\n")
    out.append("gaia-agent uses it under any one permissive option offered.\n\n")
    for name, version, license_expression, repository in rows:
        out.append(f"{name} {version}: {license_expression}" + (f"  <{repository}>" if repository else "") + "\n")
    out.append("\n" + "=" * 78 + "\n2. Other components of the Docker image\n" + "=" * 78 + "\n")
    out.append(IMAGE_COMPONENTS)
    out.append("\n--- CPython 3.12.0 LICENSE ---\n\n")
    out.append(normalize((ROOT / "licenses" / "cpython-3.12.0-LICENSE").read_text()))
    out.append("\n" + "=" * 78 + "\n3. Licence texts shipped by the crates\n" + "=" * 78 + "\n")
    out.append("Each distinct text appears once, followed by the crates it comes from.\n")
    for digest in sorted(texts, key=lambda d: (texts[d]["users"][0], d)):
        entry = texts[digest]
        out.append("\n" + "-" * 78 + "\nUsed by: " + "; ".join(entry["users"]) + "\n" + "-" * 78 + "\n\n")
        out.append(entry["text"])
    return "".join(out)


def main() -> None:
    content = generate()
    if "--check" in sys.argv:
        current = OUTPUT.read_text() if OUTPUT.exists() else ""
        if current != content:
            sys.exit("THIRD-PARTY-NOTICES.txt is out of date: run scripts/third-party-notices.py")
        print("THIRD-PARTY-NOTICES.txt is up to date")
        return
    OUTPUT.write_text(content)
    print(f"wrote {OUTPUT.relative_to(ROOT)} ({len(content)} bytes)")


if __name__ == "__main__":
    main()
