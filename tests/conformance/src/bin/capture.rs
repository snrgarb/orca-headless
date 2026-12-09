//! Regenerates the committed protocol fixtures from the stock Orca CLI.
//!
//! Run it from the workspace root:
//!
//! ```sh
//! cargo run -p orca-conformance --bin capture
//! ```
//!
//! It starts a scripted stub in a throwaway temp dir, runs each case's CLI
//! command, and writes the normalised *target* request to
//! `fixtures/<family>/<method>.request.json`. It never touches
//! `~/.config/orca`.

use anyhow::{Context, Result};
use orca_conformance::cases::{build_script, family, load_cases, resolve_argv, Case, CaseSource};
use orca_conformance::fixtures::{request_path, response_path};
use orca_conformance::normalise::{canonical, Normaliser};
use orca_conformance::Harness;
use serde_json::Value;

fn main() -> Result<()> {
    let cases = load_cases()?;
    let mut failures = Vec::new();

    if !Harness::new()?.cli_available() {
        eprintln!("capture: stock Orca CLI not found; nothing captured");
        return Ok(());
    }

    println!("{:<44} {:>4} {:>3} note", "method", "exit", "req");

    for case in &cases {
        match &case.source {
            CaseSource::Synthesised => {
                capture_synthesised(case)?;
            }
            CaseSource::Cli => {
                if let Err(error) = capture_cli(case, &mut failures) {
                    println!("{:<44} {:>4} {:>3} FAILED: {error}", case.method, "-", "-");
                }
            }
        }
    }

    if !failures.is_empty() {
        anyhow::bail!("{} case(s) failed: {}", failures.len(), failures.join(", "));
    }
    Ok(())
}

fn capture_synthesised(case: &Case) -> Result<()> {
    let Some(request) = &case.request else {
        anyhow::bail!("{} is synthesised but has no `request`", case.method);
    };
    let path = request_path(&case.method);
    std::fs::create_dir_all(
        path.parent()
            .context("fixture path has a parent directory")?,
    )?;
    write_json(&path, &canonical(request))?;
    println!(
        "{:<44} {:>4} {:>3} synthesised -> {}",
        case.method,
        "-",
        "ok",
        path.display()
    );
    Ok(())
}

fn capture_cli(case: &Case, failures: &mut Vec<String>) -> Result<()> {
    let script = build_script(case)?;

    let mut harness = Harness::new()?;
    harness.spawn_stub(script.clone())?;

    let argv = resolve_argv(case, &harness.data_dir().to_string_lossy());
    let env: Vec<(String, String)> = case
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let output = harness.run_cli_with_env(&argv, &env)?;

    let recorded = harness.recorded_requests();
    let Some(target) = recorded
        .iter()
        .find(|request| request.method == case.method)
    else {
        let seen: Vec<&str> = recorded.iter().map(|r| r.method.as_str()).collect();
        failures.push(case.method.clone());
        println!(
            "{:<44} {:>4} {:>3} NOT SENT (saw {:?})",
            case.method,
            output.exit_code().unwrap_or(-1),
            "-",
            seen
        );
        return Ok(());
    };

    let normaliser = Normaliser::new(harness.data_dir(), harness.cwd());
    let mut request = target.frame.clone();
    normaliser.request(&mut request);

    let path = request_path(&case.method);
    std::fs::create_dir_all(
        path.parent()
            .context("fixture path has a parent directory")?,
    )?;
    write_json(&path, &canonical(&request))?;

    // Mirror the scripted answer for this method next to the request so the
    // stub can replay it.
    if let Some(body) = script.get(&case.method) {
        write_json(&response_path(&case.method), &body.to_json())?;
    }

    println!(
        "{:<44} {:>4} {:>3} {}",
        case.method,
        output.exit_code().unwrap_or(-1),
        recorded.len(),
        family(&case.method)
    );
    Ok(())
}

fn write_json(path: &std::path::Path, value: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value).context("serialise fixture json")?;
    text.push('\n');
    std::fs::write(path, text).with_context(|| format!("write {}", path.display()))
}
