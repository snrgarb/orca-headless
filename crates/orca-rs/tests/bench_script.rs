//! TC-14: `packaging/bench/bench.sh --quick` produces the markdown table and
//! JSON with every orca-rs metric, in a temp output directory.
//!
//! The script runs orca-rs and the fake agents in its own temp data folder and
//! cleans them up; `--compare-orcad` is never used here.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root")
}

#[test]
fn quick_benchmark_writes_the_table_and_json() -> Result<()> {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_orca-rs"));
    let binary_dir = binary.parent().context("binary directory")?.to_path_buf();
    let ptyd = binary_dir.join("orca-ptyd");
    if !ptyd.is_file() {
        eprintln!(
            "SKIPPED: {} is not built; run `cargo test --workspace` to build it",
            ptyd.display()
        );
        return Ok(());
    }

    let out_dir = tempfile::Builder::new()
        .prefix("orca-rs-bench-out-")
        .tempdir()?;
    let output = Command::new("bash")
        .arg(repo_root().join("packaging/bench/bench.sh"))
        .args(["--quick", "--binary-dir"])
        .arg(&binary_dir)
        .arg("--out-dir")
        .arg(out_dir.path())
        .env_clear()
        .env("HOME", out_dir.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .context("run bench.sh --quick")?;
    if !output.status.success() {
        bail!(
            "bench.sh failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let mut markdown = None;
    let mut json = None;
    for entry in std::fs::read_dir(out_dir.path())? {
        let path = entry?.path();
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("md") => markdown = Some(path),
            Some("json") => json = Some(path),
            _ => {}
        }
    }
    let markdown = markdown.context("the benchmark wrote no .md file")?;
    let json_path = json.context("the benchmark wrote no .json file")?;

    let table = std::fs::read_to_string(&markdown)?;
    for expected in [
        "| Metric | orca-rs | orcad (read-only) |",
        "Idle RSS, serve + ptyd (MB)",
        "Startup, exec → runtime file + `status.get` (ms)",
        "`status.get` p50 (ms)",
        "`terminal.read` p50 (ms)",
        "RSS with 10 fake agents",
    ] {
        assert!(
            table.contains(expected),
            "missing {expected:?} in:\n{table}"
        );
    }

    let report: Value = serde_json::from_str(&std::fs::read_to_string(&json_path)?)?;
    assert_eq!(report["mode"]["quick"], true);
    assert_eq!(report["mode"]["calls"], 20);
    assert!(report["orcaRs"]["startupMs"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(
        report["orcaRs"]["idle"]["sumRssBytes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(
        report["orcaRs"]["idle"]["ptydRssBytes"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "the PTY daemon RSS must be measured: {}",
        report["orcaRs"]["idle"]
    );
    assert_eq!(report["orcaRs"]["statusGet"]["count"], 20);
    assert!(report["orcaRs"]["statusGet"]["p50Ms"].as_f64().is_some());
    assert!(report["orcaRs"]["statusGet"]["p95Ms"].as_f64().is_some());
    assert_eq!(report["orcaRs"]["terminalRead"]["count"], 20);
    assert!(
        report["orcaRs"]["terminalRead"]["scrollbackBytes"]
            .as_u64()
            .unwrap_or(0)
            > 10_000,
        "the read terminal must have scrollback: {}",
        report["orcaRs"]["terminalRead"]
    );
    assert_eq!(report["orcaRs"]["agents"]["count"], 10);
    assert_eq!(report["orcaRs"]["agents"]["listed"], 10);
    assert!(
        report["orcaRs"]["agents"]["sumRssBytes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(report["orcad"].is_null(), "tests never compare with orcad");

    // Nothing from the run may still be alive.
    let leftovers = Command::new("pgrep")
        .args(["-af", "orca-rs|orca-ptyd"])
        .output()?;
    let text = String::from_utf8_lossy(&leftovers.stdout).into_owned();
    for line in text.lines() {
        assert!(
            !line.contains("orca-rs-bench-"),
            "leftover benchmark process: {line}"
        );
    }
    Ok(())
}
