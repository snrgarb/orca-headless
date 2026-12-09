# orca-rs packaging

Install orca-rs as **a second, side-by-side runtime**: its own data folder
(`~/.config/orca-rs`), its own WebSocket port (default 6770), its own systemd
user unit (`orca-rs.service`). The stock install (`orca-serve.service`,
`~/.config/orca`, ports 6768/6769, the stock `orca` wrapper) is never edited by
anything in this folder.

## Install

```sh
cargo build --release -p orca-rs -p orca-ptyd   # or let install.sh build
packaging/install.sh                            # ~/.local + ~/.config/systemd/user
```

`install.sh` writes only:

| File | Purpose |
|---|---|
| `<prefix>/bin/orca-rs` | the runtime |
| `<prefix>/bin/orca-ptyd` | the PTY daemon |
| `<unit-dir>/orca-rs.service` | rendered from `packaging/systemd/orca-rs.service` |
| `~/.config/orca-rs/config.toml` | default config, **only if absent** |
| `<prefix>/share/orca-rs/install-manifest.txt` | what uninstall may remove |

### Owner steps (the script never runs systemctl)

```sh
systemctl --user daemon-reload
systemctl --user enable --now orca-rs
systemctl --user status orca-rs
```

Check it is healthy:

```sh
orca-rs devices list                      # talks to the runtime over its socket
journalctl --user -u orca-rs -f           # logs
orca status --json                        # after the cutover switch below
```

Options: `--prefix DIR`, `--unit-dir DIR`, `--binaries DIR` (copy a prebuilt
`orca-rs`/`orca-ptyd` pair), `--path DIRS` (the unit's `PATH`, which is where
agents are found), `--dry-run` (prints every action, writes nothing),
`--uninstall`.

`--dry-run` is safe and shows the rendered unit. Running `install.sh` again is
idempotent: binaries and the unit are replaced with the same content, and an
existing `~/.config/orca-rs/config.toml` is never overwritten.

`--unit-dir` and `<prefix>/bin` must not themselves be symlinks. Symlinked
parent directories are allowed, so a dotfile manager may point
`~/.config/systemd` at a checkout, but only when the fully resolved path is
outside `~/.config/orca`; a redirect into the stock folder is still refused.

### Upgrading

Settle or stop in-flight workers before replacing an older orca-rs. A Dispatch
created before the pane-key binding (schema migration 0007) stores no sender
pane key, so its `worker_done` can no longer be verified and is refused with
"dispatch … predates pane-key binding; settle or stop it from the coordinator".
Settling or stopping those workers first avoids one that can never report.

## Uninstall

```sh
packaging/install.sh --uninstall
```

It removes exactly the files its manifest lists, and removes the default
`config.toml` only while it is byte-identical to what install wrote. An edited
config is kept and reported. Directories are removed only when empty. If the
unit was enabled, run the printed `systemctl --user disable --now orca-rs`
yourself.

## Config

`~/.config/orca-rs/config.toml`; the unit runs
`orca-rs serve --data-dir %h/.config/orca-rs --config %h/.config/orca-rs/config.toml`.
Every key is optional. The stock server's `--bind`, `--port` and
`--pairing-address` are expressed in the `[websocket]` section, not as unit
flags:

```toml
[websocket]
bind = "127.0.0.1"          # --bind; loopback by default
port = 6770                 # --port; stock keeps 6768/6769
refuse_public = true        # default: public source addresses are refused (D6)
# advertise = "runtime.example"   # --pairing-address published in the link

[server]
ptyd_systemd_scope = true   # the packaged unit: see "PTY daemon" below

[logging]
level = "info"
wire_trace = false          # opt-in wire capture; ORCA_RS_WIRE_TRACE=1 overrides
```

`advertise` must be an IP literal or hostname, never a URL or a wildcard.
Omitting it publishes the loopback address. Leaving out `[websocket]` disables
the WebSocket/E2EE transport entirely (the unix socket always works).

## Pairing

```sh
orca-rs pair --scope runtime                # prints a QR/link for another machine
orca-rs pair --scope runtime --address 192.0.2.10
orca-rs devices list
orca-rs devices revoke <device-id>
```

Pairing is runtime scope only (D5); the link grants access to this runtime and
is as sensitive as a password.

## Logs

```sh
journalctl --user -u orca-rs -n 200 --no-pager
journalctl --user -u orca-rs -f
```

The PTY daemon writes `~/.config/orca-rs/orca-ptyd.log` (0600); the runtime
logs to the journal. Agent hook traffic is loopback-only.

### Tracing a remote client ("Add server" fails)

The runtime can log one metadata line per WebSocket event, so a capture from
the LXC shows exactly what a desktop or mobile client asked for. It is **off by
default**; turn it on for one attempt and turn it off afterwards:

```sh
# Either edit ~/.config/orca-rs/config.toml and set, under [logging]:
#   wire_trace = true
# or override for the restart without editing the file:
systemctl --user set-environment ORCA_RS_WIRE_TRACE=1
systemctl --user restart orca-rs
journalctl --user -u orca-rs -f          # reproduce "Add server" now
systemctl --user unset-environment ORCA_RS_WIRE_TRACE
systemctl --user restart orca-rs
```

Each line carries a `conn=<id>` and `key=value` fields. The `event=` values
are: `accept` (peer IP and source class: loopback, LAN or tailscale),
`stage` (each handshake stage and its outcome), `hello`/`e2ee` (message type and
byte size), `request` (method, request id, and **params key names only**),
`response` (`ok`, or the error code, and elapsed ms), `subscription`
(`opened`/`closed`), `frame` (`dir`, kind, bytes), and `close`/`session_end`
(close code, reason, which side closed, time since accept, and frame counters).
An unknown method appears as `event=unsupported method=…`, which is the fastest
way to see what the client still needs.

The trace never logs tokens, tickets, keys, device secrets, nonces, param or
result values, or terminal content; a test with known secret strings pins
that. If a capture is needed for a bug report, the lines are safe to share —
but still read them before posting.

## The PTY daemon survives `systemctl --user restart orca-rs`

Two things, and they cover different failures:

1. **`server.ptyd_systemd_scope = true`** makes the runtime launch `orca-ptyd`
   with `systemd-run --user --scope`, so the daemon is in its own transient
   scope unit, *outside* `orca-rs.service`'s cgroup. The unit's stop job cannot
   reach it, so every agent PTY it owns stays alive across `stop` and
   `restart`. This is the mechanism that guarantees survival.
2. **`KillMode=process`** in the unit means the stop job signals only the main
   process, not every process in the cgroup. That is belt-and-braces for a
   daemon that was spawned some other way (for example before the config was
   set), and it matches the stock unit.

Verify by hand (owner, on a real install, after `cutover --enable`, so `orca`
talks to orca-rs and not to the stock runtime):

```sh
orca terminal create --title survives --json     # note the handle
orca terminal send --terminal <handle> --text 'sleep 300; echo STILL-ALIVE' --enter
systemctl --user restart orca-rs
orca terminal read --terminal <handle> --json    # still attached, STILL-ALIVE later
ps -o pid,cgroup -p "$(pgrep -f "orca-ptyd --data-dir $HOME/.config/orca-rs")"
# cgroup shows .../run-*.scope, not .../orca-rs.service
```

Without the cutover, prefix each `orca` call with
`ORCA_USER_DATA_PATH="$HOME/.config/orca-rs"` instead. The `pgrep` pattern is
anchored on this runtime's data directory: a bare `--data-dir` can match several
daemons and then `ps -p` fails.

## Benchmark (TC-14)

```sh
packaging/bench/bench.sh                      # writes docs/bench/<date>-<host>.{md,json}
packaging/bench/bench.sh --quick              # short run, for tests
packaging/bench/bench.sh --compare-orcad      # opt-in, read-only orcad column
packaging/bench/bench.sh --duration 1200 --calls 500 --settle 15
```

It refuses to overwrite an existing `<date>-<host>` result file, `.md` or
`.json`; move it first or pick another `--out-dir`. It measures idle RSS of
`orca-rs serve` + `orca-ptyd`, startup to a working `status.get`, `status.get`
p50/p95, `terminal.read` p50/p95 over a 20k-line scrollback, and RSS with 10 fake
agents held for `--duration` seconds. The raw unix-socket client is Python, not
the Node CLI, so Node startup is not measured. Every timed call opens its own
connection, sends one frame and reads the reply, exactly as the stock CLI does
per invocation, and both columns use that one definition. Every run uses a temp
data folder and is removed afterwards; Ctrl-C, SIGTERM and SIGHUP all run the
same cleanup, and `bench.sh` passes those signals on to the client, so an
interrupted run leaves no process or temp dir. The fake agents never touch a
model.

`--compare-orcad` is read-only: it sums `VmRSS` from the existing orcad
processes' `/proc/<pid>/status` and times `status.get` on orcad's **existing**
unix socket using the endpoint and token from `~/.config/orca/orca-runtime.json`,
exactly the read the stock CLI does. It never starts, stops or writes anything,
and startup/agent numbers stay orca-rs only. Process command lines are not
recorded, only a role label and the RSS, because orcad's command line carries the
pairing address and IPs. Without the flag, no live Orca process or file is
touched.

## Cutover switch (D7, off by default)

Making the stock `orca` CLI talk to orca-rs is an explicit, reversible switch:

```sh
orca-rs cutover --status
orca-rs cutover --enable
orca-rs cutover --enable --dry-run          # print, write nothing
orca-rs cutover --disable
```

`--enable` reads the installed wrapper at `~/.config/orca/cli/bin/orca`
read-only to learn the Node and CLI bundle paths, then writes
`~/.config/orca-rs/cutover/bin/orca` (a shim that runs that same bundle with
`ORCA_USER_DATA_PATH=~/.config/orca-rs`) and a marker at
`~/.config/orca-rs/cutover/state.json`. It prints the exact line to put first
in your shell rc:

```sh
export PATH="$HOME/.config/orca-rs/cutover/bin:$PATH"
```

The stock CLI bundle is unchanged; only the data path differs. Because
`~/.config/orca/cli/bin` comes first on this host's `PATH`, the shim has to be
put first explicitly — `~/.local/bin` would lose.

Verify:

```sh
orca status --json      # runtimeId matches ~/.config/orca-rs/orca-runtime.json
```

`--status` reports whether the shim and marker exist and whether the shim dir
is first on `PATH`, and warns when the recorded Node binary or CLI bundle is
gone. `--disable` removes the marker, and removes the shim only when it carries
the generated-by header and the marker records that path; a directory is removed
only when the marker says `--enable` created it and it is empty. Anything else is
left alone with a warning, and the stock install is never touched. `--enable`
and `--disable` and `--status` all refuse a shim directory inside
`~/.config/orca`. Neither command edits `~/.config/orca`, `orca-serve.service` or
any shell rc file. `--shim-dir` overrides the shim location. Re-run `--enable`
after a stock Orca upgrade that moves the Node or CLI bundle path.

## Side-by-side guarantees

- Data folder `~/.config/orca-rs`; `~/.config/orca` is never read or written by
  the runtime, `install.sh`, the benchmark, or the cutover switch (the switch
  only *reads* the stock wrapper and the benchmark only reads the stock runtime
  file when `--compare-orcad` is passed).
- Port 6770 by default; 6768/6769 are stock's.
- A separate user unit, `orca-rs.service`; `orca-serve.service` is never
  touched.
- `refuse_public = true` stays the default.
- Uninstall and cutover `--disable` are local and reversible; nothing is
  installed system-wide and no root is used.
