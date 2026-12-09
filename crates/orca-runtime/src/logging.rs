//! `tracing` setup.

use anyhow::{bail, Result};
use tracing_subscriber::filter::LevelFilter;

/// Map the config's level name to a filter.
pub fn level_filter(name: &str) -> Result<LevelFilter> {
    match name.to_ascii_lowercase().as_str() {
        "trace" => Ok(LevelFilter::TRACE),
        "debug" => Ok(LevelFilter::DEBUG),
        "info" => Ok(LevelFilter::INFO),
        "warn" | "warning" => Ok(LevelFilter::WARN),
        "error" => Ok(LevelFilter::ERROR),
        "off" => Ok(LevelFilter::OFF),
        other => {
            bail!("unknown logging level {other:?}; use trace, debug, info, warn, error or off")
        }
    }
}

/// Install the global subscriber. Calling it twice (unit tests) is harmless.
pub fn init(level: &str) -> Result<()> {
    let filter = level_filter(level)?;
    let _ = tracing_subscriber::fmt()
        .with_max_level(filter)
        .with_writer(std::io::stderr)
        .try_init();
    Ok(())
}

#[cfg(test)]
pub mod capture {
    //! Capture `tracing` output in-process for the wire-trace secrecy test.

    use std::io::Write;
    use std::sync::{Arc, Mutex, OnceLock};

    use tracing_subscriber::fmt::writer::MakeWriter;

    static INSTALL: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Sink {
        type Writer = Sink;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Install an `info`-level capture subscriber once and return its buffer.
    pub fn logs() -> Arc<Mutex<Vec<u8>>> {
        INSTALL
            .get_or_init(|| {
                let buffer = Arc::new(Mutex::new(Vec::new()));
                let _ = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::INFO)
                    .with_ansi(false)
                    .with_writer(Sink(buffer.clone()))
                    .try_init();
                buffer
            })
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_levels_parse_case_insensitively() -> Result<()> {
        assert_eq!(level_filter("DEBUG")?, LevelFilter::DEBUG);
        assert_eq!(level_filter("info")?, LevelFilter::INFO);
        assert_eq!(level_filter("warning")?, LevelFilter::WARN);
        assert_eq!(level_filter("off")?, LevelFilter::OFF);
        Ok(())
    }

    #[test]
    fn unknown_levels_fail() {
        assert!(level_filter("chatty").is_err());
    }
}
