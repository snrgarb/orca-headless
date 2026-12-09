//! The `orca-runtime.json` discovery file.

use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Name of the discovery file the CLI reads from `ORCA_USER_DATA_PATH`.
pub const RUNTIME_FILE_NAME: &str = "orca-runtime.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transport {
    pub kind: String,
    pub endpoint: String,
}

/// `orca-runtime.json` as written by the runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    pub fn read(data_dir: &Path) -> io::Result<Self> {
        let raw = std::fs::read_to_string(Self::path(data_dir))?;
        serde_json::from_str(&raw).map_err(io::Error::other)
    }

    /// Write the file atomically: a private temp file in the same directory,
    /// `fsync`, then `rename` over the target.
    ///
    /// The temp file is created with mode 0600 and the mode is re-applied
    /// explicitly so a restrictive umask cannot change it. The caller owns the
    /// directory and is expected to have made it 0700.
    pub fn write_atomic(&self, data_dir: &Path) -> io::Result<()> {
        let target = Self::path(data_dir);
        let raw = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let temp = data_dir.join(format!(
            ".{RUNTIME_FILE_NAME}.tmp.{}.{unique}",
            std::process::id()
        ));

        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(&raw)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, &target)
        })();

        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }

    /// Remove the discovery file, but only when it still belongs to
    /// `runtime_id`; a second instance must never delete the first one's file.
    pub fn remove_if_owner(data_dir: &Path, runtime_id: &str) -> io::Result<bool> {
        let path = Self::path(data_dir);
        match Self::read(data_dir) {
            Ok(file) if file.runtime_id == runtime_id => {
                std::fs::remove_file(path)?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            // A missing file means another instance already cleaned up. Any
            // other failure (an unreadable or malformed file) still leaves the
            // file alone, but the operator should see why.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => {
                tracing::warn!(%error, "could not read orca-runtime.json before removing it");
                Ok(false)
            }
        }
    }

    /// The unix endpoint the CLI will use.
    pub fn unix_endpoint(&self) -> Option<&str> {
        self.transports
            .iter()
            .find(|transport| transport.kind == "unix")
            .map(|transport| transport.endpoint.as_str())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn sample() -> RuntimeFile {
        RuntimeFile {
            runtime_id: "rt-test-1".into(),
            pid: std::process::id(),
            transports: vec![Transport {
                kind: "unix".into(),
                endpoint: "/tmp/example/s.sock".into(),
            }],
            auth_token: "tok-test".into(),
            started_at: "2026-01-01T00:00:00.000Z".into(),
        }
    }

    #[test]
    fn atomic_write_publishes_valid_private_json() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = sample();
        file.write_atomic(dir.path())?;

        let read_back = RuntimeFile::read(dir.path())?;
        assert_eq!(read_back, file);

        let mode = std::fs::metadata(RuntimeFile::path(dir.path()))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "runtime file must be private");

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic write must not leave temp files"
        );
        Ok(())
    }

    #[test]
    fn atomic_write_replaces_an_existing_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut file = sample();
        file.write_atomic(dir.path())?;
        file.auth_token = "tok-rotated".into();
        file.write_atomic(dir.path())?;

        assert_eq!(RuntimeFile::read(dir.path())?.auth_token, "tok-rotated");
        Ok(())
    }

    #[test]
    fn removal_only_touches_the_owner() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        sample().write_atomic(dir.path())?;

        assert!(!RuntimeFile::remove_if_owner(
            dir.path(),
            "rt-someone-else"
        )?);
        assert!(RuntimeFile::path(dir.path()).is_file());

        assert!(RuntimeFile::remove_if_owner(dir.path(), "rt-test-1")?);
        assert!(!RuntimeFile::path(dir.path()).exists());
        Ok(())
    }
}
