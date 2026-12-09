# orca-ptyd

The PTY daemon for the orca-rs runtime. It is a separate, long-lived process
that owns agent PTYs, so sessions survive a runtime restart or crash. The
runtime talks to it over a private unix socket; this protocol is ours and does
not match Orca's `daemon-v62` (SPEC D3).

## Files in the data directory

| File | Mode | Purpose |
|---|---|---|
| `orca-ptyd.sock` | 0600 in a 0700 dir | unix socket |
| `orca-ptyd.token` | 0600 | client token, compared in constant time |
| `orca-ptyd.log` | 0600 | detached daemon stdout/stderr |

## Protocol

Newline-delimited JSON. A request is

```json
{"id": 1, "method": "create", "params": {"argv": ["bash"], "cols": 80, "rows": 24}}
```

and a reply echoes the id with either `result` or `error`
(`{"code": "...", "message": "..."}`). The first request on every connection is
`hello`:

```json
{"id": 1, "method": "hello", "params": {"version": 1, "token": "<token>"}}
```

PTY bytes are base64 in `data`. Methods:

| Method | Params | Result |
|---|---|---|
| `hello` | `version`, `token` | `{version, pid}` |
| `create` | `argv`, optional `cwd`, `env`, `env_clear`, `cols`, `rows`, `scrollback_bytes` | `{pty_id, pid}` |
| `attach` | `pty_id` | `{pty_id, snapshot, cursor, cols, rows, exited, exit_status}` then output events |
| `detach` | `pty_id` | `{ok: true}` |
| `write` | `pty_id`, base64 `data` | `{ok: true}` |
| `resize` | `pty_id`, `cols`, `rows` | `{ok: true}` |
| `signal` | `pty_id`, `signal` (number) | `{ok: true}` |
| `kill` | `pty_id` | `{ok: true}` (SIGKILL; record kept) |
| `reap` | `pty_id` | `{ok: true}` (kill if needed, drop the record) |
| `list` | — | `{ptys: [{pty_id, pid, cols, rows, exited, exit_status}]}` |
| `snapshot` | `pty_id` | `{pty_id, data, cursor, exited, exit_status}` |

Events pushed on the same socket:

```json
{"event": "output", "pty_id": "p-…", "offset": 1024, "data": "<base64>"}
{"event": "exit", "pty_id": "p-…", "status": {"code": 0, "signal": null, "success": true}}
```

`offset` is the chunk's byte position in the PTY's lifetime; `cursor` is the end
of a snapshot, so a reattaching client can skip chunks it already rendered.

A PTY keeps its scrollback (default 1 MiB, configurable up to 16 MiB) and exit
status after the child exits, until it is reaped.

## Launching

`orca_ptyd::client::Client::connect_or_spawn(data_dir)` attaches when a daemon
answers `hello`; otherwise it launches one detached (`setsid`, stdio to the log
file, not a child that dies with the runtime).

`ConnectOptions::systemd_scope` launches through `systemd-run --user --scope`
instead, so a `KillMode`-driven runtime restart does not take the daemon down.
It is **off by default** and the test suite never uses it; OR-10 wires the unit.
Optional systemd-slice resource limits are not implemented.

## CLI

```
orca-ptyd [--data-dir DIR] [--socket PATH] [--scrollback BYTES]
```

The daemon runs in the foreground; it is `spawn` that detaches it. It refuses to
start when another daemon is already listening on the same socket, and removes a
stale socket file when the previous daemon died.
