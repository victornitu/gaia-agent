#!/usr/bin/env bash
# Every offline quality gate, in order. Stops at the first failure and
# prints which gate failed. Nothing here needs credentials or spends money.
#
#   scripts/check.sh            all gates
#   scripts/check.sh --quick    skip the release build, examples and Docker
#   scripts/check.sh --docker   also build and smoke-test the container
#
# The Python sandbox tests are required to run (not skip): fetch the
# interpreter first with scripts/fetch-python-wasm.sh.
set -euo pipefail
cd "$(dirname "$0")/.."

quick=false
docker=false
for arg in "$@"; do
    case "$arg" in
        --quick) quick=true ;;
        --docker) docker=true ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

gate() {
    local name=$1
    shift
    echo
    echo "==> $name: $*"
    if ! "$@"; then
        echo
        echo "FAILED: $name ($*)" >&2
        exit 1
    fi
}

if [ ! -f vendor/python-3.12.0.wasm ]; then
    echo "vendor/python-3.12.0.wasm is missing: run scripts/fetch-python-wasm.sh" >&2
    exit 1
fi
export REQUIRE_PYTHON_SANDBOX=1

gate "format" cargo fmt --all -- --check
gate "lint" cargo clippy --all-targets --all-features --locked -- -D warnings
gate "tests" cargo test --all-features --locked
gate "advisories" cargo audit
gate "dependency policy" cargo deny check
gate "third-party notices" python3 scripts/third-party-notices.py --check
if ! $quick; then
    gate "release build" cargo build --release --locked
    gate "examples build" cargo build --examples --locked
    for example in 01_completion 02_agent_with_tool 03_observing_hooks; do
        gate "example $example" cargo run --quiet --locked --example "$example"
    done
fi
if $docker; then
    commit=$(git rev-parse HEAD 2>/dev/null || echo unknown)
    gate "docker build" docker build --build-arg "GAIA_SOURCE_COMMIT=$commit" -t gaia-agent:check .
    gate "container doctor" docker run --rm -e PYTHON_SANDBOX=on gaia-agent:check gaia-agent doctor
fi
echo
echo "All gates passed."
