//! Fixture completeness and CLI request conformance.
//!
//! The conformance sweep runs the stock CLI once per case. Cases are independent
//! (each gets its own temp data dir and stub), so they run on a small thread
//! pool to keep the suite quick. The thread count is deliberately low: these are
//! Node processes, not hot loops.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use orca_conformance::cases::{
    build_script, load_cases, resolve_argv, Case, CaseSource, PHASE1_METHODS,
};
use orca_conformance::fixtures::{load_request, load_script};
use orca_conformance::normalise::{canonical, Normaliser};
use orca_conformance::{fixtures, Harness};
use serde_json::Value;

const WORKERS: usize = 4;

#[test]
fn every_phase1_method_has_a_request_fixture() -> Result<()> {
    let mut missing = Vec::new();
    for method in PHASE1_METHODS {
        if !fixtures::request_path(method).is_file() {
            missing.push(*method);
        }
    }
    assert!(
        missing.is_empty(),
        "missing request fixtures for {} Phase-1 method(s): {:?}",
        missing.len(),
        missing
    );
    Ok(())
}

#[test]
fn every_case_targets_a_phase1_method() -> Result<()> {
    for case in load_cases()? {
        assert!(
            PHASE1_METHODS.contains(&case.method.as_str()),
            "{} is not in the Phase-1 method list",
            case.method
        );
    }
    Ok(())
}

/// Every request fixture must parse, name itself correctly, and agree with the
/// manifest. For synthesised cases `cases.json` *is* the source, so the two must
/// not drift.
#[test]
fn every_request_fixture_is_self_consistent() -> Result<()> {
    let cases = load_cases()?;
    assert_eq!(
        cases.len(),
        PHASE1_METHODS.len(),
        "cases.json and PHASE1_METHODS have drifted apart"
    );

    for case in &cases {
        let fixture = load_request(&case.method)?;
        assert_eq!(
            fixture["method"].as_str(),
            Some(case.method.as_str()),
            "{} fixture names a different method",
            case.method
        );
        if let Some(request) = &case.request {
            assert_eq!(
                canonical(&fixture),
                canonical(request),
                "{} fixture no longer matches the synthesised request in cases.json",
                case.method
            );
        }
    }

    // Parses every committed response fixture; each captured case needs one so
    // the stub can answer it.
    let script = load_script()?;
    for case in &cases {
        if case.source == CaseSource::Cli {
            assert!(
                script.get(&case.method).is_some(),
                "no response fixture for {}; the stub cannot answer it",
                case.method
            );
        }
    }
    Ok(())
}

#[test]
fn cli_requests_match_the_golden_fixtures() -> Result<()> {
    let cases: Vec<Case> = load_cases()?
        .into_iter()
        .filter(|case| case.source == CaseSource::Cli)
        .collect();

    // A missing CLI bundle skips the whole sweep with a clear message rather
    // than failing on a machine without Orca installed.
    let probe = Harness::new()?;
    if !probe.cli_available() {
        orca_conformance::cli::skip_cli(&format!(
            "CLI conformance: {}",
            probe.cli().unavailable_reason()
        ))?;
        return Ok(());
    }
    drop(probe);

    let failures: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(cases.len()) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::SeqCst);
                let Some(case) = cases.get(index) else { break };
                if let Err(error) = run_case(case) {
                    failures
                        .lock()
                        .expect("failure list")
                        .push(format!("{}: {error:#}", case.method));
                }
            });
        }
    });

    let failures = failures.into_inner().expect("failure list");
    if !failures.is_empty() {
        bail!(
            "{} of {} conformance case(s) failed:\n{}",
            failures.len(),
            cases.len(),
            failures.join("\n\n")
        );
    }
    Ok(())
}

fn run_case(case: &Case) -> Result<()> {
    let script = build_script(case)?;
    let mut harness = Harness::new()?;
    harness.spawn_stub(script)?;

    let data_dir = harness.data_dir().to_string_lossy().into_owned();
    let argv = resolve_argv(case, &data_dir);
    let env: Vec<(String, String)> = case
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();

    let output = harness.run_cli_with_env(&argv, &env)?;
    if output.exit_code() != Some(case.exit) {
        bail!(
            "expected exit {}, got {:?}\nargv: {argv:?}\nstdout: {}\nstderr: {}",
            case.exit,
            output.exit_code(),
            output.stdout,
            output.stderr
        );
    }

    let recorded = harness.recorded_requests();
    let target = recorded
        .iter()
        .find(|request| request.method == case.method)
        .with_context(|| {
            let seen: Vec<&str> = recorded.iter().map(|r| r.method.as_str()).collect();
            format!("CLI never sent {}; it sent {seen:?}", case.method)
        })?;

    let normaliser = Normaliser::new(harness.data_dir(), harness.cwd());
    let mut actual = target.frame.clone();
    normaliser.request(&mut actual);

    let expected: Value = load_request(&case.method)?;
    if canonical(&actual) != canonical(&expected) {
        bail!(
            "request for {} does not match the fixture\n--- expected ---\n{}\n--- actual ---\n{}",
            case.method,
            serde_json::to_string_pretty(&canonical(&expected))?,
            serde_json::to_string_pretty(&canonical(&actual))?
        );
    }

    Ok(())
}
