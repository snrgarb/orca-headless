//! The machine name `status.get` reports.

/// The host name, without a trailing newline.
pub fn machine_name() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            let name = text.trim();
            if !name.is_empty() {
                return name.to_owned();
            }
        }
    }
    if let Some(name) = std::env::var_os("HOSTNAME") {
        let name = name.to_string_lossy().trim().to_owned();
        if !name.is_empty() {
            return name;
        }
    }
    "orca-rs".to_owned()
}
