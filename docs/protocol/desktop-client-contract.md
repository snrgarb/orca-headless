# The Orca desktop-app remote client contract

Status: research for **OR-15 / SNR-81**. Read-only analysis of the bundles in
`/opt/orca-server`, plus the orca-rs source in this repo.
Scope: the contract a **desktop app** ("Add server") needs from an **orca-rs**
host, and the gap list against what orca-rs answers today.
Not in scope: implementing the methods. This document is the input to the
implementation tickets cut from it.

**Where the evidence comes from** (every claim below is tagged):

| Tag | Source |
| --- | --- |
| `[server]` | `/opt/orca-server/orcad/orcad-server.js` (19 MB, minified) |
| `[cli]` | `/opt/orca-server/orcad/out/cli/index.js` |
| `[web]` | `/opt/orca-server/orcad/out/mobile-web/assets/*.js` (the mobile web client; it shares the RPC client SDK with the desktop app) |
| `[rs]` | this repository, `crates/…` |
| `[?]` | not visible in any bundle on this machine; needs an owner capture |

Offsets are byte offsets into the minified file, so the evidence can be
re-checked with `python3 -c "…"`.

---

## 0. Answer first: why "Add server" fails today

**Short version:** orca-rs completes pairing and the CLI's own E2EE handshake,
but the desktop client does not use the CLI's exact path, and orca-rs is
stricter than the stock server at two points that the desktop client can hit
*before* the host is marked verified:

1. **The E2EE hello is v2-only.** `[rs]`
   `crates/orca-runtime/src/websocket/e2ee.rs::validate_hello` rejects any
   `e2ee_hello` that lacks `v: 2`, `capabilities.framing == [2]`,
   `capabilities.payloadKinds == ["text","binary"]` and the `context` object,
   and then closes **4001**. The stock server accepts the older shape
   `{"type":"e2ee_hello","publicKeyB64":"…"}` when `requireV2` is false `[cli]`
   `Xfn` at offset 941368 (`helloText` for the legacy framing). The shared
   client picks legacy framing whenever it dials without the v2 probe
   `[cli]` `Jae` at offset 947704:
   `i = t.latchedHostCheck ? "legacy" : o ? "v2" : t.probeV2 ? r.framingForNextDial() : "legacy"`.
   A desktop "Add server" path that does not pass `probeV2` sends legacy, gets
   4001, and `v2Refusal` returns `null` for non-v2 framing, so there is no
   retry `[cli]` offset 948144. That is a socket that dies during verification.
2. **`pairing.registerDeviceKey` has a different param shape.** The stock
   contract is
   `{devicePublicKeyB64, deviceProofB64, deviceLabel?, ephemeral?}` `[server]`
   `$Sf` at offset 16735358, with the proof verified by `KLo` in `wPm`
   (offset 15314397). orca-rs accepts only
   `{publicKeyB64, deviceId?, name?}` `[rs]`
   `crates/orca-runtime/src/handlers/pairing.rs::register_device_key`, and
   ignores any proof. A desktop client that registers a device key during
   verification gets `invalid_argument`, and if it then retries the handshake
   with a ticket it already exchanged, it gets **4001** – again a drop during
   verification.

Both are cheap to fix and are bundled into **T1** below. The capture from the
new wire trace decides which one fired first: a legacy dial shows
`event=hello msg=e2ee_hello v=0 …` and
`event=stage stage=hello outcome=refused`, while the device-key mismatch shows
`event=request … method=pairing.registerDeviceKey params=[deviceProofB64,devicePublicKeyB64,…]`
followed by `event=response … ok=false code=invalid_argument`.

The alternative hypothesis – that verification fails on a *missing
post-verification method* – is weaker. Missing methods are answered with a
normal `ok:false` `method_not_found` response `[rs]`
`websocket/mod.rs::dispatch`; the client's own status model has a
`blocked`/`incompatible` state for that `[web]` `92fa4fc3e9edc5b4.js` offset
149019 (`d.verification === "blocked" → blockedReason "incompatible"`), not a
dropped connection. The user sees a dropped connection.

What "verification" means to the client is now pinned: it is a per-host state
machine with `transport ∈ {connecting, ready, disconnected}` and
`verification ∈ {checking, verified, blocked}` `[web]` `92fa4fc3e9edc5b4.js`
(in `qs`, offset 149019). The generic error string behind the desktop message
is `rpcClientStreamRegistry.interrupted` `[web]` locale chunks, e.g.
`interrupted:"Connection interrupted"` in
`8d4a4200cc96ffcc.js`. The desktop shell adds the phase suffix
("…during verification"); that exact English sentence is not in the server
tree `[?]` and is desktop-only copy.

---

## 1. Pairing

### 1.1 The link and the scope

`pairing.createOffer` is an **owner-side** call (the CLI/desktop host side),
not something a paired client calls. Its params `[server]` `KSf` at offset
16735358:

```ts
g.object({
  scope: g.enum(["mobile", "runtime"]),       // <- there is no "desktop" scope
  address: g.string().min(1).max(512).optional(),
  relay: g.boolean().optional(),               // mobile only
  grantDesktopControl: g.boolean().optional(), // runtime only
  rotate: g.boolean().optional(),
  callerTerminalHandle: g.string().min(1).max(256).optional(),
})
.refine(e => e.scope === "mobile" || e.relay !== true)
.refine(e => e.scope === "runtime" || e.grantDesktopControl !== true)
```

`[server]`, same location: the two refinements say `relay` applies only to
mobile pairing and `grantDesktopControl` only to a **runtime** client. So a
desktop app paired to a runtime host is a **runtime-scope** pairing; "desktop"
is never a pairing scope in the server (`scope:"desktop"` appears in the bundle
only as a UI/tab scope).

The offer link is `orca://pair?code=<base64url(JSON)>` `[rs]`
`crates/orca-runtime/src/pairing/offer.rs::pairing_url`. The JSON shape is the
CLI's `Dre` schema `[cli]`:

```json
{
  "v": 2,
  "endpoint": "ws://host:6770",
  "deviceToken": "<48–128 lowercase hex>",
  "publicKeyB64": "<host X25519 key, 32 bytes>",
  "pairedDeviceId": "<device id, optional>",
  "scope": "runtime"
}
```

`[rs]` `PairingOffer` emits exactly these fields. The CLI decodes with a
**strict** parser and rejects `scope:"mobile"` (it tells the user to show a
runtime link instead) `[cli]` `ipt`/`Dre` around offset 819381. The stock
server's ticket param regex is `expected 48-128 lowercase hex characters`
`[server]` `Ana`, used by `tIm` at offset 15339586.

**CLI pairing vs desktop pairing** (`[server]`, `[cli]`):

| | CLI (`orca environment add --pairing-code`) | desktop "Add server" |
| --- | --- | --- |
| scope | `runtime` | likely `runtime` (the server has no other scope) `[?]` exact pick |
| credential | the offer `deviceToken` (ticket) used directly as the device token | ticket, then usually exchanged for a lasting token and/or a device key `[server]` `kPm`/`wPm` |
| transports | direct WebSocket | direct, and optionally relay (`mobileRelay.*`, `pairing.provisionRelay`) |
| E2EE | v2 with a v2 probe, falling back to legacy | same shared library `[cli]`, exact entry point `[?]` |

### 1.2 The `pairing.*` methods, in order

From the server registry `[server]` offset 16736465:

1. `pairing.getEndpoints` — params `{installReqId?, resumeConfirmReqId?}`
   (`uAu`, offset 9888153), permission `pairing-admin`. Returns the host's
   reachable endpoints (direct/LAN/tailscale/relay) for the pairing UI.
2. `pairing.createOffer` — params as above, permission `pairing-admin`.
   **Local/owner only**; orca-rs hides it as `Visibility::LocalOnly` `[rs]`
   `handlers/pairing.rs`.
3. `pairing.registerDeviceKey` — params
   `{devicePublicKeyB64, deviceProofB64, deviceLabel?, ephemeral?}`
   (`$Sf`, offset 16735358), permission `device-self`. Requires an **E2EE v2
   transcript** (`device_key_requires_e2ee_v2` `[server]` `wPm`), so it is a
   call *inside* a sealed session. The proof is
   `sign("register" | transcriptHash)` `[server]` `KLo`.
4. `pairing.exchangeTicket` — params
   `{deviceToken: "<new lasting token>"}` (`tIm`), permission `device-self`.
   The **current** credential authenticates the call; the `deviceToken` in
   params is the *new* token the server stores for the same device `[server]`
   `kPm` → `exchangePairingTicket(deviceId, currentToken, newToken)`.
5. `pairing.provisionRelay` — params `{reqId, newResumeTokenHash,
   expectedCurrentHash?}` (`dAu`), permission `pairing-admin`; relay/mobile
   only.
6. `pairing.declareOrcaAccount` (`sst`) — device-self, account naming.

orca-rs implements 3 and 4 (`[rs]` `handlers/pairing.rs`), hides 2 as
`LocalOnly`, and does not implement 1 or 5. The device name arrives as a param
on `exchangeTicket` (`name`) in orca-rs, while the server derives it from
`deviceLabel` on `registerDeviceKey`.

### 1.3 What the desktop/mobile client does differently

- The **mobile web bundle contains no E2EE code** (no `e2ee_hello`, no
  `clientPublicKeyB64`, no `registerDeviceKey`): the transport and pairing
  confirm live in the desktop shell / shared native lib `[?]`.
- The mobile web client *does* contain the RPC client SDK and the host-status
  UI; it reads hosts as `runtime`-kind entries with
  `detail:"Orca server"` `[web]` `92fa4fc3e9edc5b4.js`.
- Device-key registration is the mobile-style credential: `wPm` refuses it
  without a v2 transcript, and `exchangeTicket` exists precisely so a client
  can replace the short-lived ticket with a token it chose `[server]`.
- The desktop UI distinguishes connection paths (`directLan`,
  `directTailscale`, `directViaLan`, `directViaTailscale`) `[web]` locale
  chunks, so it may publish/consume more endpoints than the CLI.

---

## 2. Transport, E2EE and "verification"

### 2.1 Roles and handshake

- `initiator: "mobile"`, `responder: "desktop"`, `protocol:
  "orca-mobile-e2ee"` are **hardcoded in the shared client class** `[cli]`
  `TW.create` at offset 941368, including when the client is the desktop app.
  The desktop app is still the "mobile" side of the naming.
- `transport`: `"direct"` for a direct WebSocket; `relayHostId` is added only
  for a relay `[cli]` offset 941368.
- Messages `[cli]`/`[rs]`:
  1. client → host `e2ee_hello` (v2): `{type, v, clientPublicKeyB64,
     clientNonceB64, capabilities:{framing:[2], payloadKinds:["text","binary"]},
     context:{protocol, initiator, responder, transport, relayHostId?}}`
  2. host → client `e2ee_ready`: `{type:"e2ee_ready", v:2,
     desktopPublicKeyB64, clientNonceB64, desktopNonceB64,
     selection:{framing:2, payloadKinds:["text","binary"]}, context}`
     `[rs]` `e2ee::Ready::to_json`.
  3. client → host sealed `e2ee_auth`: token
     `{type:"e2ee_auth", v:2, transcriptHashB64, deviceToken,
     clientCapabilities?}` or device key
     `{type:"e2ee_auth", v:2, transcriptHashB64, deviceId, deviceProofB64,
     clientCapabilities?}` `[cli]` `Qfn` offset 942600.
  4. host → client sealed `{type:"e2ee_authenticated", v:2,
     transcriptHashB64}` or `{type:"e2ee_auth_error", v:2, error:{code,
     message}}` `[rs]` `e2ee::authenticated_reply`/`auth_rejection`.
- Legacy framing (stock-only): `e2ee_hello {type, publicKeyB64}`,
  `e2ee_ready {type}` and a sealed `e2ee_auth {type, deviceToken}` `[cli]`
  `Xfn` at 941368. **orca-rs refuses all of it** (see §0).

Validation detail that matters: the client compares transcript/context
strictly `[cli]` `Qqe` at 932665 (`VO(...)` exact key sets,
`t.clientNonceB64 === e.clientNonceB64`, context equality by
`zfn`). orca-rs implements the same transcript `[rs]` `e2ee::transcript`; the
CLI→orca-rs pairing path is the existing proof that this part matches.

### 2.2 Capabilities

- `pairing.ticket-exchange.v1` (`[server]` `S$S`, `[cli]` `kVe`) and
  `pairing.device-key.v1` / `pairing.device-key-ephemeral.v1` (`[server]`
  `h$S`/`y$S`) are **advertised in `status.get.capabilities`** and checked by
  clients.
- `pairing.e2ee-v2-token-capabilities.v1` (`xse` `[cli]` offset 822201) is the
  capability that tells a client it may put `clientCapabilities` in a *token*
  `e2ee_auth`. It is also what `dgn` looks for when deciding whether a host is
  an "older host" `[cli]` offset 948593. orca-rs **does not advertise it**.
- orca-rs advertises `pairing.ticket-exchange.v1`, `agent.launch.v2`,
  `agent.launch.local-presentation.v1`, `agent.launch.replay-required.v1` and
  five `orchestration.*` strings `[rs]` `orca-proto/src/capabilities.rs`. No
  `transport.compressed-frames.v1`, no `terminal.binary-stream.v1`.
- `transport.compressed-frames.v1` is **optional and client-gated** `[server]`
  `Gqe()` (disabled by `ORCA_DISABLE_MOBILE_COMPRESSED_FRAMES=1`); a client
  only compresses when *it* enables it. orca-rs not advertising/supporting it
  is therefore not by itself fatal, but a client that always enables it after
  a feature flag would send gzip envelopes orca-rs cannot read.
- The `agent.launch.v2` gate `[server]` `rks` at 9522718:
  `e.clientKind === undefined || e.clientCapabilities?.includes("agent.launch.v2") === true`.

### 2.3 Binary frames, keepalive, close codes

- **Terminal output is a binary stream.** Frame layout `[server]` near offset
  15513900: magic bytes `116, 1` (`t`, `1`), opcode at byte 2 (valid 1..=20),
  `streamId` u32 LE at 4, `seq` u64 (two u32 LE at 8/12), payload at 16, max
  `8 MiB` (`kNw = 8*1024*1024`). Known opcodes: `1` plain output, `12` cwd
  JSON `{cwd}`, `15` transformed span `{data, rawLength, transformed}`; ack
  statuses `0 applied`, `1 delivery-unknown`, `2 resend`. Other opcodes 2–11,
  13–14, 16–20 are accepted by the range check but their meaning is `[?]`.
- **Keepalive:** the host sends `_keepalive` frames during long handlers
  (`[rs]` `keepalive_frame()`, interval from `server.keepalive_seconds`). The
  client treats any decodable frame as liveness; there is no separate ping
  requirement.
- **Close codes:** `4001` unauthorized (hello/auth/policy), `4002` E2EE
  handshake timeout, `4003` too many undecryptable frames, `1000` idle,
  `1009` request too large `[rs]`; the shared client also reads `4001` as the
  "v2 refused" signal `[cli]` `ugn = 4001` at offset 949408. Stock: 4001 access
  grant/unauthorized, 4002 handshake timeout `[server]` `ZLo`.

### 2.4 What counts as "verification", and which failure produces the message

- The client's host snapshot has `transport` and `verification`:
  `transport:"ready"` → `verification:"checking"` → `verified` or `blocked`
  `[web]` `92fa4fc3e9edc5b4.js` offset 149019. A blocked host carries a
  `blockedReason` and the UI defaults it to `"incompatible"`.
- The connect algorithm `[cli]` `D3e` at offset 948593: dial with `probeV2`
  (v2 for a new host), and on a 4001 that looks like a v2 refusal retry once,
  possibly as **legacy** (`Jae` re-evaluated), then either succeed or throw
  `pgn` ("This remote Orca runtime used newer encryption (E2EE v2) before and
  now refuses it…", offset 15844000).
- The phrase the user sees ("Connection interrupted: the connection stopped
  during verification") is desktop-shell copy. Its generic half is
  `rpcClientStreamRegistry.interrupted` `[web]`; the exact string is `[?]`.
  Any abnormal socket end while `verification` is `checking` renders it: a
  4001/4002/4003 close, a TCP/TLS reset, or the client's own handshake timeout
  (12 s by default `[cli]` `U3e` at offset 949408).

---

## 3. Right after verification

### 3.1 `status.get` and the compat check

orca-rs's result `[rs]` `orca-proto/src/status.rs`:

```json
{
  "runtimeId": "…",
  "graphStatus": "ready",
  "capabilities": ["pairing.ticket-exchange.v1", "agent.launch.v2", "…"],
  "runtimeProtocolVersion": 3,
  "minCompatibleRuntimeClientVersion": 2,
  "appVersion": "…",
  "machineName": "…"
}
```

The stock result is a superset `[server]` `g_o` near 13975850:
`runtimeId`, `rendererGraphEpoch`, `graphStatus`, `authoritativeWindowId`,
`desktopWindowStatus`, `liveTabCount`, `liveLeafCount`,
`runtimeProtocolVersion: 3`, `minCompatibleRuntimeClientVersion: 2`,
`capabilities`, `degradations`, `worktreeCreateIdempotency:{dedupeTtlMs:60000}`,
`windowsProcessStartTimeAvailable`, `hostPlatform`, `machineName`,
`terminalWindowsShell`, `floatingWorkspaceEnabled`, `protocolVersion: 3`,
`minCompatibleMobileVersion: 2`.

The shared client parses `status.get` with zod `[web]` `2683b620cd7d1f60.js`
offset 1349034 (`jke`, the `status.transport-probe-or-skip` read):
`protocolVersion`, `minCompatibleMobileVersion`, `appVersion`,
`floatingWorkspaceEnabled`, `capabilities`, `hostPlatform`, `machineName`,
`hostMachine`, `remoteUpdateSupport`, `hostDescriptor`. A second read
(`Xke`, offset 1354699) wants `runtimeId?`, `hostDescriptor.installationId?`,
`capabilities?`.

**Version gate** `[cli]` `FKe` at offset 819381 (the CLI's compat check, which
the desktop UI mirrors):

- client protocol version `y4e = 3` must be `>=` the server's
  `minCompatibleRuntimeClientVersion` (`tds = 2`),
- server `runtimeProtocolVersion` (`O7e = 3`) must be `>=` the client's
  `minCompatibleServerProtocolVersion` (`w4e = 2`),
- `noteVerifiedStatus` reads `runtimeProtocolVersion ?? protocolVersion` and
  `minCompatibleRuntimeClientVersion ?? minCompatibleMobileVersion` (offset
  837666).

orca-rs answers `3`/`2`, so the **numeric** check passes. The risk is the
client's stricter schema: orca-rs omits `protocolVersion`,
`minCompatibleMobileVersion`, `hostPlatform`, `hostMachine`,
`hostDescriptor`, `remoteUpdateSupport` and `floatingWorkspaceEnabled`. Whether
those are `.optional()` is inside the minified schema `[?]`; if not, the host
fails verification at the first status read even though the numbers are fine.

### 3.2 Subscriptions and pushes

- `session.tabs.*` `[server]` `Zab` at 9516250:
  `session.tabs.list {worktree}`, `session.tabs.listAll` (params `null`),
  `session.tabs.subscribe {worktree}`, `session.tabs.subscribeAll` (null),
  `session.tabs.unsubscribe`/`unsubscribeAll`, `activate`, `close`,
  `closeLifecycle`, `createTerminal`, `move`, `terminalShellChoices`.
  Subscriptions use the **request id as the subscription id** and end with a
  `{type:"end"}` push `[server]` near 16430800.
- `terminal.subscribe` `[server]` `f0m` at offset 15508686:

  ```json
  {
    "terminal": "<handle>",
    "client": {"id": "…", "type": "mobile|desktop"},
    "viewport": {"cols": 0, "rows": 0},
    "capabilities": {"terminalBinaryStream": 1, "desktopViewportClaims": 1,
                     "mobileInputLeaseOnly": 1, "writeUnavailable": 1,
                     "outputAck": 1},
    "resume": {"streamToken": "…", "units": 0},
    "snapshotByteBudget": 0
  }
  ```

  First push `{type:"subscribed", streamId, lines, truncated}`, then binary
  frames as in §2.3, and `{type:"end"}` on cleanup. A mobile client without
  `terminalBinaryStream` is refused with `binary_terminal_stream_required`.
- `terminal.updateViewport`, `terminal.ackOutput {streamToken, units}`,
  `terminal.multiplex` complete the stream contract.
- `runtime.clientEvents.subscribe` (params `null`) is opened lazily by the
  shared SDK `[web]` `z0(e,t)` in `68be8a4068412fc9.js` offset 35783 and
  `_W`/`gCt` in `2683b620cd7d1f60.js` offset 1374381: pushes
  `{type:"ready"}`, then change events, then `{type:"end"}` or `{type:"error"}`.
- `notifications.*`, `accounts.subscribe`, `agentSession.subscribe`,
  `orcaAccount.subscribe` follow the same `ready`/events/`end` convention.

---

## 4. The minimum method set

Families and representative shapes. For each item: gate (who may call it) and
whether orca-rs has it (details in §5).

### (a) Listing hosts, worktrees and agent sessions (tabs)

| Call | Params | Result | Gate |
| --- | --- | --- | --- |
| *hosts* | — | client-local list; there is **no `host.list`**; only `host.platform`, `host.gitBash.isAvailable`, `host.pwsh.isAvailable`, `host.wsl.*` `[server]` `Zab` | n/a |
| `worktree.list` | `{repo, limit}` | worktrees `[server]` (registry; `[rs]` implemented) | workspace |
| `session.tabs.listAll` | `null` | tabs across worktrees `[server]` 16430800 | workspace |
| `session.tabs.list` | `{worktree}` | tabs in one worktree | workspace |
| `agentSession.history` | `{envelope, …}` | conversation rows | execution-host |
| `agent.list` | `{}`/`{worktree?}` | agents `[rs]` implemented | workspace |

### (b) Opening a session and seeing a live terminal

| Call | Params | Result |
| --- | --- | --- |
| `session.tabs.subscribe` | `{worktree}` | push stream keyed by request id; `{type:"end"}` on close |
| `terminal.subscribe` | see §3.2 | `{type:"subscribed", streamId, lines, truncated}` + binary frames |
| `terminal.read` | `{terminal, …}` | scrollback text chunks |
| `terminal.updateViewport` | `{terminal, cols, rows}` | resize ack; `desktopViewportClaims` capability |
| `terminal.ackOutput` | `{streamToken, units}` | `{status: applied|delivery-unknown|resend}` |
| `terminal.getAutoRestoreFit`/`setAutoRestoreFit` | `{terminal, …}` | saved fit |

Gate: the terminal handle must resolve; a runtime-scope client may use the
binary stream (mobile cannot without `terminalBinaryStream`). `terminal.multiplex`
is the batched variant (several terminals on one subscription).

### (c) Typing and sending a prompt

| Call | Params (verified fields) |
| --- | --- |
| `terminal.send` | `{terminal, text, enter?, inputSequence?, interrupt?, agentPrompt?, requireWriteSettlement?, waitSubmitMs?, resolvedLaunchDraft?, requireAgentStatus?}` `[server]` `jg` |
| `agentSession.send` | `{envelope, body, retryUnknown?, delivery?, options?, selection?, usageLimitContinuationOfTurnItemId?}` `[server]` 16774400 |
| `agentSession.respondToApproval` | `{envelope, sessionId, approvalId, decision}` |
| `agentSession.respondToQuestion` | `{envelope, sessionId, questionId, answer}` |
| `agentSession.subscribe` | `{envelope, sessionId}` → `{type:"ready"}`, turn items, `{type:"end"}` |

`agentSession.send`'s `body` is an item (`{kind:"text", text}`); the request
envelope carries `clientMessageId` for idempotency. Params are sealed, but
orca-rs's wire trace logs only the key names.

### (d) Creating/closing terminals and launching/stopping agents

| Call | Params |
| --- | --- |
| `terminal.create` | `{worktree, placement, cwd?, launchAgent?, …}` (`[rs]` implemented) |
| `terminal.close`/`closeAll`/`closeTab` | `{terminal}`/`{worktree}` |
| `agent.launch` | `{agent, operationId?, target:{kind:"existing",worktree}\|{kind:"create-worktree",create}\|{kind:"create-folder-workspace",create}, prompt:{text, delivery, …}, …}` `[server]` `Rbr` |
| `agentSession.create` | `{envelope, worktree, agent, firstMessage?:{clientMessageId, body, selection?}, options?, optionsMode?, …}` |
| `agentSession.close`/`delete`/`cancel` | `{envelope, sessionId}` |
| `agent.launchReplay` | replay of an unknown launch outcome (`agent.launch.replay-required.v1`) |

Gate: `agent.launch` requires client capability `agent.launch.v2` `[server]`
`rks`; `target.kind` other than `existing` is allowed for non-mobile clients
`[server]` `tks` at 9522612.

### (e) Unconditional-on-connect calls that would break if refused

Ranked by how early/necessarily the shared SDK calls them:

1. `status.get` — every host read (`transport-probe-or-skip`,
   `github-target-authority`, `task-runtime`) `[web]`.
2. `session.tabs.listAll` — the home/session list.
3. `runtime.clientEvents.subscribe` — lazily, on the first event-driven view.
4. `preflight.check` / `preflight.detectAgents` — `success-result-or-skip`
   (`preflight.task-tooling-or-skip`) `[web]` `3e2459e182e83599.js`.
5. `ui.get` — `success-result-or-skip` (`ui.task-state-or-skip`).
6. `git.*` for the repo panel, `files.*` for the editor — only when those
   panes are opened.

Only 1 and 2 are mandatory for the first screen; 3–6 are "or-skip" and must
not be fatal, but they still need to fail *cleanly* (a normal `ok:false`), not
drop the session.

---

## 5. The gap list against orca-rs

Legend: **have** = implemented and shape-compatible; **shape** = implemented
with a mismatch; **missing** = not implemented. Size: S ≤ ~150 lines,
M ~150–500, L > 500.

| # | Item | State | Size | Evidence |
| --- | --- | --- | --- | --- |
| 1 | Legacy E2EE `e2ee_hello`/`e2ee_auth` accepted when no v2 is required | missing | S | `[rs]` `validate_hello`/`parse_auth_bytes`; stock `[cli]` `Xfn` 941368 |
| 2 | `pairing.registerDeviceKey` server param shape + proof check | shape | S | `[rs]` `{publicKeyB64, deviceId?, name?}` vs `[server]` `$Sf` `{devicePublicKeyB64, deviceProofB64, deviceLabel?, ephemeral?}` |
| 3 | `pairing.getEndpoints` | missing | S | `[server]` `uAu`; used by pairing UI |
| 4 | `status.get` full field set (`protocolVersion`, `minCompatibleMobileVersion`, `hostPlatform`, `terminalWindowsShell`, `floatingWorkspaceEnabled`, `liveTabCount`, `liveLeafCount`, `hostDescriptor`, …) | shape (subset) | S | `[rs]` `status.rs` vs `[server]` `g_o`; `[web]` `jke` |
| 5 | `status.get.capabilities` include `pairing.device-key.v1`, `pairing.e2ee-v2-token-capabilities.v1` when supported | shape | S | `[server]` `h$S`/`xse` |
| 6 | `session.tabs.list`/`listAll` | missing | M | `[server]` `Zab` |
| 7 | `session.tabs.subscribe`/`subscribeAll`/`unsubscribe*` (+ `{type:"end"}`) | missing | M | `[server]` 16430800 |
| 8 | `terminal.subscribe` + binary stream + `ackOutput` + `updateViewport` + `multiplex` | missing | L | `[server]` `f0m`, frame layout |
| 9 | `agentSession.*` (45 methods: create/ensure/send/cancel/close/delete/subscribe/history/options/modelCatalog/approvals/questions/…) | missing | L | `[server]` `Wmu` 9508201 |
| 10 | `runtime.clientEvents.subscribe`/`unsubscribe` | missing | S | `[web]` `z0` |
| 11 | `preflight.check`/`detectAgents`/`installedAgents` | missing | M | `[server]` `Zab` |
| 12 | `host.platform`, `host.gitBash.isAvailable`, `host.pwsh.isAvailable`, `host.wsl.*` | missing | S | `[server]` `Zab` |
| 13 | `ui.get`/`ui.set` | missing | M | `[server]` `Fmu` |
| 14 | `files.*` (20 methods, staged writes `files.write.staged.v1`) | missing | L | `[server]` `Zab`, `TSr` |
| 15 | `git.*` (34 methods) | missing | L | `[server]` `Zab` |
| 16 | `github.*` (31) / `gitlab.*` (12) | missing | L | `[server]` `Zab` |
| 17 | `agent.launch`/`launchReplay`/`agent.list`/`read`/`show` | have | — | `[rs]` handlers; verify `Rbr` fields |
| 18 | `worktree.*` (15) | have (mostly) | — | `[rs]`; check `listRetiredNames`, `prefetchCreateBase`, `sleep`, `runApprovedSetup` |
| 19 | `repo.*` (8) | have | — | `[rs]` |
| 20 | `terminal.create/close/send/read/focus/split/wait/…` (non-stream subset) | have | — | `[rs]`; differs from the stream contract |
| 21 | `pairing.createOffer` LocalOnly, `orcaRs.devices.*` LocalOnly | have (by design) | — | `[rs]` `Visibility::LocalOnly` |
| 22 | `transport.compressed-frames.v1` | missing (optional) | S | `[server]` `Gqe` |
| 23 | `orcaAccount.*`, `bots.*`, `mcpServers.*`, `speech.*`, `notifications.*`, `automation.*` | missing (out of Phase 1) | L | `[server]` `Fmu`/`Umu`/`Gmu` |

The 269-method execution-host set (`Zab`) and the ~80-method paired-desktop set
(`Fmu`) are both reachable by a runtime-scope client; the desktop app will use
a subset. Do not chase completeness ticket-by-ticket; use the trace to see
which ones the app actually calls.

---

## 6. Call sequence, end to end

1. Owner: `orca-rs pair --scope runtime [--address host]` →
   `pairing.createOffer` → `orca://pair?code=…` with `scope:"runtime"`.
2. Client decodes the code; dials `ws://endpoint`.
3. E2EE: `e2ee_hello` (v2) → `e2ee_ready` → sealed `e2ee_auth` (ticket token
   or device key) → `e2ee_authenticated`.
4. Client marks `transport:"ready"`, `verification:"checking"`.
5. `status.get`; numeric compat check (`runtimeProtocolVersion`,
   `minCompatibleRuntimeClientVersion`) and capability check.
6. If the ticket is to become a lasting credential:
   `pairing.exchangeTicket {deviceToken: <new token>}` on the current
   connection; the session dies right after the reply because the old ticket
   is spent `[rs]` `dispatch`, so the client **must reconnect with the new
   token**. (Optionally `pairing.registerDeviceKey` first, then reconnect with
   the device proof.)
7. Reconnect and authenticate with the lasting token/proof; `status.get`
   again if the UI re-verifies.
8. `session.tabs.listAll` / `session.tabs.list {worktree}`; subscribe with
   `session.tabs.subscribeAll`.
9. Open a terminal: `terminal.subscribe {terminal, client, viewport,
   capabilities}` → `{type:"subscribed", streamId, lines, truncated}` → binary
   frames (opcode 1) → `terminal.ackOutput`.
10. Type: `terminal.send {text, enter}` or `agentSession.send {body}`.
11. Launch: `agent.launch {agent, target, prompt}` or
    `agentSession.create {agent, worktree, firstMessage}`.
12. Close: `terminal.close` / `agentSession.close`; subscriptions end with
    `{type:"end"}`.
13. Reconnect after `systemctl --user restart orca-rs`: same as 3, with the
    lasting token; revoked device → sealed `e2ee_auth_error` (or 4001 at the
    next revalidation).

---

## 7. Message shapes (quick reference)

```jsonc
// status.get result (orca-rs today)
{ "runtimeId":"rt", "graphStatus":"ready", "capabilities":["agent.launch.v2"],
  "runtimeProtocolVersion":3, "minCompatibleRuntimeClientVersion":2,
  "appVersion":"1.4.x", "machineName":"host" }

// session.tabs.list
{"id":"1","method":"session.tabs.list","params":{"worktree":"id:wt-1"}}

// session.tabs.subscribe push
{"type":"tabs","tabs":[…]}          // then {"type":"end"} on cleanup
// terminal.subscribe first push
{"type":"subscribed","streamId":"s1","lines":[…],"truncated":false}
// terminal binary frame
// bytes: [116,1, opcode, 0, streamId u32le, seqHi u32le, seqLo u32le, …payload]
// terminal.ackOutput
{"id":"2","method":"terminal.ackOutput","params":{"streamToken":"…","units":42}}
// terminal.send
{"id":"3","method":"terminal.send","params":{"terminal":"h","text":"ls\r","enter":true}}
// agentSession.create
{"id":"4","method":"agentSession.create","params":{
  "envelope":{…},"worktree":"id:wt-1","agent":"claude",
  "firstMessage":{"clientMessageId":"c1","body":{"kind":"text","text":"hi"}}}}
// pairing.exchangeTicket (current credential authenticates; param is the NEW token)
{"id":"5","method":"pairing.exchangeTicket","params":{"deviceToken":"<new token>"}}
// pairing.registerDeviceKey (stock shape)
{"id":"6","method":"pairing.registerDeviceKey","params":{
  "devicePublicKeyB64":"…","deviceProofB64":"…","deviceLabel":"My laptop"}}
// runtime.clientEvents.subscribe
{"id":"7","method":"runtime.clientEvents.subscribe","params":null}
//   → {"type":"ready"} … events … {"type":"end"}
```

---

## 8. Proposed implementation tickets

Each ticket is a worker-sized unit with the test cases to paste into the brief.
Order: **T1 makes "Add server" succeed**, T2–T4 make sessions and terminals
usable, T5+ widen coverage.

### T1 — Desktop handshake compatibility and the `status.get` contract
- **Scope:** accept the legacy `e2ee_hello`/`e2ee_auth` when v2 is not
  required (mirror the stock server's `requireV2:false`), return the full
  `status.get` field set, and advertise
  `pairing.device-key.v1`/`pairing.e2ee-v2-token-capabilities.v1` when the
  device-key path is real. Fix `pairing.registerDeviceKey` to accept
  `devicePublicKeyB64`/`deviceProofB64` (keep the old names as aliases) and
  verify the proof. Add `pairing.getEndpoints` (static direct endpoints).
- **Deps:** none. **Size:** M.
- **Tests:**
  - T1-1 · Dial with a legacy hello/auth · handshake completes and
    `status.get` succeeds.
  - T1-2 · `status.get` · every field the shared client's schema reads is
    present with the stock names.
  - T1-3 · `pairing.registerDeviceKey` with the stock shape · `deviceId`
    returned; a wrong proof is refused with `unauthorized`.
  - T1-4 · v2 dial still works unchanged (regression).

### T2 — Session/tab discovery
- **Scope:** `session.tabs.list`, `listAll`, `subscribe`, `subscribeAll`,
  `unsubscribe`, `unsubscribeAll`, `activate`, `close`, `closeLifecycle`,
  `move`, with request-id-keyed pushes and `{type:"end"}` cleanup.
- **Deps:** T1. **Size:** M.
- **Tests:** T2-1 listAll returns the tabs of two worktrees; T2-2 subscribe
  emits an immediate snapshot and an update after a create; T2-3 unsubscribe
  emits `{type:"end"}` and no further frames; T2-4 a denied worktree is a
  normal `ok:false`.

### T3 — Terminal live stream
- **Scope:** `terminal.subscribe`/`unsubscribe`, binary frames (magic 116/1,
  opcode 1, streamId, seq), `terminal.ackOutput`, `terminal.updateViewport`,
  `terminal.multiplex`, `terminal.read` scrollback, `get/setAutoRestoreFit`.
- **Deps:** T2. **Size:** L.
- **Tests:** T3-1 subscribe returns `subscribed` + recent lines; T3-2 output
  arrives as a binary frame with the right streamId/seq and decodes to the
  written bytes; T3-3 ack applies and a gap triggers `resend`; T3-4 viewport
  resize changes the PTY size; T3-5 close emits `{type:"end"}`; T3-6 no
  terminal content appears in the wire trace.

### T4 — Type and launch
- **Scope:** `terminal.send` (all documented fields), `agentSession.create`,
  `ensure`, `send`, `cancel`, `close`, `delete`, `subscribe`/`unsubscribe`,
  `history`, `options`, `modelCatalog`, `respondToApproval`,
  `respondToQuestion`.
- **Deps:** T3. **Size:** L.
- **Tests:** T4-1 typing reaches the PTY; T4-2 `agentSession.create` starts an
  agent and the first message appears; T4-3 subscribe streams turn items and
  ends cleanly; T4-4 cancel stops the turn; T4-5 approvals round-trip.

### T5 — Client events and preflight
- **Scope:** `runtime.clientEvents.subscribe`/`unsubscribe` (`ready`/events/
  `end`), `preflight.check`, `detectAgents`, `installedAgents`,
  `host.platform` and the `host.*` probes.
- **Deps:** T1. **Size:** M.
- **Tests:** T5-1 subscribe emits `ready` then a change on a worktree create,
  `end` on unsubscribe; T5-2 each `host.*`/`preflight.*` answers a normal
  result or a normal `ok:false`, never a close.

### T6 — Legacy/relay and compressed frames (only if the capture shows them)
- **Scope:** `transport.compressed-frames.v1` (gzip envelope, 6-byte header,
  kind 1/2, marker 122) behind an off-by-default switch; relay endpoint
  discovery.
- **Deps:** T1. **Size:** M/S.
- **Tests:** T6-1 gzip on/off round-trips a request; T6-2 a client that does
  not advertise it never receives compressed frames.

### T7 — Files and Git panes
- **Scope:** the `files.*` and `git.*` subsets the desktop app calls, with
  `files.write.staged.v1` (`saveBegin`/`saveChunk`/`saveCommit`/`saveAbort`)
  and its size/idle limits.
- **Deps:** T2. **Size:** L.
- **Tests:** T7-1 read a file and a directory; T7-2 a staged save writes
  atomically and aborts cleanly; T7-3 a diff returns the expected hunks.

---

## 9. Draft desktop journey test cases (SNR-64)

| ID | Steps | Expected |
| --- | --- | --- |
| SNR64-01 | Owner runs `orca-rs pair --scope runtime`; pastes the link into **Add server** | Host appears as available; no "Connection interrupted" |
| SNR64-02 | Open the new host | `status.get` succeeds; capabilities and versions shown; `verification:"verified"` |
| SNR64-03 | Wait 30 s idle, then refresh | Connection survives the idle/reauth window (`_keepalive` observed) |
| SNR64-04 | Expand the host | Worktrees and existing agent tabs are listed (`session.tabs.listAll`) |
| SNR64-05 | Open a worktree | Its tabs appear and `session.tabs.subscribe` pushes updates |
| SNR64-06 | Open a terminal tab | Scrollback appears; the prompt is live |
| SNR64-07 | Type `echo hello` + Enter | Output `hello` appears in under a second |
| SNR64-08 | Resize the window | The PTY resizes; no garbled redraw |
| SNR64-09 | Launch an agent with a prompt | `agentSession.create`/`agent.launch` starts it; the first turn streams |
| SNR64-10 | Stop/cancel the agent | The turn stops; the tab returns to idle |
| SNR64-11 | Close the terminal tab | The subscription ends (`{type:"end"}`); the tab disappears |
| SNR64-12 | `systemctl --user restart orca-rs` | The app reconnects with the lasting credential and restores tabs |
| SNR64-13 | Revoke the device on the host (`orca-rs devices revoke`) | The app cannot reconnect; it shows auth-failed, not a hang |
| SNR64-14 | Enable `wire_trace`, repeat SNR64-01 | The journal shows the full sequence with no token/ticket/key/terminal content |

---

## 10. What the bundles could not determine (and the capture that settles it)

1. **The desktop app's exact Add-server entry point and E2EE framing.** The
   desktop renderer bundle is not on this machine. *Capture:* with
   `wire_trace = true`, one "Add server" attempt; the first lines show
   `event=hello v=2` (v2 path) or `v=0` (legacy path).
2. **The exact English string and its phase.** Desktop-shell copy. *Capture:*
   the client's console / the app's connection-diagnostics report
   (`connectionDiagnosticsView.copyReport` exists in the web SDK) alongside the
   trace.
3. **Which post-verification calls are mandatory.** *Capture:* the
   `event=request` lines between `stage=auth outcome=ok` and the first close;
   every `ok=false` / `code=method_not_found` names a missing method.
4. **The `scope` value the desktop offer uses.** The server only knows
   `mobile`/`runtime`; the desktop link bytes are client-side. *Capture:* the
   decoded `orca://pair?code=` JSON (strip `deviceToken` before sharing).
5. **Binary opcodes 2–11, 13–14, 16–20.** Only 1, 12 and 15 are named in the
   server bundle. *Capture:* a terminal session with `wire_trace` (frame
   type/size only) plus a terminal capture on the client.
6. **Whether `status.get`'s extra fields are optional in the client schema.**
   *Capture:* the trace response plus the client's diagnostics; a missing
   required field shows as a parse failure, not a method error.
7. **Whether the desktop uses a device key or a lasting token.** *Capture:*
   `pairing.registerDeviceKey` / `pairing.exchangeTicket` in `event=request`.
8. **Compressed frames and relay.** *Capture:* the first request's envelope
   size and whether the client ever sends a gzip header (`marker 122`).

---

## 11. Evidence index

| Identifier | Where | What it proves |
| --- | --- | --- |
| `KSf` | `[server]` 16735358 | `pairing.createOffer` scope enum is `mobile|runtime` |
| `tIm` | `[server]` 15339586 | `exchangeTicket` param is one `deviceToken` (48–128 hex) |
| `$Sf` | `[server]` 16735358 | `registerDeviceKey` stock params |
| `wPm`/`kPm` | `[server]` 15314397/15314947 | proof check; exchange stores a *client-chosen* new token |
| `YJn`/`nWe`/`tks`/`rks` | `[server]` 9522432–9522718 | client-kind method universe and gates |
| `Fmu`/`Wmu`/`Zab` | `[server]` 9508201–9516250 | paired-desktop, execution-host and host method sets |
| `g_o` | `[server]` ~13975850 | full `status.get` result |
| `f0m` | `[server]` 15508686 | `terminal.subscribe` params/capabilities |
| `kNw`/magic 116,1 | `[server]` ~15513900 | binary frame layout and 8 MiB cap |
| `Qqe`/`e3e`/`Qfn`/`Xfn` | `[cli]` 932665/941368/942600 | v2 and legacy handshake/transcript |
| `Jae`/`D3e`/`dgn`/`v2Refusal` | `[cli]` 947704–948593 | framing choice, retry and "older host" logic |
| `ugn = 4001` | `[cli]` 949408 | close code the client reads as v2 refusal |
| `FKe`/`noteVerifiedStatus` | `[cli]` 819381/837666 | numeric compat check and fields |
| `xse` | `[cli]` 822201 | `pairing.e2ee-v2-token-capabilities.v1` |
| `jke`/`Xke` | `[web]` 1349034/1354699 | `status.get` schema fields |
| `z0`/`_W`/`gCt` | `[web]` 35783/1374381 | `runtime.clientEvents.subscribe` shape |
| `qs`/`verification` | `[web]` 149019 | host `transport`/`verification` state machine |
| `interrupted` | `[web]` locale chunks | "Connection interrupted" source string |
