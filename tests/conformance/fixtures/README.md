# Protocol fixtures

Each Phase-1 RPC method has one or two files here:

```
<family>/<method>.request.json     the request the stock Orca CLI 1.4.279 sends
<family>/<method>.response.json    the canned answer the stub serves (when the
                                   CLI needs one to get past the call)
```

`family` is the method prefix, so `orchestration.workerList` lives under
`orchestration/`.

## `cases.json`

The manifest is the single source of truth for both `capture` and the tests.
One entry per Phase-1 method:

| Key | Used by | Meaning |
|---|---|---|
| `method` | both | the RPC method under test; must also be in `PHASE1_METHODS` |
| `argv` | both | CLI arguments; `{data}` is replaced with the harness data dir |
| `env` | both | extra env vars for this case only (capture-only cases) |
| `overrides` | both | method → `{"result": …}` / `{"error": …}` layered on the fixture responses |
| `drop_capabilities` | both | capabilities removed from `status.get` for this case |
| `exit` | test | expected CLI exit code (default 0) |
| `source` | both | `cli` (default) or `synthesised` |
| `request` | capture + test | the hand-written frame for synthesised cases |
| `note` | humans | why the case is special |

Cases are independent: every one gets a fresh temp data dir and stub, so they
run on a small thread pool. The stock CLI is a Node process per case, so the
pool is deliberately small (`WORKERS = 4`).

## How they were captured

`cargo run -p orca-conformance --bin capture` starts the scripted stub in a
throwaway `/tmp` directory, points `ORCA_USER_DATA_PATH` at it, and runs the CLI
case listed in `../cases.json`. Only the **target** request of each case is
written here — earlier requests in a chain (`worktree.list`, `status.get`,
`terminal.resolveActive`, …) are replayed, not stored.

Nothing in the capture path touches `~/.config/orca`. The `orca` wrapper on
`PATH` is never used: the harness invokes
`/opt/orca-server/orcad/out/cli/index.js` directly through the bundled Node
(`ORCA_RS_CLI_NODE` / `ORCA_RS_CLI_JS` override both paths) with an empty
environment.

## Normalisation

The fixtures must be identical on the machine that captured them and on any
machine that replays them, so `Normaliser` replaces volatile values:

| Value | Placeholder |
|---|---|
| request `id` (a random UUID) | `<id>` |
| any UUID inside a string | `<uuid>` |
| durable operation id `<13-digit ms>-<32 hex>` | `<operationId>` |
| ISO-8601 timestamp or 13-digit epoch millis | `<timestamp>` |
| the harness `ORCA_USER_DATA_PATH` (also the CLI cwd) | `<data>` |

`authToken` is removed entirely: it is a per-runtime secret and the stub mints a
fresh one each run.

Responses use `$DATA` for the runtime data directory (the stub substitutes it
when it answers). That keeps the fixture portable while still giving the CLI a
worktree path that matches its cwd and resolves `--worktree current`.

## Synthesised fixtures

Five methods are registered by the Orca runtime but have no reachable path in
the 1.4.279 CLI. Their `request.json` is written by hand from the server's
method contract, and `cases.json` marks them `"source": "synthesised"` with a
note explaining why. They are:

- `worktree.resolveCallerParent` — only for cross-machine worker nesting.
- `orchestration.workerKeepOpen` — `worker-keep-open` maps to
  `orchestration.workerRetain`; nothing calls `workerKeepOpen`.
- `orchestration.runStop` — no CLI command.
- `orchestration.callerShow` / `orchestration.partyLocation` — only from inside
  an Orca agent session (`ORCA_AGENT_SESSION_ID`).

## Replaying

`cargo test -p orca-conformance` loads every `.response.json` into the stub
script, then for each CLI case runs the command and asserts the target request
matches the fixture byte-for-byte after normalisation. To point the same tests
at a real runtime (OR-02 and later), use `Harness::spawn_runtime` instead of
`spawn_stub`.

`Harness::spawn_runtime` runs an arbitrary `Command` with the same cleared
environment and temp `ORCA_USER_DATA_PATH`, waits for `orca-runtime.json`, and
probes the socket before returning. `Harness::raw_request` exchanges a frame
directly, which is how TC-02 talks to the socket without the CLI.

## What the stub reproduces

- `parseAndAuth` order and messages (`Invalid JSON request`, `Missing request
  id`, `Missing RPC method`, `Missing auth token`, `Invalid auth token`).
- `_meta.runtimeId` on success *and* error frames.
- Response fixtures with `$DATA` substituted for the live temp dir.

Two deliberate choices:

- It **closes** the socket after an `unauthorized` reply. orcad keeps it open;
  TC-02 requires the runtime to close, so the stub models the target behaviour.
- It serves `{}` for methods with no fixture, so a missing response is obvious
  from a CLI shape error rather than a hang.
