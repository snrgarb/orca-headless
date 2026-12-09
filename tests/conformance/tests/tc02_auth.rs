//! TC-02: a request with the wrong auth token is refused and the connection is
//! closed.
//!
//! The error envelope mirrors orcad's `buildError`: `ok:false`, an
//! `unauthorized` code and `_meta.runtimeId`. Closing the connection is the
//! stricter half of TC-02 that orca-rs must implement.

use anyhow::Result;
use orca_conformance::{fixtures, Harness};
use serde_json::json;

#[test]
fn wrong_auth_token_is_unauthorized_and_the_socket_closes() -> Result<()> {
    let mut harness = Harness::new()?;
    harness.spawn_stub(fixtures::load_script()?)?;
    let runtime_file = harness.runtime_file()?;

    let frame = json!({
        "id": "tc02-wrong-token",
        "authToken": "definitely-not-the-token",
        "method": "status.get",
    });
    let (reply, closed) = harness.raw_request(&frame)?;

    assert_eq!(reply["ok"], false, "reply: {reply}");
    assert_eq!(reply["id"], "tc02-wrong-token");
    assert_eq!(reply["error"]["code"], "unauthorized", "reply: {reply}");
    assert_eq!(reply["error"]["message"], "Invalid auth token");
    assert_eq!(
        reply["_meta"]["runtimeId"].as_str(),
        Some(runtime_file.runtime_id.as_str()),
        "error envelopes still carry the runtime id"
    );
    assert!(
        closed,
        "the runtime must close the connection after refusing credentials"
    );

    // An empty token is a different, documented error.
    let missing = json!({
        "id": "tc02-missing-token",
        "authToken": "",
        "method": "status.get",
    });
    let (reply, closed) = harness.raw_request(&missing)?;
    assert_eq!(reply["ok"], false, "reply: {reply}");
    assert_eq!(reply["error"]["code"], "unauthorized", "reply: {reply}");
    assert_eq!(reply["error"]["message"], "Missing auth token");
    assert!(closed, "the runtime must close the connection");

    // Positive control: the real token still works.
    let good = json!({
        "id": "tc02-good-token",
        "authToken": runtime_file.auth_token,
        "method": "status.get",
    });
    let (reply, _) = harness.raw_request(&good)?;
    assert_eq!(reply["ok"], true, "reply: {reply}");
    assert_eq!(
        reply["result"]["runtimeId"].as_str(),
        Some(runtime_file.runtime_id.as_str())
    );

    Ok(())
}
