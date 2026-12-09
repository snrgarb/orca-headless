#!/usr/bin/env bash
# Benchmark orca-rs for TC-14 and write the result files.
#
# Measures idle RSS (serve + orca-ptyd), startup to a working status.get,
# status.get and terminal.read latency over a raw unix socket, and RSS with 10
# fake agents. `--compare-orcad` additionally reads the live orcad processes and
# its existing socket, read-only.
#
# The coordinator runs this, not the worker. Every orca-rs run uses a temp data
# folder and is cleaned up; no real agent is started.
#
# Usage:
#   packaging/bench/bench.sh [--quick] [--duration SECONDS] [--settle SECONDS]
#                            [--calls N] [--out-dir DIR] [--binary PATH]
#                            [--ptyd PATH] [--binary-dir DIR] [--compare-orcad]
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")" && pwd)
ROOT_DIR=$(cd -- "$SCRIPT_DIR/../.." && pwd)

QUICK=0
DURATION=600
SETTLE=5
CALLS=200
OUT_DIR="$ROOT_DIR/docs/bench"
BINARY=""
PTYD=""
BINARY_DIR=""
COMPARE=0

usage() {
    cat <<'EOF'
Benchmark orca-rs for TC-14.

Usage:
  packaging/bench/bench.sh [options]

Options:
  --quick              Short run for tests: settle 1 s, 20 calls, 3 s agent hold
  --duration SECONDS   How long the 10 fake agents stay up (default 600)
  --settle SECONDS     Settle time before the idle RSS read (default 5)
  --calls N            status.get and terminal.read samples (default 200)
  --out-dir DIR        Where the .md and .json go (default docs/bench)
  --binary PATH        orca-rs binary (default target/release, else builds it)
  --ptyd PATH          orca-ptyd binary (default beside orca-rs)
  --binary-dir DIR     Take both binaries from DIR
  --compare-orcad      Also read the live orcad processes and socket (read-only)
  -h, --help           Print this help
EOF
}

die() {
    printf 'bench.sh: %s\n' "$*" >&2
    exit 1
}

while (($# > 0)); do
    case "$1" in
        --quick)
            QUICK=1
            SETTLE=1
            CALLS=20
            DURATION=3
            shift
            ;;
        --duration|--agent-duration)
            [[ $# -ge 2 ]] || die "$1 needs a value"
            DURATION=$2
            shift 2
            ;;
        --settle)
            [[ $# -ge 2 ]] || die "--settle needs a value"
            SETTLE=$2
            shift 2
            ;;
        --calls)
            [[ $# -ge 2 ]] || die "--calls needs a value"
            CALLS=$2
            shift 2
            ;;
        --out-dir)
            [[ $# -ge 2 ]] || die "--out-dir needs a directory"
            OUT_DIR=$2
            shift 2
            ;;
        --binary|--orca-rs)
            [[ $# -ge 2 ]] || die "$1 needs a path"
            BINARY=$2
            shift 2
            ;;
        --ptyd)
            [[ $# -ge 2 ]] || die "--ptyd needs a path"
            PTYD=$2
            shift 2
            ;;
        --binary-dir)
            [[ $# -ge 2 ]] || die "--binary-dir needs a directory"
            BINARY_DIR=$2
            shift 2
            ;;
        --compare-orcad)
            COMPARE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument $1 (try --help)"
            ;;
    esac
done

command -v python3 >/dev/null || die "python3 is required"

if [[ -n $BINARY_DIR ]]; then
    BINARY="$BINARY_DIR/orca-rs"
    PTYD="$BINARY_DIR/orca-ptyd"
elif [[ -z $BINARY ]]; then
    if [[ -x $ROOT_DIR/target/release/orca-rs ]]; then
        BINARY="$ROOT_DIR/target/release/orca-rs"
    else
        printf 'building release binaries...\n'
        (cd -- "$ROOT_DIR" && cargo build --release -p orca-rs -p orca-ptyd)
        BINARY="$ROOT_DIR/target/release/orca-rs"
    fi
fi
if [[ -z $PTYD ]]; then
    PTYD="$(dirname -- "$BINARY")/orca-ptyd"
fi
[[ -x $BINARY ]] || die "orca-rs binary not executable: $BINARY"
[[ -x $PTYD ]] || die "orca-ptyd binary not executable: $PTYD"
# The client runs from a temp working directory; make both paths absolute.
BINARY=$(realpath -m -- "$BINARY")
PTYD=$(realpath -m -- "$PTYD")

mkdir -p -- "$OUT_DIR"
DATE=$(date +%Y-%m-%d)
HOST=$(hostname -s 2>/dev/null || hostname)
HOST=${HOST//[^A-Za-z0-9._-]/-}
JSON_OUT="$OUT_DIR/$DATE-$HOST.json"
MD_OUT="$OUT_DIR/$DATE-$HOST.md"
[[ ! -e $JSON_OUT ]] || die "refusing to overwrite $JSON_OUT; move it first"
[[ ! -e $MD_OUT ]] || die "refusing to overwrite $MD_OUT; move it first"

args=(
    --binary "$BINARY"
    --ptyd "$PTYD"
    --calls "$CALLS"
    --settle "$SETTLE"
    --agent-duration "$DURATION"
    --json-out "$JSON_OUT"
    --markdown-out "$MD_OUT"
)
if ((QUICK)); then
    args+=(--quick)
fi
if ((COMPARE)); then
    args+=(--compare-orcad)
fi

# Run the client in the background so a SIGTERM, SIGHUP or Ctrl-C here stops
# it too: it then removes its temp data folder and kills anything it started.
CHILD=""
cleanup() {
    local status=$?
    if [[ -n $CHILD ]]; then
        kill -TERM "$CHILD" 2>/dev/null || true
        wait "$CHILD" 2>/dev/null || true
    fi
    exit "$status"
}
trap cleanup EXIT INT TERM HUP

python3 "$SCRIPT_DIR/bench_client.py" "${args[@]}" &
CHILD=$!
if wait "$CHILD"; then
    status=0
else
    status=$?
fi
CHILD=""
trap - EXIT INT TERM HUP
((status == 0)) || exit "$status"

printf '\nwrote %s\n      %s\n' "$MD_OUT" "$JSON_OUT"
