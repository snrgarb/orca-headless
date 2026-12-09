//! TC-01: `orca status --json` against a freshly started runtime.

use anyhow::Result;
use orca_conformance::{fixtures, Harness};

#[test]
fn status_reports_the_runtime_file_identity_and_capabilities() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }

    let script = fixtures::load_script()?;
    let advertised = script
        .get("status.get")
        .and_then(|body| body.result.as_ref())
        .and_then(|result| result.get("capabilities"))
        .cloned()
        .expect("status.get fixture carries capabilities");

    harness.spawn_stub(script)?;
    let runtime_file = harness.runtime_file()?;

    let output = harness.run_cli(&["status".into(), "--json".into()])?;
    assert_eq!(
        output.exit_code(),
        Some(0),
        "orca status --json failed; stderr: {}",
        output.stderr
    );

    let envelope = output.json()?;
    assert_eq!(envelope["ok"], true);

    let runtime = &envelope["result"]["runtime"];
    assert_eq!(
        runtime["runtimeId"].as_str(),
        Some(runtime_file.runtime_id.as_str()),
        "runtimeId must match orca-runtime.json"
    );
    assert_eq!(runtime["state"], "ready");
    assert_eq!(runtime["reachable"], true);
    assert_eq!(envelope["result"]["graph"]["state"], "ready");

    let reported = runtime["capabilities"]
        .as_array()
        .expect("capabilities must be an array");
    assert_eq!(
        reported,
        advertised.as_array().expect("fixture capabilities"),
        "the CLI must report exactly the advertised capabilities"
    );

    Ok(())
}
