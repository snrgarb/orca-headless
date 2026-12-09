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

warn() {
    printf 'install.sh: warning: %s\n' "$*" >&2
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
UNIT_DIR_ARG=$UNIT_DIR
UNIT_DIR=$(realpath -m -- "$UNIT_DIR")
BIN_DIR="$PREFIX/bin"
UNIT_FILE="$UNIT_DIR/orca-rs.service"
SHARE_DIR="$PREFIX/share/orca-rs"
MANIFEST="$SHARE_DIR/install-manifest.txt"
DATA_DIR=$(realpath -m -- "$HOME/.config/orca-rs")
CONFIG_FILE="$DATA_DIR/config.toml"
STOCK_DIR=$(realpath -m -- "$HOME/.config/orca")

# Refuse a redirect that could land this script's files in the stock Orca
# folder. A symlink at the final component is always refused, because writing
# through it lands a file outside the prefix the owner named. A symlinked
# ancestor is allowed for dotfile managers (`~/.config/systemd` -> a symlink)
# only when the fully resolved path stays outside ~/.config/orca.
require_unredirected_dir() {
    local label=$1 dir=$2 resolved
    if [[ -L $dir ]]; then
        die "$label $dir is a symlink; refusing to install there"
    fi
    resolved=$(realpath -m -- "$dir")
    case "$resolved/" in
        "$STOCK_DIR"/*)
            die "$label $dir resolves to $resolved inside the stock Orca folder; refusing to install there"
            ;;
    esac
}
require_unredirected_dir "--prefix/bin" "$BIN_DIR"
require_unredirected_dir "--unit-dir" "$UNIT_DIR_ARG"

# The unit interpolates the prefix and the agent PATH into systemd's own
# syntax, where whitespace splits argv and `%` starts a specifier. Refuse such
# values with a clear error rather than guessing at systemd's escaping rules.
require_unit_safe_path() {
    local label=$1 value=$2
    if [[ $value == *[[:space:]]* || $value == *%* || $value == *'"'* ||
        $value == *"'"* || $value == *\\* ]]; then
        die "$label cannot go into a systemd unit unchanged (whitespace, quotes, %, or backslash): $value"
    fi
}
require_unit_safe_path "--prefix" "$PREFIX"
require_unit_safe_path "--unit-dir" "$UNIT_DIR"
require_unit_safe_path "--path" "$SERVICE_PATH"

for path in "$PREFIX" "$UNIT_DIR" "$DATA_DIR"; do
    case "$path/" in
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
# Opt-in metadata trace of the WebSocket wire, for "Add server" captures:
# method names, request ids, params *key names*, sizes and close codes only.
# Never tokens, tickets, keys, nonces, params values or terminal content.
# Off by default; the env override ORCA_RS_WIRE_TRACE=1 turns it on without
# editing this file. See packaging/README.md.
wire_trace = false
EOF
}

# Render the unit template. Values go through `ENVIRON`, not `-v` or a shell
# `${text//...}` substitution, so `&` and `\` in them are literal bytes and are
# never expanded by bash or by a regex replacement.
render_unit() {
    ORCA_UNIT_PREFIX=$PREFIX ORCA_UNIT_PATH=$SERVICE_PATH \
        awk '
            function replace(text, needle, value,   out, at) {
                out = ""
                while ((at = index(text, needle)) > 0) {
                    out = out substr(text, 1, at - 1) value
                    text = substr(text, at + length(needle))
                }
                return out text
            }
            {
                line = replace($0, "@PREFIX@", ENVIRON["ORCA_UNIT_PREFIX"])
                line = replace(line, "@SERVICE_PATH@", ENVIRON["ORCA_UNIT_PATH"])
                print line
            }
        ' "$UNIT_TEMPLATE"
}

# Refuse to write through a symlink: a pre-existing link at one of our paths is
# not something this script installed.
refuse_symlink_target() {
    if [[ -L $1 ]]; then
        die "refusing to write $1: it is a symlink"
    fi
}

# Write a file via a temporary neighbour and `rename`, so the write never
# follows a symlink at the destination and never leaves a half-written file.
write_file_atomic() {
    local path=$1 mode=$2 temp
    refuse_symlink_target "$path"
    temp="$(dirname -- "$path")/.$(basename -- "$path").tmp.$$"
    rm -f -- "$temp"
    cat >"$temp"
    chmod "$mode" -- "$temp"
    mv -f -- "$temp" "$path"
}

# Resolve a manifest entry to one of the exact paths this script derives, or
# fail. A tampered or corrupted manifest therefore cannot name an arbitrary
# file: its paths are only a hint about which of ours were installed.
resolve_owned_path() {
    local raw=$1 candidate
    # `-s`: resolve `..` lexically but do not follow a symlink, so a link at one
    # of our paths is seen as itself and refused by remove_installed_file.
    candidate=$(realpath -m -s -- "$raw" 2>/dev/null) || return 1
    case "$candidate/" in
        "$STOCK_DIR"/*) return 1 ;;
        "$PREFIX"/* | "$UNIT_DIR"/* | "$DATA_DIR"/*) ;;
        *) return 1 ;;
    esac
    case "$candidate" in
        "$BIN_DIR/orca-rs" | "$BIN_DIR/orca-ptyd" | "$UNIT_FILE" | "$CONFIG_FILE")
            printf '%s\n' "$candidate"
            ;;
        *) return 1 ;;
    esac
}

remove_installed_file() {
    local path=$1
    if [[ -L $path ]]; then
        warn "not removing $path: it is a symlink, not a file this script installed"
        return
    fi
    if [[ -e $path ]]; then
        if ((DRY_RUN)); then
            say "would remove $path"
        else
            rm -f -- "$path"
            say "removed $path"
        fi
    fi
}

remove_installed_config() {
    local path=$1
    if [[ -L $path ]]; then
        warn "not removing $path: it is a symlink, not the config this script wrote"
        return
    fi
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
}

# ---------------------------------------------------------------- uninstall --

uninstall() {
    if [[ -L $MANIFEST ]]; then
        warn "refusing to read $MANIFEST: it is a symlink; nothing to remove"
        return
    fi
    if [[ ! -f $MANIFEST ]]; then
        say "no orca-rs install manifest at $MANIFEST; nothing to remove"
        return
    fi

    local -A listed=()
    local kind raw target
    local rejected=0
    while IFS=$'\t' read -r kind raw || [[ -n $kind ]]; do
        case "$kind" in
            '' | '#'*) continue ;;
            file)
                if ! target=$(resolve_owned_path "$raw"); then
                    warn "ignoring manifest entry for $raw: not a path this script installs"
                    rejected=1
                    continue
                fi
                if [[ $target == "$CONFIG_FILE" ]]; then
                    warn "ignoring manifest entry for $raw: that is the config, not an installed file"
                    rejected=1
                    continue
                fi
                listed[$target]=file
                ;;
            config)
                if ! target=$(resolve_owned_path "$raw"); then
                    warn "ignoring manifest entry for $raw: not a path this script installs"
                    rejected=1
                    continue
                fi
                if [[ $target != "$CONFIG_FILE" ]]; then
                    warn "ignoring manifest entry for $raw: that is not the config file"
                    rejected=1
                    continue
                fi
                listed[$target]=config
                ;;
            *)
                warn "ignoring unknown manifest entry '$kind' for $raw"
                rejected=1
                ;;
        esac
    done <"$MANIFEST"

    # Remove from the paths this script derives, never from a path the manifest
    # supplied. The manifest only says which of them were installed.
    local path
    for path in "$BIN_DIR/orca-rs" "$BIN_DIR/orca-ptyd" "$UNIT_FILE"; do
        if [[ ${listed[$path]:-} == file ]]; then
            remove_installed_file "$path"
        fi
    done
    if [[ ${listed[$CONFIG_FILE]:-} == config ]]; then
        remove_installed_config "$CONFIG_FILE"
    fi

    if ((DRY_RUN)); then
        say "would remove $MANIFEST"
    elif ((rejected)); then
        # Keep the manifest so an owner can see which entries were refused and
        # fix them; deleting it would orphan any file it still names.
        say "kept $MANIFEST: some entries were rejected (see the warnings above)"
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
    local name
    for name in orca-rs orca-ptyd; do
        refuse_symlink_target "$BIN_DIR/$name"
        install -m 0755 -- "$BINARIES/$name" "$BIN_DIR/$name"
    done
    render_unit | write_file_atomic "$UNIT_FILE" 0644
    refuse_symlink_target "$MANIFEST"

    {
        printf '# orca-rs install manifest v1\n'
        printf 'file\t%s\n' "$BIN_DIR/orca-rs"
        printf 'file\t%s\n' "$BIN_DIR/orca-ptyd"
        printf 'file\t%s\n' "$UNIT_FILE"
        if ((config_owned)); then
            printf 'config\t%s\n' "$CONFIG_FILE"
        fi
    } | write_file_atomic "$MANIFEST" 0644

    if ((config_created)); then
        mkdir -p -- "$DATA_DIR"
        default_config | write_file_atomic "$CONFIG_FILE" 0600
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
