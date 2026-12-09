//! The Phase-1 method list and the capture/conformance case manifest.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::stub::{ResponseBody, Script};

/// Every RPC method Phase 1 promises, grouped exactly as the protocol notes list
/// them. `fixtures/<family>/<method>.request.json` must exist for each.
pub const PHASE1_METHODS: &[&str] = &[
    "status.get",
    // Repos
    "repo.list",
    "repo.add",
    "repo.show",
    "repo.update",
    "repo.setHidden",
    "repo.setBaseRef",
    "repo.searchRefs",
    // Worktrees
    "worktree.list",
    "worktree.show",
    "worktree.create",
    "worktree.rm",
    "worktree.set",
    "worktree.activate",
    "worktree.ps",
    "worktree.resolveCallerParent",
    "worktree.lineageList",
    // Terminals
    "terminal.create",
    "terminal.list",
    "terminal.show",
    "terminal.read",
    "terminal.send",
    "terminal.wait",
    "terminal.close",
    "terminal.stop",
    "terminal.closeAll",
    "terminal.split",
    "terminal.rename",
    "terminal.setPaneTitle",
    "terminal.focus",
    "terminal.resolveActive",
    "terminal.resolveIdentity",
    "terminal.resolvePane",
    // Terminal daemon
    "terminalDaemon.severedStatus",
    "terminalDaemon.restartSevered",
    // Agents
    "agent.launch",
    "agent.launchReplay",
    "agent.list",
    "agent.read",
    "agent.show",
    "agentSession.rename",
    "preflight.detectAgents",
    "preflight.installedAgents",
    "settings.getAgentLaunch",
    // Orchestration
    "orchestration.dispatch",
    "orchestration.dispatchShow",
    "orchestration.workerList",
    "orchestration.workerRead",
    "orchestration.workerShow",
    "orchestration.workerStart",
    "orchestration.workerStop",
    "orchestration.workerRelease",
    "orchestration.workerRetain",
    "orchestration.workerAbandon",
    "orchestration.workerKeepOpen",
    "orchestration.check",
    "orchestration.send",
    "orchestration.reply",
    "orchestration.inbox",
    "orchestration.ask",
    "orchestration.approvalAnswer",
    "orchestration.taskCreate",
    "orchestration.taskUpdate",
    "orchestration.taskList",
    "orchestration.gateCreate",
    "orchestration.gateList",
    "orchestration.gateResolve",
    "orchestration.runCreate",
    "orchestration.runCurrent",
    "orchestration.runList",
    "orchestration.runShow",
    "orchestration.runUse",
    "orchestration.runStop",
    "orchestration.reset",
    "orchestration.requestShow",
    "orchestration.callerShow",
    "orchestration.partyLocation",
];

/// Family folder for a method, e.g. `orchestration.workerList` → `orchestration`.
pub fn family(method: &str) -> &str {
    method.split_once('.').map_or(method, |(family, _)| family)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseSource {
    /// Captured by running the stock CLI.
    #[default]
    Cli,
    /// Written by hand because the 1.4.279 CLI cannot reach the method.
    Synthesised,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Case {
    pub method: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Method → `{"result": ...}` / `{"error": ...}` overrides for this case only.
    #[serde(default)]
    pub overrides: BTreeMap<String, Value>,
    /// Capabilities to withhold from `status.get` for this case (the CLI changes
    /// its request shape based on them).
    #[serde(default)]
    pub drop_capabilities: Vec<String>,
    #[serde(default)]
    pub source: CaseSource,
    /// Expected CLI exit code; every tuned case is 0.
    #[serde(default)]
    pub exit: i32,
    /// Set for synthesised cases.
    #[serde(default)]
    pub request: Option<Value>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    cases: Vec<Case>,
}

pub fn manifest_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cases.json")
}

pub fn load_cases() -> Result<Vec<Case>> {
    let raw = std::fs::read_to_string(manifest_path()).context("read cases.json")?;
    let manifest: Manifest = serde_json::from_str(&raw).context("parse cases.json")?;
    Ok(manifest.cases)
}

/// Replace the `{data}` placeholder in argv with the harness data dir.
pub fn resolve_argv(case: &Case, data_dir: &str) -> Vec<String> {
    case.argv
        .iter()
        .map(|arg| arg.replace("{data}", data_dir))
        .collect()
}

/// Build the stub script for a case: the committed responses, minus any
/// capabilities this case withholds, plus the case's own overrides.
pub fn build_script(case: &Case) -> Result<Script> {
    let mut script = crate::fixtures::load_script()?;

    if !case.drop_capabilities.is_empty() {
        if let Some(body) = script.get("status.get").cloned() {
            let mut result = body.result.unwrap_or(Value::Null);
            if let Some(caps) = result.get_mut("capabilities").and_then(Value::as_array_mut) {
                caps.retain(|cap| {
                    cap.as_str()
                        .is_none_or(|name| !case.drop_capabilities.iter().any(|d| d == name))
                });
            }
            script.set("status.get", ResponseBody::result(result));
        }
    }

    for (method, value) in &case.overrides {
        script.set(method.clone(), ResponseBody::from_json(value));
    }
    Ok(script)
}
