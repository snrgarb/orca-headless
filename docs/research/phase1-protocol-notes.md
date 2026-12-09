# Orca runtime wire contract: Phase 1 research notes (2026-12-09)

Read from the installed Orca **1.4.279 / orcad 0.1.0+a371bd06224d** (`/opt/orca-server`, MIT, Lovecast Inc.).
[C] = confirmed in the bundled code. [I] = inferred.
The full CLI command schema (419 commands) is in `orca-1.4.279-agent-context.json` next to this file.

## Current footprint (measured 2026-12-09, this host)
| Process | RSS |
|---|---|
| `orca serve --supervise` (supervisor) | ~100 MB |
| `orcad-server.js` (runtime) | ~850–900 MB |
| `daemon-entry.js` (PTY daemon) | ~105 MB |
| session-scanner worker | ~90 MB |
| **Total per user** | **~1.2–1.3 GB** (two users on this box, so about 2.5 GB) |

Install size: 187 MB, including a bundled Node 24.

## Discovery and local transport [C]
- Data folder: `ORCA_USER_DATA_PATH`, or `~/.config/orca` if unset.
- `orca-runtime.json` = `{runtimeId, pid, transports:[{kind:"unix"|"named-pipe"|"websocket", endpoint}], authToken, startedAt}`. The CLI needs a unix transport plus an authToken.
- Unix socket protocol:
  - Newline-delimited JSON, one request per connection. Optionally `status.get` first, then the real call. Requests are capped at 1 MiB.
  - Request: `{id, authToken, method, params, orchestrationContractVersion?, orchestrationRequestId?, ...}`.
  - Success: `{id, ok:true, result, _meta:{runtimeId}}`.
  - Error: `{id, ok:false, error:{code,message,data?}, _meta}`.
  - `{"_keepalive":true}` lines keep long calls such as `terminal.wait` and `orchestration.check --wait` alive.
  - `_meta.runtimeId` must match the runtime file.
- `status.get` gives `runtimeProtocolVersion:3`, `minCompatibleRuntimeClientVersion:2`, and `capabilities[]`. The CLI gates features on these capability strings, so advertise only the ones that are implemented.

## Remote transport + pairing [C]
- Pairing code: `orca://pair?code=<base64url(JSON {v:2, endpoint, deviceToken, publicKeyB64, scope:"mobile"|"runtime", relay?, hostDescriptor?})>`.
- Pairing RPCs:
  - `pairing.createOffer` (permission `pairing-admin`).
  - `pairing.exchangeTicket {deviceToken}` (permission `device-self`): swaps a one-time ticket for a lasting device token in `orca-devices.json`.
- E2EE v2 over WebSocket:
  1. `e2ee_hello` / `e2ee_ready` exchange.
  2. X25519 (`nacl.box.before`) with the server key in `orca-e2ee-keypair.json`.
  3. HKDF-SHA256 with salt `orca-mobile-e2ee/v2/salt\0` + both nonces, and info `orca-mobile-e2ee/v2/session\0` + transcript hash. 96 bytes out: two directional keys + a sessionId.
  4. XSalsa20-Poly1305 secretbox frames. Each nonce is the sessionId prefix + version, direction and kind bytes + a 64-bit counter, and frames carry a 42-byte header.
  5. `e2ee_auth` with the deviceToken, or an Ed25519 device proof (domain `orca-device-proof/v1`).
  - Close codes: 4001 (unauthorized) and 4003 (decrypt failures).
- Source policy: loopback, tailscale (100.64/10), LAN or public. `--refuse-public` and `--pairing-address`. State lives in `runtime-network-source-policy.json`.

## Phase-1 RPC families the CLI uses [C]
- **Status:** `status.get`.
- **Repos:** `repo.list/add/show/update/setHidden/setBaseRef/searchRefs`.
- **Worktrees:** `worktree.list/show/create/rm/set/activate/ps/resolveCallerParent/lineageList`.
- **Terminals:**
  - Lifecycle and I/O: `terminal.create/list/show/read/send/wait/close/stop/closeAll`.
  - Layout and naming: `split/rename/setPaneTitle/focus`.
  - Resolution: `resolveActive/resolveIdentity/resolvePane`.
  - Daemon control: `terminalDaemon.severedStatus/restartSevered`.
- **Agents:** `agent.launch/launchReplay/list/read/show`, `agentSession.rename`, `preflight.detectAgents/installedAgents`, `settings.getAgentLaunch`. (`agent.start/end` are hook event names, not RPCs.)
- **Orchestration:**
  - Dispatch: `dispatch/dispatchShow`.
  - Workers: `workerList/Read/Show/Start/Stop/Release/Retain/Abandon/KeepOpen`.
  - Messaging: `check/send/reply/inbox/ask/approvalAnswer`.
  - Tasks: `taskCreate/Update/List`.
  - Gates: `gateCreate/List/Resolve`.
  - Runs: `runCreate/Current/List/Show/Use/Stop/reset`.
  - Caller info: `requestShow/callerShow/partyLocation`.

The server registers 959 methods in total. Out of Phase 1:
- browser, computer-use, emulator
- bots, connectors, google/linear/jira/github/gitlab
- automations, webhooks
- speech
- files/git UI
- mcp, plugins, skills, artifacts
- accounts, notifications, mobile relay
- UI layout
- session search/usage
- updater, ssh/environments

## PTY daemon + agents [C]
- **PTY daemon:** `daemon-entry.js` is a separate node-pty holder, so PTYs survive runtime restarts.
  - Protocol: newline JSON, `hello` at version 62, control and stream sockets.
  - It runs PTYs in systemd `orca_ptys_*` slices with pid and memory limits.
  - We do **not** need to copy this internal protocol: our runtime and our daemon are both ours.
- **`orca-provider-exec`:** wires a provider's stdio fds to sockets owned by the runtime.
- **Agent launch commands:**
  - Claude chat: `claude -p --input-format stream-json --output-format stream-json --verbose`.
  - Codex: `codex app-server`, JSON-RPC over stdio.
  - Others: ACP.
  - Terminal (CLI) mode: the agent CLI runs inside a PTY.

## Persisted state [C]
- `orchestration.db`: about 70 tables. Core ones are `tasks`, `runs`, `messages`, `worker_dispatches`, `decision_gates`, `deliveries`, `worker_terminal_resources`.
- `agent-session-domain.db`: `agent_session_*`, `journal_*`.
