#!/usr/bin/env bash
# Install orca-rs for one user: binaries, a systemd user unit and a default
# config. No root, and nothing outside --prefix, --unit-dir and
# ~/.config/orca-rs is written.
#
# This script never runs systemctl and never touches the stock Orca install
# (~/.config/orca, orca-serve.service, the stock wrapper). It prints the two
# systemctl lines for the owner to run.
#
# Usage:
#   packaging/install.sh [--prefix DIR] [--unit-dir DIR] [--binaries DIR]
#                        [--path DIRS] [--dry-run] [--uninstall]
#
#   --prefix DIR     Install root (default ~/.local)
#   --unit-dir DIR   systemd user unit directory (default ~/.config/systemd/user)
#   --binaries DIR   Copy orca-rs and orca-ptyd from DIR instead of building
#   --path DIRS      PATH the unit gives the runtime and its agents
#                    (default ~/.opencode/bin:~/.local/bin:/usr/local/bin:/usr/bin:/bin)
#   --dry-run        Print every action; write nothing
#   --uninstall      Remove only what this script's manifest says it installed
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")" && pwd)
ROOT_DIR=$(cd -- "$SCRIPT_DIR/.." && pwd)
UNIT_TEMPLATE="$SCRIPT_DIR/systemd/orca-rs.service"

PREFIX="${HOME:?HOME is not set}/.local"
UNIT_DIR="${HOME:?HOME is not set}/.config/systemd/user"
BINARIES=""
SERVICE_PATH="$HOME/.opencode/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin"
DRY_RUN=0
UNINSTALL=0

usage() {
    cat <<'EOF'
Install orca-rs for one user: binaries, a systemd user unit and a default
config. No root, and nothing outside --prefix, --unit-dir and
~/.config/orca-rs is written. Never runs systemctl.

Usage:
  packaging/install.sh [--prefix DIR] [--unit-dir DIR] [--binaries DIR]
                       [--path DIRS] [--dry-run] [--uninstall]

  --prefix DIR     Install root (default ~/.local)
  --unit-dir DIR   systemd user unit directory (default ~/.config/systemd/user)
  --binaries DIR   Copy orca-rs and orca-ptyd from DIR instead of building
  --path DIRS      PATH the unit gives the runtime and its agents
  --dry-run        Print every action; write nothing
  --uninstall      Remove only what this script's manifest says it installed
EOF
}

die() {
    printf 'install.sh: %s\n' "$*" >&2
    exit 1
}

say() {
    printf '%s\n' "$*"
}

while (($# > 0)); do
    case "$1" in
        --prefix)
            [[ $# -ge 2 ]] || die "--prefix needs a directory"
            PREFIX=$2
            shift 2
            ;;
        --unit-dir)
            [[ $# -ge 2 ]] || die "--unit-dir needs a directory"
            UNIT_DIR=$2
            shift 2
            ;;
        --binaries)
            [[ $# -ge 2 ]] || die "--binaries needs a directory"
            BINARIES=$2
            shift 2
            ;;
        --path)
            [[ $# -ge 2 ]] || die "--path needs a value"
            SERVICE_PATH=$2
            shift 2
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --uninstall)
            UNINSTALL=1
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

[[ -n $PREFIX ]] || die "--prefix must not be empty"
[[ $PREFIX != / ]] || die "refusing to install into /"
PREFIX=$(realpath -m -- "$PREFIX")
UNIT_DIR=$(realpath -m -- "$UNIT_DIR")
BIN_DIR="$PREFIX/bin"
UNIT_FILE="$UNIT_DIR/orca-rs.service"
SHARE_DIR="$PREFIX/share/orca-rs"
MANIFEST="$SHARE_DIR/install-manifest.txt"
DATA_DIR="$HOME/.config/orca-rs"
CONFIG_FILE="$DATA_DIR/config.toml"
STOCK_DIR="$HOME/.config/orca"

for path in "$PREFIX" "$UNIT_DIR" "$DATA_DIR"; do
    case "$(realpath -m -- "$path")/" in
        "$STOCK_DIR"/*) die "refusing to write inside the stock Orca folder: $path" ;;
    esac
done

default_config() {
    cat <<'EOF'
# orca-rs configuration. Created by packaging/install.sh; edit it freely.
# orca-rs never reads ~/.config/orca and never touches orca-serve.

[server]
# Launch orca-ptyd in its own systemd scope, so `systemctl --user restart
# orca-rs` does not stop the PTY daemon or the agent PTYs it owns.
ptyd_systemd_scope = true

[websocket]
# `orca-rs serve` reads this section; the packaged unit passes only --config.
# These are the stock --bind / --port / --pairing-address options:
#   bind    = the address to listen on (loopback by default)
#   port    = 6770 by default, so the stock server keeps 6768/6769
#   advertise = the --pairing-address to publish, e.g. "runtime.example";
#               unset publishes the loopback address
bind = "127.0.0.1"
port = 6770
# Keep refusing public source addresses (D6). Change only on purpose.
refuse_public = true
# advertise = "runtime.example"

[logging]
level = "info"
EOF
}

render_unit() {
    local text
    text=$(<"$UNIT_TEMPLATE")
    text=${text//@PREFIX@/$PREFIX}
    text=${text//@SERVICE_PATH@/$SERVICE_PATH}
    printf '%s\n' "$text"
}

# ---------------------------------------------------------------- uninstall --

uninstall() {
    if [[ ! -f $MANIFEST ]]; then
        say "no orca-rs install manifest at $MANIFEST; nothing to remove"
        return
    fi
    local kind path
    while IFS=$'\t' read -r kind path; do
        case "$kind" in
            ''|'#'*) continue ;;
            file)
                if [[ -e $path ]]; then
                    if ((DRY_RUN)); then
                        say "would remove $path"
                    else
                        rm -f -- "$path"
                        say "removed $path"
                    fi
                fi
                ;;
            config)
                if [[ -f $path ]] && cmp -s -- "$path" <(default_config); then
                    if ((DRY_RUN)); then
                        say "would remove unmodified default config $path"
                    else
                        rm -f -- "$path"
                        say "removed unmodified default config $path"
                    fi
                elif [[ -f $path ]]; then
                    say "kept $path (edited since install)"
                fi
                ;;
        esac
    done <"$MANIFEST"

    if ((DRY_RUN)); then
        say "would remove $MANIFEST"
    else
        rm -f -- "$MANIFEST"
        rmdir -- "$SHARE_DIR" 2>/dev/null || true
        say "removed $MANIFEST"
    fi
    say ""
    say "If the unit was enabled, run these yourself (install.sh never runs systemctl):"
    say "  systemctl --user disable --now orca-rs"
    say "  systemctl --user daemon-reload"
}

# ------------------------------------------------------------------ install --

resolve_binaries() {
    if [[ -n $BINARIES ]]; then
        BINARIES=$(realpath -m -- "$BINARIES")
        [[ -f $BINARIES/orca-rs && -f $BINARIES/orca-ptyd ]] ||
            die "--binaries $BINARIES must contain orca-rs and orca-ptyd"
        return
    fi
    if [[ -x $ROOT_DIR/target/release/orca-rs && -x $ROOT_DIR/target/release/orca-ptyd ]]; then
        BINARIES="$ROOT_DIR/target/release"
        return
    fi
    if ((DRY_RUN)); then
        say "would build: cargo build --release -p orca-rs -p orca-ptyd (in $ROOT_DIR)"
        BINARIES="$ROOT_DIR/target/release"
        return
    fi
    say "building release binaries (set --binaries to skip this)..."
    (cd -- "$ROOT_DIR" && cargo build --release -p orca-rs -p orca-ptyd)
    BINARIES="$ROOT_DIR/target/release"
}

install_files() {
    resolve_binaries

    local config_created=0
    local config_owned=0
    if [[ ! -e $CONFIG_FILE ]]; then
        config_created=1
        config_owned=1
    elif [[ -f $MANIFEST ]] && grep -q $'^config\t' "$MANIFEST"; then
        # A previous install created it; keep owning it so uninstall still
        # removes the default, or reports that the user edited it.
        config_owned=1
    fi

    if ((DRY_RUN)); then
        say "would create directory $BIN_DIR"
        say "would install $BINARIES/orca-rs -> $BIN_DIR/orca-rs"
        say "would install $BINARIES/orca-ptyd -> $BIN_DIR/orca-ptyd"
        say "would create directory $UNIT_DIR"
        say "would render $UNIT_TEMPLATE -> $UNIT_FILE"
        if ((config_created)); then
            say "would write default config $CONFIG_FILE"
        else
            say "would keep existing $CONFIG_FILE"
        fi
        say "would write manifest $MANIFEST"
        say ""
        say "Rendered unit:"
        render_unit
        say ""
        say "Then run these yourself (install.sh never runs systemctl):"
        say "  systemctl --user daemon-reload"
        say "  systemctl --user enable --now orca-rs"
        return
    fi

    mkdir -p -- "$BIN_DIR" "$UNIT_DIR" "$SHARE_DIR"
    install -m 0755 -- "$BINARIES/orca-rs" "$BIN_DIR/orca-rs"
    install -m 0755 -- "$BINARIES/orca-ptyd" "$BIN_DIR/orca-ptyd"
    render_unit >"$UNIT_FILE"
    chmod 0644 -- "$UNIT_FILE"

    {
        printf '# orca-rs install manifest v1\n'
        printf 'file\t%s\n' "$BIN_DIR/orca-rs"
        printf 'file\t%s\n' "$BIN_DIR/orca-ptyd"
        printf 'file\t%s\n' "$UNIT_FILE"
        if ((config_owned)); then
            printf 'config\t%s\n' "$CONFIG_FILE"
        fi
    } >"$MANIFEST"

    if ((config_created)); then
        mkdir -p -- "$DATA_DIR"
        default_config >"$CONFIG_FILE"
        chmod 0600 -- "$CONFIG_FILE"
        say "wrote default config $CONFIG_FILE"
    else
        say "kept existing config $CONFIG_FILE (edits are never overwritten)"
    fi

    say "installed $BIN_DIR/orca-rs"
    say "installed $BIN_DIR/orca-ptyd"
    say "rendered $UNIT_FILE"
    say "wrote $MANIFEST"
    say ""
    say "Then run these yourself (install.sh never runs systemctl):"
    say "  systemctl --user daemon-reload"
    say "  systemctl --user enable --now orca-rs"
}

if ((UNINSTALL)); then
    uninstall
else
    install_files
fi
