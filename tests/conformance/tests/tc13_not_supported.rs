//! TC-13: an unimplemented method produces a clean not-supported error.
//!
//! The stock CLI has no `orca browser` command in 1.4.279, so the closest real
//! case is a command that *is* implemented in the CLI but whose RPC method
//! orca-rs does not implement. `computer get-app-state` is one: the CLI sends
//! `computer.getAppState`, and the runtime answers `method_not_found`.

use anyhow::Result;
use orca_conformance::fixtures;
use orca_conformance::stub::ResponseBody;
use orca_conformance::Harness;

#[test]
fn unimplemented_method_reports_method_not_found_without_crashing() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }

    let mut script = fixtures::load_script()?;
    script.set(
        "computer.getAppState",
        ResponseBody::error(
            "method_not_found",
            "Method not implemented: computer.getAppState",
        ),
    );
    harness.spawn_stub(script)?;

    let output = harness.run_cli(&[
        "computer".into(),
        "get-app-state".into(),
        "--app".into(),
        "x".into(),
        "--json".into(),
    ])?;

    assert_eq!(
        output.exit_code(),
        Some(1),
        "not-supported must exit 1, not panic. stdout: {} stderr: {}",
        output.stdout,
        output.stderr
    );

    let envelope = output.json()?;
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "method_not_found");
    assert!(
        output.stderr.is_empty() || !output.stderr.contains("panicked"),
        "the CLI must not crash"
    );

    Ok(())
}
