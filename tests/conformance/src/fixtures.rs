//! Loading and writing the committed fixtures.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::cases::family;
use crate::stub::{ResponseBody, Script};

pub fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

pub fn request_path(method: &str) -> PathBuf {
    fixtures_root()
        .join(family(method))
        .join(format!("{method}.request.json"))
}

pub fn response_path(method: &str) -> PathBuf {
    fixtures_root()
        .join(family(method))
        .join(format!("{method}.response.json"))
}

pub fn load_request(method: &str) -> Result<Value> {
    let path = request_path(method);
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("read request fixture {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

/// Build the stub script from every committed `.response.json`.
///
/// Cases that need a different answer (a forced `method_not_found`, a severed
/// daemon, a cross-store parent) layer `overrides` on top.
pub fn load_script() -> Result<Script> {
    let mut script = Script::new();
    let mut files = Vec::new();
    collect_response_files(&fixtures_root(), &mut files)?;
    for path in files {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("read response fixture {}", path.display()))?;
        let value: Value = serde_json::from_str(&raw)
            .with_context(|| format!("parse response fixture {}", path.display()))?;
        let method = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".response.json"))
            .with_context(|| format!("unexpected response file name {}", path.display()))?
            .to_owned();
        script.set(method, ResponseBody::from_json(&value));
    }
    Ok(script)
}

fn collect_response_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("list {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_response_files(&path, out)?;
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".response.json"))
        {
            out.push(path);
        }
    }
    Ok(())
}
