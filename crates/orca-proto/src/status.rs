//! The `status.get` result.
//!
//! The CLI uses this as its capability and health probe; the field set and
//! names come from the capability matrix, §2.

use serde::{Deserialize, Serialize};

use crate::{MIN_COMPATIBLE_RUNTIME_CLIENT_VERSION, RUNTIME_PROTOCOL_VERSION};

/// Health of the graph the runtime maintains.
pub const GRAPH_STATUS_READY: &str = "ready";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusGetResult {
    /// Must equal the `runtimeId` in `orca-runtime.json`.
    pub runtime_id: String,
    pub graph_status: String,
    pub capabilities: Vec<String>,
    pub runtime_protocol_version: u32,
    pub min_compatible_runtime_client_version: u32,
    pub app_version: String,
    pub machine_name: String,
}

impl StatusGetResult {
    /// A ready status for this build and the given runtime identity.
    pub fn new(
        runtime_id: impl Into<String>,
        machine_name: impl Into<String>,
        capabilities: Vec<String>,
        app_version: impl Into<String>,
    ) -> Self {
        Self {
            runtime_id: runtime_id.into(),
            graph_status: GRAPH_STATUS_READY.to_owned(),
            capabilities,
            runtime_protocol_version: RUNTIME_PROTOCOL_VERSION,
            min_compatible_runtime_client_version: MIN_COMPATIBLE_RUNTIME_CLIENT_VERSION,
            app_version: app_version.into(),
            machine_name: machine_name.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialises_with_the_field_names_the_cli_reads() {
        let result = StatusGetResult::new("rt-1", "host", vec!["x.v1".into()], "1.4.279");
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["runtimeId"], "rt-1");
        assert_eq!(value["graphStatus"], "ready");
        assert_eq!(value["runtimeProtocolVersion"], 3);
        assert_eq!(value["minCompatibleRuntimeClientVersion"], 2);
        assert_eq!(value["appVersion"], "1.4.279");
        assert_eq!(value["machineName"], "host");
        assert_eq!(value["capabilities"], serde_json::json!(["x.v1"]));
    }
}
