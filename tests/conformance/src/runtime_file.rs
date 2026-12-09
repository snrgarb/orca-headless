use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Name of the discovery file the CLI reads from `ORCA_USER_DATA_PATH`.
pub const RUNTIME_FILE_NAME: &str = "orca-runtime.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transport {
    pub kind: String,
    pub endpoint: String,
}

/// `orca-runtime.json` as written by the runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeFile {
    pub runtime_id: String,
    pub pid: u32,
    pub transports: Vec<Transport>,
    pub auth_token: String,
    pub started_at: String,
}

impl RuntimeFile {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(RUNTIME_FILE_NAME)
    }

    pub fn read(data_dir: &Path) -> std::io::Result<Self> {
        let raw = std::fs::read_to_string(Self::path(data_dir))?;
        serde_json::from_str(&raw).map_err(std::io::Error::other)
    }

    pub fn write(&self, data_dir: &Path) -> std::io::Result<()> {
        let raw = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(Self::path(data_dir), raw)
    }

    /// The unix endpoint the CLI will use.
    pub fn unix_endpoint(&self) -> Option<&str> {
        self.transports
            .iter()
            .find(|t| t.kind == "unix")
            .map(|t| t.endpoint.as_str())
    }
}
