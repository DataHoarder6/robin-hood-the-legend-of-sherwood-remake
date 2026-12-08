#!/usr/bin/env bash
# Fail fast with a named tool when a suite cannot possibly run. The build-host
# devShell provides these tools; CI must install the same pinned versions before
# calling `check-quality.sh A suite`, not after an 18-minute build.
#
#   scripts/quality-preflight.sh <suite>
#   scripts/quality-preflight.sh <suite> --print-tools   # one required tool per line
set -uo pipefail

suite=${1:?usage: quality-preflight.sh <suite> [--print-tools]}
tools=(cargo)
case $suite in
    client | client-release | test | engine) tools+=(cargo-nextest) ;;
    wasm-release) tools+=(wasm-objdump wasm-opt wasm-strip node python3 sha256sum) ;;
    tooling) tools+=(python3 pnpm node jq) ;;
    editor | editor-browser) tools+=(pnpm node) ;;
    format | lint | wasm-changed | core | contracts | scripting-llvm | assets | protocols | services | parity | parity-cross | client-check | tools | wasm | wasm-tests | browser-audio | native-lifecycle | multiplayer-e2e | gpu | gpu-gl | host | unreferenced-items | web | docs | fixtures-demo | fixtures-fullgame | fixtures-legacy-linux) ;;
    *) printf 'quality-preflight: unknown-suite %s\n' "$suite" >&2; exit 2 ;;
esac

if [ $# -gt 1 ]; then
    if [ "$2" = --print-tools ]; then
        printf '%s\n' "${tools[@]}"
        exit 0
    fi
    printf 'quality-preflight: unknown argument: %s\n' "$2" >&2
    exit 2
fi

missing=0
for tool in "${tools[@]}"; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        printf 'quality-preflight: %s: missing required tool: %s\n' "$suite" "$tool" >&2
        missing=1
    fi
done
if (( missing )); then
    printf 'quality-preflight: %s: install from flake.nix / scripts/install_pinned_wasm_tools.sh\n' "$suite" >&2
    exit 1
fi
printf 'quality-preflight: %s: tools ok\n' "$suite"
