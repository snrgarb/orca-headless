# Phase 1 protocol: capability matrix and method reference

What the stock **Orca CLI 1.4.279** expects from a runtime, captured by running it
against a scripted stub and recording every frame it sends.

- **Wire contract summary:** `docs/research/phase1-protocol-notes.md`
- **Full command schema:** `docs/research/orca-1.4.279-agent-context.json`
- **Golden request fixtures:** `tests/conformance/fixtures/` (`README.md` there
  explains normalisation)
- **Capability strings:** [`capabilities.md`](./capabilities.md)
- **Harness:** `tests/conformance` (`Harness`, `StubRuntime`, `capture` binary)

Everything below was observed, not inferred, except where a row says otherwise.
The capture never touches `~/.config/orca`: it invokes
`/opt/orca-server/orcad/out/cli/index.js` directly with an empty environment and a
temp `ORCA_USER_DATA_PATH`.

---

## 1. Transport and discovery

| Item | Value |
|---|---|
| Discovery file | `$ORCA_USER_DATA_PATH/orca-runtime.json` |
| Socket | unix stream, path from the runtime file |
| Framing | NDJSON: one JSON object per line, both directions |
| Connection use | the CLI opens one connection, sends one request, reads one reply, closes |

`orca-runtime.json`:

```json
{
  "runtimeId": "rt-conformance-0001",
  "pid": 4242,
  "transports": [{ "kind": "unix", "endpoint": "/tmp/orca-rs-xxxx/s.sock" }],
  "authToken": "tok-conformance-0001",
  "startedAt": "2026-01-01T00:00:00.000Z"
}
```

Request:

```json
{ "id": "<uuid>", "authToken": "<token>", "method": "worktree.list", "params": { "limit": 10000 } }
```

`params` is **omitted** when a method has none (`status.get`,
`terminalDaemon.severedStatus`, …), not sent as `null`.

Reply, success:

```json
{ "id": "<uuid>", "ok": true, "result": { … }, "_meta": { "runtimeId": "rt-…" } }
```

Reply, failure:

```json
{ "id": "<uuid>", "ok": false, "error": { "code": "…", "message": "…", "data": { … } }, "_meta": { "runtimeId": "rt-…" } }
```

`_meta.runtimeId` is present on **every** frame, including refused credentials.

### Extra top-level request fields

Some methods carry fields beside `id`/`authToken`/`method`/`params`:

| Field | Methods | Meaning |
|---|---|---|
| `orchestrationContractVersion` | all 29 contract orchestration methods | always `1` |
| `compatibilityInvocationId` | same 29 | a fresh UUID per CLI invocation |
| `orchestrationRequestId` | 18 orchestration mutations **plus `terminal.send`** | idempotency key for a mutating request |

Read-only orchestration methods (`workerList`, `taskList`, `runCurrent`, …) send
the first two but not `orchestrationRequestId`. `terminal.send` is the only
non-orchestration method that carries one.

### Socket permissions

orcad's privacy check only enforces `0700` on socket paths under
`/tmp/.orca-daemon-<uid>/`; other short `/tmp` paths pass. The harness still
creates its directory with `0700` and keeps the socket path short (the unix
socket limit is ~107 bytes).

---

## 2. Handshake: `status.get`

`status.get` takes no params and is the first call of nearly every command; the
CLI uses it as the capability and health probe.

Result fields the CLI reads:

| Field | Required | Value / effect |
|---|---|---|
| `runtimeId` | yes | must equal `orca-runtime.json`'s `runtimeId` (TC-01) |
| `graphStatus` | yes | `"ready"`; anything else is reported as a degraded graph |
| `capabilities` | yes | array of capability strings; drives every feature gate below |
| `runtimeProtocolVersion` | yes | `3` in 1.4.279 |
| `minCompatibleRuntimeClientVersion` | yes | `2` |
| `appVersion` | no | shown by `orca status`; use `"1.4.279"` |
| `machineName` | no | shown by `orca status` |

Protocol compatibility numbers, as compiled into 1.4.279:

| Side | Constant | Value |
|---|---|---|
| CLI | `clientProtocolVersion` | 3 |
| CLI | `minCompatibleServerProtocolVersion` | 2 |
| Runtime | `runtimeProtocolVersion` | 3 |
| Runtime | `minCompatibleRuntimeClientVersion` | 2 |

Blocked combinations raise `incompatible_runtime`. The check runs on the
**paired/WebSocket** path (`noteVerifiedStatus`); a local unix transport ignores
it, so a stub that only serves the local socket can advertise version 2 and still
work. orca-rs should advertise 3 anyway.

`orca status --json` against the stub:

```json
{
  "id": "local-status",
  "ok": true,
  "result": {
    "target": { "kind": "local" },
    "app": { "running": true, "pid": 1467650 },
    "runtime": {
      "state": "ready",
      "reachable": true,
      "connectionState": "connected",
      "runtimeId": "rt-probe-1",
      "appVersion": "1.4.279",
      "capabilities": ["agent.launch.v2", "…"]
    },
    "graph": { "state": "ready" }
  },
  "_meta": { "runtimeId": "rt-probe-1" }
}
```

`result.runtime.capabilities` is the runtime's array verbatim: TC-01 asserts the
CLI reports exactly what was advertised.

---

## 3. Authentication

`parseAndAuth` in orcad validates in this order. The stub reproduces it exactly
so CLI error handling behaves the same.

| # | Condition | `error.code` | `error.message` | Keep connection? |
|---|---|---|---|---|
| 1 | body is not JSON | `bad_request` | `Invalid JSON request` | yes |
| 2 | `id` missing or empty | `bad_request` | `Missing request id` | yes |
| 3 | `method` missing or empty | `bad_request` | `Missing RPC method` | yes |
| 4 | `authToken` missing or empty | `unauthorized` | `Missing auth token` | **no** |
| 5 | `authToken` wrong | `unauthorized` | `Invalid auth token` | **no** |

Frame 1–2 reply with `id: "unknown"`. The error frame still carries
`_meta.runtimeId`.

**Divergence to implement:** stock orcad replies to a bad token and keeps the
socket open; the CLI then closes it. TC-02 requires the *runtime* to close, so
orca-rs must drop the connection after sending the `unauthorized` frame. The
harness stub does this deliberately (it is the only place the stub is stricter
than orcad) and TC-02 asserts it.

Every CLI child in the harness runs with `env_clear()` plus only `PATH`, `HOME`,
`ORCA_USER_DATA_PATH`, `XDG_CONFIG_HOME`, `XDG_RUNTIME_DIR`, so no inherited
`ORCA_*` variable can redirect it at the live runtime.

---

## 4. Error codes

### 4.1 Runtime error codes the CLI reacts to

| `error.code` | CLI behaviour |
|---|---|
| `method_not_found` | treated as "feature absent": e.g. `folderWorkspace.list` → empty list, `preflight.installedAgents` → `preflight.detectAgents`, `ssh.listTargetSummaries` → `ssh.listTargets` |
| `selector_not_found` | selector lookups fall back to the caller's context |
| `invalid_argument` | printed as-is, exit 1 |
| `invalid_runtime_response` | CLI validates result shapes with zod and raises this itself when they do not match |
| `unauthorized` | printed as-is, exit 1 |
| `request_too_large` | >64 MiB frames (orcad's limit) |
| `internal_error` | dispatcher failure |
| `runtime_busy` | long-poll capacity (orcad ≥ 3 concurrent long polls) |

Anything else is surfaced with its own code and `message`, exit 1.

### 4.2 CLI-origin error codes

Errors raised inside the CLI never reach the socket. They print an envelope
without `_meta` (some include `"id": "local"`) plus a one-line
`error: <code>: <message>` on stderr, and exit 1:

```json
{"ok":false,"error":{"code":"orchestration_migration_required","message":"…","data":{"reason":"runtime_capability_missing","requiredContractVersion":1,"effectsApplied":false,"guide":{…},"nextCommandArgs":["skills","get","orchestration","--full"],"nextSteps":[…]}}}
```

All 40 codes present in the 1.4.279 bundle, with the number of throw sites (grep
`new h("<code>",` in `out/cli/index.js`):

```text
  3  agent_session_operation_unknown
  1  app_not_found
  2  authentication_required
  1  client_mail_unsupported
  3  cloud_lacks_direct_files
  1  desktop_activation_blocked
 41  incompatible_runtime
  1  internal
243  invalid_argument
  4  invalid_environment
  4  invalid_runtime_response
  1  jira_issue_unavailable
  1  linear_invalid_url
  2  linear_invalid_workspace
  1  linear_invalid_write_id
  1  linear_issue_required
  2  managed_server_in_progress
  1  mcp_server_off
  3  orchestration_migration_required
  1  peek_wait_unsupported
  5  runtime_error
  1  runtime_open_failed
  1  runtime_open_timeout
  2  runtime_serve_failed
  1  runtime_source_mismatch
  1  runtime_source_unverifiable
  2  runtime_timeout
  9  runtime_unavailable
  1  runtime_unsupported
  1  server_mail_unsupported
  1  session_tool_caller_ended
  1  session_tool_caller_missing
  1  sign_in_interrupted
  1  unauthorized
  1  unavailable
  1  unsupported_capability
  2  unsupported_platform
  1  unsupported_runtime
  1  update_required
  1  worktree_host_unresolved
```

### 4.3 Exit codes and output

| Situation | stdout | exit |
|---|---|---|
| success | `{id, ok:true, result, _meta}` | 0 |
| runtime `ok:false` | `{id, ok:false, error, _meta}` | 1 |
| CLI-local failure | `{ok:false, error:{…}}` (sometimes `id:"local"`) | 1 |
| non-`--json` | human text | 0/1 |

The CLI prints pretty JSON (2-space indent) even in `--json` mode; the harness
parses from the first `{`.

---

## 5. Capability gates

`capabilities` is the CLI's feature switchboard. This table covers every gate
that Phase-1 commands hit. "Missing" is what the CLI does when the string is
absent.

| Capability | Gates | Effect when present | When missing |
|---|---|---|---|
| `agent.launch.v2` | `agent launch` | launch allowed at all | `incompatible_runtime`: "This Orca host cannot start agents from the CLI…" |
| `agent.launch.local-presentation.v1` | `agent launch` | adds `presentation: "background"` | same `incompatible_runtime` |
| `agent.launch.prompt-carry.v1` | `agent launch --prompt` | prompt is carried in `agent.launch` | `incompatible_runtime` (prompt cannot be carried) |
| `agent.launch.replay-required.v1` | `agent launch` | **every** launch becomes `agent.launchReplay` with an `operationId`, so retries are safe | plain `agent.launch` |
| `agent.launch.surface.v1` | `agent launch --surface` | adds surface options | `incompatible_runtime` |
| `terminal.create-shell-selection.v1` | `terminal create --shell` | adds `shell: "<name>"` to params | `incompatible_runtime`, no request sent |
| `terminal.split-retry.v1` | `terminal split --retry-split <id>` | adds `retrySplit: "<operationId>"` | `incompatible_runtime`, no request sent |
| `terminal.prompt-delivery.v1` | `terminal send` **result** | reply must be `{send:{accepted:true,prompt:{…durable receipt…}}}` | a bare `{ok:true}` is accepted |
| `terminal.program-status.v1` | terminal status | parses OSC 7501 program-status reports from PTY output | status stays unknown |
| `orchestration.contract.v1` | mutating orchestration methods | contract envelope accepted | `orchestration_migration_required`, exit 1, nothing applied |
| `orchestration.ask-returns-at-once.v1` | `orchestration ask` | ask returns immediately with an answer | legacy long-poll/ack mode |
| `orchestration.worker-launch-preferences.v1` | `worker-start --model/--effort` | overrides forwarded | `incompatible_runtime`: "…does not support worker model or effort overrides" |
| `orchestration.client-agent-asks.v1` | ask an agent on a paired computer | allowed | `client_mail_unsupported` |
| `orchestration.replay-only-retry.v1` | retry paths | retries must replay | legacy retry |
| `worktree.remove-branch-policy.v1` | `worktree rm --delete-branch` | should add `deleteBranch` | warns and keeps the old policy |

Notes from the captures:

Three P1 strings are declared but never consulted as a boolean gate by the CLI:
`orchestration.peer-mail.v1`, `orchestration.retained-run-bindings.v1` and
`orchestration.worker-start-implicit-run.v1`. They describe runtime behaviour
(mail delivery, run bindings, implicit run creation), so orca-rs should implement
what they promise, but a missing string cannot be detected from the CLI alone.

- **The orchestration contract check only runs on mutations.** `run-current`,
  `run-list`, `task-list` and friends still work without
  `orchestration.contract.v1`; `task-create` fails immediately.
- **`worktree rm --delete-branch` never sends `deleteBranch` in 1.4.279.** The
  flag is read (`e.get("delete-branch")===!0`) and then destructured out of the
  params before `worktree.rm` is called, so the capability makes no observable
  difference. Captured in `worktree/worktree.rm.request.json`; treated as a CLI
  quirk, not a protocol requirement.
- Allowed `--shell` values are fixed: `bash`, `bash.exe`, `cmd`, `cmd.exe`,
  `git-bash`, `powershell`, `powershell.exe`, `pwsh`, `pwsh.exe`, `wsl`,
  `wsl.exe`. Anything else is an `invalid_argument` before any RPC.

This build registers the whole `terminal.*` family and both
`terminalDaemon.*` methods. It advertises exactly three optional strings, all
for the Phase-1 agent family in terminal mode:

- `agent.launch.v2` — `agent launch` works end to end.
- `agent.launch.local-presentation.v1` — a launch is `background` (or the
  caller's `focus`) on this host.
- `agent.launch.replay-required.v1` — every CLI launch goes through
  `agent.launchReplay` with an `operationId`; replaying the same id returns the
  stored session and starts nothing.

`agent.launch.prompt-carry.v1` and `agent.launch.surface.v1` stay absent: the
CLI then refuses `--prompt`/`--surface` before sending anything. The terminal
family still advertises **no** optional string: `--shell` is refused before a
request is sent by the missing `terminal.create-shell-selection.v1`;
`terminal.send` answers `{send:{accepted:true,…}}` without a receipt, and the
CLI synthesises its `old-host` receipt; split/focus stay `method_not_found`,
with no `terminal.split-retry.v1`. A name only appears here once the
corresponding behaviour is implemented and tested.

The CLI bundle knows 124 dotted `.vN` strings; orcad declares 430. The CLI set is
a strict subset, so the 306 server-only names never appear in a CLI gate. See
[`capabilities.md`](./capabilities.md) for the full list.

---

## 6. Phase-1 method reference

One row per method (77 total). `params` is the exact JSON the CLI sent, after
normalisation (`<id>`, `<data>`, `<uuid>`, `<operationId>`, `<timestamp>`);
"result" is the top-level shape the harness serves and the CLI accepted. Fixture
files are `<family>/<method>.request.json` and `.response.json`.

| Method | CLI command | `params` | result (top level) | extra envelope fields |
|---|---|---|---|---|
| `agent.launch` | `agent launch --agent claude --json` | `{"agent": "claude", "launchSource": "cli", "presentation": "background", "target": {"kind": "existing", "worktree": "id:w1"}}` | `{outcome: {kind: "terminal", handle}, receipt: {detail}, worktreeId, agentSessionId}` | — |
| `agent.launchReplay` | `agent launch --agent claude --retry-launch 1704067200000-0123456789abcdef0123456789abcdef --json` | same as `agent.launch`, plus `operationId`; the id is required | same as `agent.launch`, plus `operationId` | — |
| `agent.list` | `agent list --json` | `{}` or `{worktreeId?, state?}` | `{agents: [{orcaSessionId, kind, agent, state, worktreeId, workspace, paneKey, title, lastAssistantMessage, updatedAt}], truncated, hostScope}` | — |
| `agent.read` | `agent read a1 --json` | `{"id": "a1", "limit"?: int}` | `{orcaSessionId, kind: "terminal", agent, source, entries: [{kind, role, text}], limited, state}` | — |
| `agent.show` | `agent show a1 --json` | `{"id": "a1"}` | `{orcaSessionId, kind, agent, places: [{…}]}` | — |
| `agentSession.rename` | `chat rename --session s1 --name n --json` | `{"name": "n", "sessionId": "s1"}` | `{applied: bool, name: string}` | — |
| `orchestration.approvalAnswer` | `orchestration deny --dispatch d1 --prompt p1 --reason r --json` | `{"decision": "deny", "dispatch": "d1", "prompt": "p1", "reason": "r"}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.ask` | `orchestration ask --question q --json` | `{"compatibilityCliCommand": "orca-ide", "question": "q", "wait": false}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.callerShow` | `—` | `—` | `_synthesised_` | — |
| `orchestration.check` | `orchestration check --terminal t1 --json` | `{"compatibilityCliCommand": "orca-ide", "terminal": "t1"}` | `{deliveries: [], messages: []}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.dispatch` | `orchestration dispatch --task tk1 --to t1 --json` | `{"devMode": false, "task": "tk1", "to": "t1"}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.dispatchShow` | `orchestration dispatch-show --task tk1 --json` | `{"devMode": false, "task": "tk1"}` | `{dispatch: {id: string}}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.gateCreate` | `orchestration gate-create --task tk1 --question q --json` | `{"question": "q", "task": "tk1"}` | `{gate: {id: string}}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.gateList` | `orchestration gate-list --json` | `{}` | `{count: int, gates: []}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.gateResolve` | `orchestration gate-resolve --id g1 --resolution r --json` | `{"id": "g1", "resolution": "r"}` | `{gate: {id: string}}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.inbox` | `orchestration inbox --terminal t1 --json` | `{"terminal": "t1"}` | `{messages: []}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.partyLocation` | `—` | `{"address": "agent_session:unknown"}` | `_synthesised_` | — |
| `orchestration.reply` | `orchestration reply --id m1 --body b --json` | `{"body": "b", "id": "m1"}` | `{message: {id: string}}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.requestShow` | `orchestration request-show --request req1 --json` | `{"request": "req1"}` | `{request: {id: string}}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.reset` | `orchestration reset --messages --json` | `{"messages": true}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.runCreate` | `orchestration run-create --objective obj --json` | `{"objective": "obj"}` | `{run: {id: string, objective: string}}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.runCurrent` | `orchestration run-current --json` | `{}` | `{run: {id: string, objective: string}}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.runList` | `orchestration run-list --json` | `{"limit": 10}` | `{nextCursor: null, runs: []}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.runShow` | `orchestration run-show --id run1 --json` | `{"id": "run1"}` | `{run: {id: string}}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.runStop` | `—` | `{"id": "run1"}` | `_synthesised_` | — |
| `orchestration.runUse` | `orchestration run-use --id run1 --json` | `{"id": "run1"}` | `{run: {id: string, objective: string}}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.send` | `orchestration send --subject s --body b --to t1 --json` | `{"body": "b", "devMode": false, "subject": "s", "to": "t1"}` | `{delivery: string, message: {id: string}, state: string}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.taskCreate` | `orchestration task-create --spec spec --json` | `{"spec": "spec"}` | `{task: {id: string, spec: string, status: string}}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.taskList` | `orchestration task-list --json` | `{}` | `{count: int, tasks: []}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.taskUpdate` | `orchestration task-update --id tk1 --status completed --json` | `{"id": "tk1", "status": "completed"}` | `{task: {id: string, status: string}}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.workerAbandon` | `orchestration worker-abandon --dispatch d1 --json` | `{"dispatch": "d1"}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.workerKeepOpen` | `—` | `{"dispatch": "d1"}` | `_synthesised_` | — |
| `orchestration.workerList` | `orchestration worker-list --json` | `{"paginate": true, "run": "run1"}` | `{workers: []}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.workerRead` | `orchestration worker-read --dispatch d1 --json` | `{"dispatch": "d1"}` | `{turns: []}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.workerRelease` | `orchestration worker-release --dispatch d1 --json` | `{"dispatch": "d1"}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.workerRetain` | `orchestration worker-keep-open --dispatch d1 --json` | `{"dispatch": "d1"}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.workerShow` | `orchestration worker-show --dispatch d1 --json` | `{"dispatch": "d1"}` | `{dispatch: {id: string, state: string, taskId: string}, worker: {stage: string, state: string}}` | compatibilityInvocationId,orchestrationContractVersion |
| `orchestration.workerStart` | `orchestration worker-start --spec s --worktree current --agent claude --json` | `{"agent": "claude", "devMode": false, "spec": "s", "worktree": "current"}` | `{dispatchId: string, state: string, taskId: string}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `orchestration.workerStop` | `orchestration worker-stop --dispatch d1 --json` | `{"dispatch": "d1"}` | `{}` | compatibilityInvocationId,orchestrationContractVersion,orchestrationRequestId |
| `preflight.detectAgents` | `agent installed --json` | `{}` | `[]` | — |
| `preflight.installedAgents` | `agent installed --json` | `{}` | `{agents: []}` | — |
| `repo.add` | `repo add --path {data} --json` | `{"path": "<data>"}` | `{repo: {id: string, kind: string, name: string, path: string}}` | — |
| `repo.list` | `repo list --json` | `—` | `{repos: [{…}]}` | — |
| `repo.searchRefs` | `repo search-refs --repo r1 --query foo --json` | `{"query": "foo", "repo": "r1"}` | `{refs: []}` | — |
| `repo.setBaseRef` | `repo set-base-ref --repo r1 --ref main --json` | `{"ref": "main", "repo": "r1"}` | `{}` | — |
| `repo.setHidden` | `repo hide --repo r1 --json` | `{"hidden": true, "repo": "r1"}` | `{repo: {id: string, kind: string, name: string, path: string}}` | — |
| `repo.show` | `repo show --repo r1 --json` | `{"repo": "r1"}` | `{repo: {id: string, kind: string, name: string, path: string}}` | — |
| `repo.update` | `repo set --repo r1 --browser-profile inherit --json` | `{"repo": "r1", "updates": {"browserProfileId": null}}` | `{repo: {id: string, kind: string, name: string, path: string}}` | — |
| `settings.getAgentLaunch` | `agent installed --json` | `—` | `{settings: {}}` | — |
| `status.get` | `status --json` | `—` | `{appVersion: string, capabilities: [string], graphStatus: string, machineName: string, minCompatibleRuntimeClientVersion: int, runtimeProtocolVersion: int}` | — |
| `terminal.close` | `terminal close --terminal t1 --json` | `{"terminal": "t1"}` | `{close: {closeMode: string, handle: string, ptyKilled: bool}}` | — |
| `terminal.closeAll` | `terminal close --worktree w1 --all --json` | `{"worktree": "w1"}` | `{closed: int}` | — |
| `terminal.create` | `terminal create --title x --json` | `{"focus": false, "title": "x", "worktree": "id:w1"}` | `{terminal: {handle: string}}` | — |
| `terminal.focus` | `terminal switch --terminal t1 --json` | `{"navigation": "host", "terminal": "t1"}` | `{focus: {handle: string, navigated: bool, tabId: string}}` | — |
| `terminal.list` | `terminal list --json` | `{"includeVisualLayouts": false}` | `{terminals: []}` | — |
| `terminal.read` | `terminal read --terminal t1 --json` | `{"terminal": "t1"}` | `{cursor: int, output: string}` | — |
| `terminal.rename` | `terminal rename --terminal t1 --title y --json` | `{"terminal": "t1", "title": "y"}` | `{terminal: {handle: string, title: string}}` | — |
| `terminal.resolveActive` | `orchestration run-current --json` | `{"requireUnambiguous": true, "worktree": "id:w1"}` | `{terminal: {handle: string}}` | — |
| `terminal.resolveIdentity` | `orchestration run-create --objective obj --json` | `{"terminal": "t1"}` | `{identity: {live: bool}}` | — |
| `terminal.resolvePane` | `orchestration run-create --objective obj --json` | `{"paneKey": "pk1"}` | `{terminal: {handle: string}}` | — |
| `terminal.send` | `terminal send --terminal t1 --text hi --enter --json` | `{"agentPrompt": true, "client": {"id": "orca-cli", "type": "desktop"}, "enter": true, "interrupt": false, "terminal": "t1", "text": "hi"}` | `{send: {accepted: bool, prompt: {…}}}` | orchestrationRequestId |
| `terminal.setPaneTitle` | `terminal set-pane-title --terminal t1 --title z --json` | `{"terminal": "t1", "title": "z"}` | `{terminal: {handle: string, paneTitle: string}}` | — |
| `terminal.show` | `terminal show --terminal t1 --json` | `{"terminal": "t1"}` | `{terminal: {handle: string}}` | — |
| `terminal.split` | `terminal split --terminal t1 --json` | `{"terminal": "t1"}` | `{terminal: {handle: string}}` | — |
| `terminal.stop` | `terminal stop --worktree w1 --json` | `{"worktree": "w1"}` | `{stopped: int}` | — |
| `terminal.wait` | `terminal wait --terminal t1 --for exit --timeout-ms 1000 --json` | `{"for": "exit"\|"tui-idle", "terminal": "t1", "timeoutMs": 1000, "quiescenceMs"?: int}` | `{wait: {condition: string, exitCode: int\|null, handle: string, satisfied: bool, status: string}}` | — |
| `terminalDaemon.restartSevered` | `terminal-daemon restart --yes --json` | `{}` | `{}` | — |
| `terminalDaemon.severedStatus` | `terminal-daemon status --json` | `—` | `{severed: null}` | — |
| `worktree.activate` | `worktree activate --worktree w1 --json` | `{"navigation": "host", "worktree": "w1"}` | `{worktree: {branch: string, hostId: string, id: string, name: string, path: string, repoId: string}}` | — |
| `worktree.create` | `worktree create --name t1 --repo r1 --json` | `{"activate": false, "cliProvenanceRequest": {}, "cwdParentWorktree": "id:w1", "displayName": "t1", "displayNameKind": "user", "name": "t1", "noParent": false, "repo": "r1", "runHooks": false}` | `{worktree: {branch: string, hostId: string, id: string, name: string, path: string, repoId: string}}` | — |
| `worktree.lineageList` | `worktree show --worktree w1 --json` | `—` | `{entries: [], installationId: string}` | — |
| `worktree.list` | `worktree list --json` | `{}` | `{totalCount: int, worktrees: [{…}]}` | — |
| `worktree.ps` | `worktree ps --json` | `{}` | `{installationId: string, totalCount: int, worktrees: [{…}]}` | — |
| `worktree.resolveCallerParent` | `—` | `{"cwdParentWorktree": null, "parentWorktree": "id:w1"}` | `_synthesised_` | — |
| `worktree.rm` | `worktree rm --worktree w1 --json` | `{"allowFailedArchiveHook": false, "allowUnverifiedPtyStop": false, "force": false, "hostId": "local", "runHooks": false, "waitForBackgroundRemoval": true, "worktree": "w1"}` | `{}` | — |
| `worktree.set` | `worktree set --worktree w1 --display-name hi --json` | `{"displayName": "hi", "noParent": false, "worktree": "w1"}` | `{worktree: {branch: string, hostId: string, id: string, name: string, path: string, repoId: string}}` | — |
| `worktree.show` | `worktree show --worktree w1 --json` | `{"matchFolderWorkspaces": true, "worktree": "w1"}` | `{worktree: {branch: string, hostId: string, id: string, name: string, path: string, repoId: string}}` | — |

Two shapes recur and are not repeated per row:

- **worktree** `{id, repoId, name, path, branch, hostId}`
- **repo** `{id, name, path, kind}`

---

## 7. Coverage notes

### Captured (72) vs synthesised (5)

Five methods are registered by the runtime but have no reachable path in the
1.4.279 CLI. Their requests are written by hand from the server contract and
marked `"source": "synthesised"` in `cases.json`, so the harness still checks
that the fixtures parse and cover the Phase-1 list:

| Method | Why |
|---|---|
| `worktree.resolveCallerParent` | only for cross-machine worker nesting |
| `orchestration.workerKeepOpen` | **not called by the CLI at all**; `worker-keep-open` maps to `orchestration.workerRetain`, and the string `workerKeepOpen` appears 0 times in the CLI bundle |
| `orchestration.runStop` | no CLI command |
| `orchestration.callerShow`, `orchestration.partyLocation` | require `ORCA_AGENT_SESSION_ID`, i.e. running inside an Orca agent |

### Cases that need a different runtime answer

| Method | Override | Reason |
|---|---|---|
| `worktree.lineageList` | `worktree.show` returns a `crossStoreLineage.parent` | only requested when a row has a cross-store parent; the CLI then exits 1 because the stub's rows do not describe a real remote installation (case sets `exit: 1`) |
| `terminalDaemon.restartSevered` | `severed.liveSessionCount = 0` | restart is refused while sessions are live |
| `preflight.detectAgents`, `settings.getAgentLaunch` | `preflight.installedAgents` → `method_not_found` | these are the fallbacks, only reached when the preferred probe is absent |
| `agent.launch` | withhold `agent.launch.replay-required.v1` | with that capability every launch goes through `agent.launchReplay` |
| `agent.launchReplay` | none | sends a fixed `--retry-launch <13-digit ms>-<32 hex>` |

### Capture-only environment

`terminal.resolveIdentity` and `terminal.resolvePane` are only called by
`orchestration run-create` when the caller is an agent terminal. The capture
cases set fake `ORCA_TERMINAL_HANDLE=t1` / `ORCA_PANE_KEY=pk1` and have
`terminal.resolveIdentity` answer `{identity:{live:false}}` so the CLI validates
the handle, falls back to the pane key, and still talks to the temp socket. These
variables are set **per case only**; the default environment stays cleared.

### Prerequisite chains are not fixtures

Most orchestration commands first call `worktree.list`, `folderWorkspace.list`
(answered `method_not_found` → treated as "no folder workspaces"),
`terminal.resolveActive` and `status.get`. Only the **target** request is stored;
the rest are canned responses in `fixtures/*/\*.response.json` and replayed by the
stub.

### OR-04 departures (terminal family)

| Area | This runtime | Why, and what the CLI sees |
|---|---|---|
| `terminal.create --shell` | `invalid_argument`, no shell selection | No `terminal.create-shell-selection.v1` is advertised, so the stock CLI refuses the flag itself; a raw caller gets a clear error instead of a silently different shell. The login `$SHELL`, else `/bin/sh`, is used. |
| `create.shell`/`focus`/`presentation`/`keepOpen`/`rendererBacked`/`activate` | accepted and ignored | Headless hosts have no panes, focus or presentation; the handle is the terminal. |
| `terminal.split`, `terminal.focus` | `method_not_found` | There are no panes to split or focus to move, and faking them would leave the CLI waiting on a UI that does not exist. |
| `terminal.send` receipt | `{send:{accepted:true,handle,bytesWritten}}`, no `prompt` | `terminal.prompt-delivery.v1` is not advertised; the CLI prints its own `old-host` warning and never retries a send on our word. |
| `terminal.wait --for tui-idle` | agent terminals wait on hook status; others on output quiescence | See the OR-06 departures below. `--for exit` is unchanged and still streams keepalives. |
| `terminal.read` cursors | the PTY's **byte** offset | The daemon's scrollback is a byte ring; deriving cursors from lines would repeat or skip bytes when the ring truncates. `oldestCursor`/`latestCursor` bound the retained range and `truncated` says the cursor fell off it. |
| `terminal.read --screen` | `source: "screen-unavailable"`, returns the stream tail | There is no terminal emulator, so a screen read is impossible; the result says so rather than pretending a screen was captured. |
| `ORCA_WORKSPACE_ID` | set to the worktree id | This model has repos and worktrees, not the desktop's workspaces; a CLI run inside the terminal resolves `current`/`active` from `ORCA_WORKTREE_ID` and the cwd. `ORCA_USER_DATA_PATH` always names this runtime's data dir, never the live one. |
| `terminal.stop` | kills each terminal's shell and marks the row `exited`, keeping scrollback | Stop means stop the process, not forget the terminal; `closeAll` deletes the records. A foreground grandchild can outlive the killed shell until its job ends. |
| `terminalDaemon.severedStatus` | `severed` only when `/proc/<pid>/exe` ends in `(deleted)`; `daemon` verdict `live`/`exited` | This is the actual severed condition on Linux; a daemon that cannot be read is reported as exited, not guessed. |
| `terminalDaemon.restartSevered` | ends every PTY through the daemon's `shutdown`; only the pid that was shown may be ended | A stale request naming another pid answers `{reason:"replaced"}` and never kills the live daemon. `{reason:"not-severed"}` when the files are intact. |

### OR-06 departures (agent family, terminal mode)

| Area | This runtime | Why, and what the CLI sees |
|---|---|---|
| `agent.launch` surface | terminal only; a `surface` parameter is `incompatible_runtime` | `agent.launch.surface.v1` is not advertised, so the stock CLI refuses `--surface` itself. A raw caller gets the same clear answer instead of a chat session that does not exist (D4). |
| Launch prompt | written to the PTY best effort; no `prompt` receipt | `agent.launch.prompt-carry.v1` is not advertised, so the CLI refuses `--prompt` before sending. Nothing claims the agent consumed it. |
| Hook transport | loopback HTTP on `127.0.0.1:0`, `POST /hook/<agent>` | The stock hook scripts already speak this form; requests carry `X-Orca-Agent-Hook-Token` and are compared in constant time. A token names exactly one session, so one agent cannot change another's status. |
| Hook configuration | per launch, under the runtime data dir | Claude gets `--settings <file>`; codex gets no hooks (see below); opencode 2.x gets `OPENCODE_CONFIG_CONTENT` with one plugin directory, which is an extra virtual config layer whose `plugins` array merges with the user's own. `~/.claude`, `~/.codex`, `~/.config/opencode` and `~/.config/orca` are never written. |
| Status | `starting`, `working`, `waiting`, `idle`, `done`, `exited` | Derived only from hooks. `agent list --state` accepts the CLI's `working`/`blocked`/`waiting`/`done` vocabulary and filters on the stored string. |
| `terminal wait --for tui-idle` | agent terminal: satisfied when hooks report `idle`, `waiting`, `done` or `exited`; otherwise output quiescence | A plain shell has no hooks, so it is idle after output and then no new bytes for `quiescenceMs` (default 1500 ms). An agent with no hook wiring (codex, opencode 1.x) also uses quiescence after a 5 s hook grace. `{"_keepalive":true}` lines and `--timeout-ms` behave as for `--for exit`, and a timeout answers `satisfied:false`. |
| `terminal send` and `tui-idle` | the agent is marked `working` **before** the PTY write, reverted if the write fails | An agent can report idle the instant it reads input; marking afterwards would overwrite that idle and make the next `tui-idle` wait run to its timeout. |
| `terminal create --command {claude,codex,opencode}` | also creates an agent session and injects per-pane hook environment | This is what makes `terminal create --command <agent>` → `wait --for tui-idle` work, including for an agent that was already on `PATH`. The launch path (`agent launch`) additionally installs the per-launch settings. |
| Restart | sessions reattach from SQLite; live tokens re-register and endpoint files point at the new port | A running agent that sources its endpoint file on each hook keeps reporting without being restarted. Its PTY is the same child, because `orca-ptyd` outlives the runtime. Sessions in `done`/`exited` are **not** re-registered, so a `SessionEnd` or terminal exit is not undone by a restart. |
| `agent.read` source | hook events first, then the agent's own `.jsonl` transcript when a hook reported one | Only a `.jsonl` file that canonicalises under that agent's transcripts root is opened (claude `~/.claude/projects/…`, codex `~/.codex/{sessions,archived_sessions}/…`); `/etc/passwd`, `~/.ssh/id_rsa`, `..` escapes and symlink escapes are refused. Hook events are capped at `limit` (≤100). |
| Transcript roots | resolved from `$HOME` only | A user-set `CLAUDE_CONFIG_DIR` or `CODEX_HOME` is honoured by the agent itself but ignored when looking for a transcript, so a transcript moved by those variables is not read. claude reads `~/.claude/projects/…`, codex `~/.codex/{sessions,archived_sessions}/…`. |
| opencode transcripts | not read | Its storage is JSON under `~/.local/share/opencode/storage`, not `.jsonl`, so the transcript reader has nothing to parse; turns come from hook events only. |
| codex hooks | none in Phase 1 | Codex hooks in `config.toml`/`hooks.json` are non-managed and skipped until the owner trusts them with `/hooks`, and `-c` cannot add a trusted hook. Redirecting `CODEX_HOME` would move the agent's config/credential root, so codex is launched unchanged and its status comes from `tui-idle` quiescence. |
| opencode 1.x | no hooks; status from quiescence | The managed plugin is the opencode 2.x shape (`export default { id, setup }`, read from `plugins`; validated by `PluginModule.loadServer` in 2.4.2). 1.x used the `plugin` key and a named-export function, so a 1.x binary is detected with `opencode --version` and launched without hook wiring. |

### Other 1.4.279 behaviour worth knowing

- `logger`/`ssh` fallbacks aside, the CLI probes optional methods by calling them
  and catching `method_not_found`; a runtime must answer that code rather than
  hanging or closing.
- `orchestration.check` carries `compatibilityCliCommand: "orca-ide"` in params.
- `terminal.send` adds `client: {id:"orca-cli", type:"desktop"}` and
  `agentPrompt: true`, plus the top-level `orchestrationRequestId`.
- `terminal.wait` sends `{terminal, for, timeoutMs}` and the CLI applies its own
  keepalive request timeout on top; a runtime must stream keepalives rather than
  hold the socket silently for minutes (TC-06).
- `worktree.create` sends the full defaults block (`activate:false`,
  `noParent:false`, `runHooks:false`, `displayNameKind:"user"`,
  `cliProvenanceRequest:{}`) and `cwdParentWorktree` when the cwd is inside a
  worktree.
- Agent launch targets are `{kind:"existing", worktree:"id:<id>"}`; the `id:`
  prefix is part of the value.

---

## 8. Regenerating the fixtures

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo run -p orca-conformance --bin capture     # rewrites tests/conformance/fixtures
cargo test --workspace                          # replay + TC-01/02/13
cargo clippy --workspace --all-targets -- -D warnings
```

Override the CLI with `ORCA_RS_CLI_NODE` / `ORCA_RS_CLI_JS`; tests skip with a
clear message when the bundle is missing. `capture` prints a
`method / exit / requests / note` line per case and fails if any case never sent
its target request.
