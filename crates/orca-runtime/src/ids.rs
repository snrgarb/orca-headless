//! Random runtime identity and auth token.

use anyhow::{Context, Result};

/// A fresh runtime id, `rt-` plus 16 random bytes as hex.
pub fn runtime_id() -> Result<String> {
    Ok(format!("rt-{}", random_hex(16)?))
}

/// A fresh auth token: 32 random bytes as hex.
pub fn auth_token() -> Result<String> {
    random_hex(32)
}

/// A stable-per-install identity for `worktree.lineageList`, `inst-` plus 12
/// random bytes as hex.
pub fn installation_id() -> Result<String> {
    Ok(format!("inst-{}", random_hex(12)?))
}

/// A fresh paired-device id, `dev-` plus 12 random bytes as hex.
pub fn device_id() -> Result<String> {
    Ok(format!("dev-{}", random_hex(12)?))
}

/// A fresh repo id. Never starts with `folder:` or `worktree:`, which the CLI
/// gives special meaning.
pub fn repo_id() -> Result<String> {
    Ok(format!("repo-{}", random_hex(8)?))
}

/// A fresh terminal handle: `term_` plus 16 random bytes as hex. The shape the
/// CLI fixtures use, and stable across runtime restarts because it is stored.
pub fn terminal_handle() -> Result<String> {
    Ok(format!("term_{}", random_hex(16)?))
}

/// A fresh pane key, injected as `ORCA_PANE_KEY` so a CLI run inside the
/// terminal can resolve the pane it is in.
pub fn pane_key() -> Result<String> {
    Ok(format!("pane-{}", random_hex(12)?))
}

/// A fresh orca agent session id: `agent_` plus 16 random bytes as hex.
pub fn agent_session_id() -> Result<String> {
    Ok(format!("agent_{}", random_hex(16)?))
}

/// A per-session hook token: 32 random bytes as hex, compared in constant time.
pub fn hook_token() -> Result<String> {
    random_hex(32)
}

/// An orchestration Run id.
pub fn run_id() -> Result<String> {
    Ok(format!("run_{}", random_hex(8)?))
}

/// An orchestration Task id.
pub fn task_id() -> Result<String> {
    Ok(format!("task_{}", random_hex(8)?))
}

/// A worker Dispatch id.
pub fn dispatch_id() -> Result<String> {
    Ok(format!("dispatch_{}", random_hex(8)?))
}

/// An orchestration message id.
pub fn message_id() -> Result<String> {
    Ok(format!("msg_{}", random_hex(8)?))
}

/// A decision-gate id.
pub fn gate_id() -> Result<String> {
    Ok(format!("gate_{}", random_hex(8)?))
}

/// A delivery id.
pub fn delivery_id() -> Result<String> {
    Ok(format!("delivery_{}", random_hex(8)?))
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).context("gather entropy for the runtime identity")?;
    Ok(to_hex(&buffer))
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_ids_have_the_expected_shape() -> Result<()> {
        let handle = terminal_handle()?;
        assert!(handle.starts_with("term_"));
        assert_eq!(handle.len(), 5 + 32);
        assert!(handle[5..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(handle, terminal_handle()?);
        assert!(pane_key()?.starts_with("pane-"));
        assert!(agent_session_id()?.starts_with("agent_"));
        assert_eq!(hook_token()?.len(), 64);
        Ok(())
    }

    #[test]
    fn ids_have_the_expected_shape() -> Result<()> {
        let id = runtime_id()?;
        assert!(id.starts_with("rt-"));
        assert_eq!(id.len(), 3 + 32);
        assert!(id[3..].bytes().all(|b| b.is_ascii_hexdigit()));

        let token = auth_token()?;
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        Ok(())
    }

    #[test]
    fn two_runs_do_not_share_an_identity() -> Result<()> {
        assert_ne!(runtime_id()?, runtime_id()?);
        assert_ne!(auth_token()?, auth_token()?);
        Ok(())
    }
}
