# Upstream licence texts

`scripts/third-party-notices.py` builds `THIRD-PARTY-NOTICES.txt` from the
licence files each crate publishes. Some crates publish none; their texts
come from here:

| File | Used for | Source |
| --- | --- | --- |
| `cozy-chess-LICENSE` | cozy-chess, cozy-chess-types | https://github.com/analog-hors/cozy-chess/blob/master/LICENSE (commit 1d8a04d) |
| `rig-LICENSE` | rig-agent, rig-derive, rig-http, rig-memory, rig-reqwest | https://github.com/0xPlaygrounds/rig/blob/main/LICENSE |
| `wasmtime-LICENSE` | cranelift-*, pulley-*, wasmtime-* crates without a file | https://github.com/bytecodealliance/wasmtime/blob/main/LICENSE |
| `wasm-tools-LICENSE` | wast | https://github.com/bytecodealliance/wasm-tools/blob/main/LICENSE-Apache-2.0_WITH_LLVM-exception |
| `tower-sessions-LICENSE` | tower-sessions-core, tower-sessions-memory-store | https://github.com/maxcountryman/tower-sessions/blob/main/LICENSE |
| `MIT-template.txt` | pdf-extract, adobe-cmap-parser, type1-encoding-parser | Standard MIT text with the crate's `authors`: these crates declare MIT but their repositories (github.com/jrmuizel) publish no licence file |
| `cpython-3.12.0-LICENSE` | the Python WebAssembly interpreter in the Docker image | https://github.com/python/cpython/blob/v3.12.0/LICENSE |

Fetched 2026-11-27. Update a file when the corresponding dependency's
licence changes; `scripts/check.sh` fails when the notices file is stale.
