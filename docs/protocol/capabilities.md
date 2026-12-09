# Capability strings known to the Orca CLI 1.4.279

The runtime advertises capabilities in `status.get`; the CLI switches features on
them. `capabilities.md` is generated from the CLI bundle so OR-02 does not have to
guess names:

- **124** distinct dotted `.vN` strings appear in `out/cli/index.js`.
- **430** appear in `orcad-server.js`. The CLI set is a strict subset: the
  remaining 306 are runtime/server-internal and never gate a CLI command.
- **18** are used by a Phase-1 command and are marked **P1**. The gates and their
  failure modes are in
  [`capability-matrix.md` §5](./capability-matrix.md#5-capability-gates).

D1 applies: advertise a capability only when the behaviour behind it really
exists. Advertising `agent.launch.replay-required.v1`, for example, reroutes
every launch through `agent.launchReplay`; advertising `terminal.prompt-delivery.v1`
changes the required `terminal.send` result.

Regenerate with:

```sh
python3 - <<'EOF'
import re, pathlib
root = pathlib.Path("/opt/orca-server/orcad")
pat = r'"([a-z][a-zA-Z0-9-]*(?:\.[a-z][a-zA-Z0-9-]*)+)\.v(\d+)"'

def caps(path):
    return {f"{m[0]}.v{m[1]}" for m in re.findall(pat, path.read_text(errors="replace"))}

cli, srv = caps(root / "out/cli/index.js"), caps(root / "orcad-server.js")
print(len(cli), len(srv), len(cli - srv), len(srv - cli))  # 124 430 0 306
EOF
```

The list is grouped by family, alphabetically, as declared in the bundle.

### accounts (4)

- `accounts.antigravity-native.v1`
- `accounts.claude-sign-in.v1`
- `accounts.import-host-credentials.v1`
- `accounts.managed-data-profiles.v1`

### agent (6)

- `agent.launch.local-presentation.v1` **P1**
- `agent.launch.pi-model.v1`
- `agent.launch.prompt-carry.v1` **P1**
- `agent.launch.replay-required.v1` **P1**
- `agent.launch.surface.v1` **P1**
- `agent.launch.v2` **P1**

### agent-session (10)

- `agent-session.background-task-child-views.v1`
- `agent-session.background-task-row-stop.v1`
- `agent-session.background-task-stop.v1`
- `agent-session.rename-only.v1`
- `agent-session.session-boundary.v1`
- `agent-session.structured.claude.v1`
- `agent-session.structured.pi-dialogs.v1`
- `agent-session.structured.registered-agents.v1`
- `agent-session.structured.v1`
- `agent-session.turn-item.v1`

### agent-status (1)

- `agent-status.turn-ended-at.v1`

### automation (2)

- `automation.create-idempotency.v1`
- `automation.owner-fencing.v1`

### automations (2)

- `automations.extra-agent-args.v1`
- `automations.setup-choice.v1`

### bots (2)

- `bots.item-waiting.v1`
- `bots.tools.owned-sign-in.v1`

### browser (6)

- `browser.desktopBridge.file-transfer.v1`
- `browser.desktopBridge.page-tools.v1`
- `browser.desktopBridge.tab-annotations.v1`
- `browser.desktopBridge.v1`
- `browser.expect-url.v1`
- `browser.identity.v1`

### caller (1)

- `caller.orca-cli.v1`

### folder-workspace (2)

- `folder-workspace.path-status.v1`
- `folder-workspace.unique-id-mutation.v1`

### github (4)

- `github.account-expectation.v1`
- `github.canonical-details.v1`
- `github.exact-details-read-intent.v1`
- `github.image-attachments.v1`

### google (2)

- `google.botAccounts.v1`
- `google.triggers.v1`

### host (1)

- `host.recipe-vm-wake.v1`

### jira (8)

- `jira.agent-access.v1`
- `jira.attachment-images.v1`
- `jira.current-sprint.v1`
- `jira.issue-list-statuses.v1`
- `jira.issue-summary-generation.v1`
- `jira.saved-filter-state.v1`
- `jira.transition-fields.v1`
- `jira.user-fields.v1`

### linear (1)

- `linear.issue-attribute-filter.v1`

### mobile (4)

- `mobile.desktop-relay.v1`
- `mobile.relay-host-worktree-deltas.v1`
- `mobile.relay-hosts-changed-event.v1`
- `mobile.tasks.v1`

### notifications (3)

- `notifications.desktop-presence.v1`
- `notifications.push-coverage.v1`
- `notifications.remote-push.v1`

### orca (1)

- `orca.worker-send-ledger.v1`

### orca-account (2)

- `orca-account.server-sign-in.approve-in-browser.v1`
- `orca-account.server-sign-in.v1`

### orchestration (8)

- `orchestration.ask-returns-at-once.v1` **P1**
- `orchestration.client-agent-asks.v1` **P1**
- `orchestration.contract.v1` **P1**
- `orchestration.peer-mail.v1` **P1**
- `orchestration.replay-only-retry.v1` **P1**
- `orchestration.retained-run-bindings.v1` **P1**
- `orchestration.worker-launch-preferences.v1` **P1**
- `orchestration.worker-start-implicit-run.v1` **P1**

### pairing (4)

- `pairing.delegated-mobile-devices.v1`
- `pairing.e2ee-v2-token-capabilities.v1`
- `pairing.offer-creator.v1`
- `pairing.ticket-exchange.v1`

### project-host-setup (1)

- `project-host-setup.host-target.v1`

### projectGroup (2)

- `projectGroup.folder-archive.v1`
- `projectGroup.folder-setup.v1`

### repo (2)

- `repo.search-canonical-refs.v1`
- `repo.search-qualified-refs.v1`

### rpc (1)

- `rpc.staged-reply.v1`

### session-tabs (2)

- `session-tabs.authoritative-inventory.v1`
- `session-tabs.close-intent.v1`

### skills (1)

- `skills.install-result.v2`

### terminal (16)

- `terminal.binary-stream.v1`
- `terminal.create-idempotency.v2`
- `terminal.create-shell-selection.v1` **P1**
- `terminal.limit-policy.v1`
- `terminal.multiplex.v1`
- `terminal.ordered-input.v1`
- `terminal.paired-parking.v1`
- `terminal.program-status.v1` **P1**
- `terminal.prompt-delivery.v1` **P1**
- `terminal.query-reply-input.v1`
- `terminal.quick-commands.large-lists.v1`
- `terminal.quick-commands.long-prompts.v1`
- `terminal.quick-commands.v1`
- `terminal.send-approval-guard.v1`
- `terminal.spawn-intent.v1`
- `terminal.split-retry.v1` **P1**

### transport (1)

- `transport.compressed-frames.v1`

### workspace-selector (1)

- `workspace-selector.folder-match.v1`

### workspace-unread (1)

- `workspace-unread.host-raises.v1`

### worktree (22)

- `worktree.archive-failure-blocking.v1`
- `worktree.create-agent-options.v1`
- `worktree.create-idempotency.v1`
- `worktree.create.client-automation-provenance.v1`
- `worktree.create.exact-name.v1`
- `worktree.create.host-owned-settings.v1`
- `worktree.folder-setup.v1`
- `worktree.github-pr-suppression.v1`
- `worktree.linked-items-delta.v1`
- `worktree.linked-items.v1`
- `worktree.linked-work-item-context.v1`
- `worktree.open-existing-branch.v1`
- `worktree.open-existing-branch.v2`
- `worktree.open-existing-branch.v2-request.v1`
- `worktree.provisioned-root.v1`
- `worktree.remove-branch-policy.v1` **P1**
- `worktree.rename-error-dismiss.v1`
- `worktree.rows-changed-event.v1`
- `worktree.run-approved-setup.v1`
- `worktree.set.folder-parent.v1`
- `worktree.visibility-defaults.v1`
- `worktree.visibility-source-defaults.v1`

