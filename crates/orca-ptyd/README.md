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
| `orca-ptyd.lock` | 0600 | `flock` held by the running daemon |
| `orca-ptyd.log` | 0600 | detached daemon stdout/stderr |

## Frame size caps

Frames are newline-delimited, but a line never grows without bound:

| Reader | Cap | Why |
|---|---|---|
| daemon, before `hello` | 64 KiB | unauthenticated peers have nothing big to send |
| daemon, after `hello` | 4 MiB | `write` carries base64 PTY input (~3 MiB per write) |
| client | 16 MiB scrollback base64-expanded + 64 KiB | a `snapshot` of the largest allowed scrollback |

The client's cap is `MAX_DAEMON_FRAME_BYTES` (`MAX_SCROLLBACK_BYTES / 3 * 4 +
64 KiB`, about 22 MiB): base64 turns the 16 MiB scrollback limit into ~21.3 MiB,
so the cap must be generous enough to carry the largest legal snapshot in one
line, and no larger, so a buggy daemon cannot make the runtime buffer more.

A reader that hits its cap stops buffering. The daemon answers `bad_request`
when it can and closes the connection; the daemon itself keeps serving other
clients. The client drops a connection that sends an oversized frame, failing
outstanding requests.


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
| `shutdown` | — | `{ok: true}` (ends every PTY, then exits like SIGTERM) |

Events pushed on the same socket:

```json
{"event": "output", "pty_id": "p-…", "offset": 1024, "data": "<base64>"}
{"event": "exit", "pty_id": "p-…", "status": {"code": 0, "signal": null, "success": true}}
{"event": "gap", "pty_id": "p-…", "skipped": 12, "cursor": 8192}
```

`offset` is the chunk's byte position in the PTY's lifetime; `cursor` is the end
of a snapshot, so a reattaching client can skip chunks it already rendered.

### Lag semantics

A connection may hold at most 256 queued frames. When a client stops reading:

- output events are no longer buffered without bound; the daemon drops that
  PTY's subscription for the connection and logs it, and once the queue drains
  it sends one `gap` event (`skipped: 0`) so the client knows to re-attach;
- if the daemon's own broadcast ring overflows, it emits a `gap` event carrying
  the number of dropped chunks;
- the client library also reports its own lag as `gap` and, independently,
  compares each chunk's `offset` with what it has already delivered, so a
  discontinuity that skips bytes is never silently ignored.

`gap.cursor` is the PTY byte offset the consumer should treat as the end of the
data it has rendered. Missing bytes cannot be replayed from the event stream: a
client that needs them takes a fresh `snapshot` or `attach` and resumes from its
`cursor`. Dropping a client connection closes its subscriptions, which the
client library sees as the stream ending (`None` from `PtyOutput::next`).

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

The daemon runs in the foreground; it is `spawn` that detaches it. On start it
takes `flock(LOCK_EX | LOCK_NB)` on `<data-dir>/orca-ptyd.lock` **before** it
touches the token file or the socket, and holds it for its lifetime: a second
daemon on the same data directory exits non-zero with "already running" instead
of racing the first one for the socket. Only the lock holder removes a stale
socket file left by a crashed daemon, and only it creates the token.

`create` writes PTY input without blocking a tokio worker: the master is
`O_NONBLOCK`, the daemon runs the write on the blocking pool, and a write that
the child does not consume within 5 s fails back to the client as an error.

