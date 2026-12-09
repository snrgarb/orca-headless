//! The orca-rs CLI. OR-02 implements `serve`; later tickets add the rest.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};

const USAGE: &str = "\
orca-rs: the lightweight Orca runtime

USAGE:
    orca-rs serve [--data-dir <path>] [--config <toml>] [--refuse-public|--allow-public]

OPTIONS:
    --data-dir <path>   Where orca-runtime.json and the socket go.
                        Defaults to $ORCA_USER_DATA_PATH, else ~/.config/orca-rs.
    --config <toml>     Optional TOML configuration file.
    --refuse-public     Refuse public source addresses on the WebSocket transport
                        (the default; requires a [websocket] config section).
    --allow-public      Allow public source addresses on the WebSocket transport.
    -h, --help          Print this help.
";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args)? {
        Invocation::Help => {
            print!("{USAGE}");
            Ok(())
        }
        Invocation::Serve(options) => serve(options).await,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Serve(ServeOptions),
    Help,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ServeOptions {
    data_dir: Option<PathBuf>,
    config: Option<PathBuf>,
    refuse_public: Option<bool>,
}

async fn serve(options: ServeOptions) -> Result<()> {
    let mut config =
        orca_runtime::Config::load(options.data_dir.as_deref(), options.config.as_deref())?;
    if let Some(refuse_public) = options.refuse_public {
        config.set_refuse_public(refuse_public);
    }
    orca_runtime::logging::init(&config.logging.level)?;
    orca_runtime::serve(config).await
}

fn parse(args: &[String]) -> Result<Invocation> {
    let Some(subcommand) = args.first() else {
        return Ok(Invocation::Help);
    };
    match subcommand.as_str() {
        "serve" => {
            if args[1..]
                .iter()
                .any(|argument| argument == "-h" || argument == "--help")
            {
                return Ok(Invocation::Help);
            }
            parse_serve(&args[1..]).map(Invocation::Serve)
        }
        "-h" | "--help" | "help" => Ok(Invocation::Help),
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
}

fn parse_serve(args: &[String]) -> Result<ServeOptions> {
    let mut options = ServeOptions::default();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        match argument.as_str() {
            "--data-dir" => {
                options.data_dir = Some(PathBuf::from(next_value(args, &mut index)?));
            }
            "--config" => {
                options.config = Some(PathBuf::from(next_value(args, &mut index)?));
            }
            "--refuse-public" => set_source_policy(&mut options, true)?,
            "--allow-public" => set_source_policy(&mut options, false)?,
            other => {
                if let Some(value) = other.strip_prefix("--data-dir=") {
                    options.data_dir = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--config=") {
                    options.config = Some(PathBuf::from(value));
                } else {
                    bail!("unknown argument {other:?}\n\n{USAGE}");
                }
            }
        }
        index += 1;
    }
    Ok(options)
}

fn next_value(args: &[String], index: &mut usize) -> Result<String> {
    *index += 1;
    let value = args.get(*index).context("an option is missing its value")?;
    Ok(value.clone())
}

/// Set the source-address policy once; passing both flags is a usage error.
fn set_source_policy(options: &mut ServeOptions, refuse_public: bool) -> Result<()> {
    if options.refuse_public.is_some() {
        bail!("use either --refuse-public or --allow-public, not both");
    }
    options.refuse_public = Some(refuse_public);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn serve_parses_both_option_forms() -> Result<()> {
        assert_eq!(
            parse(&args(&[
                "serve",
                "--data-dir",
                "/tmp/d",
                "--config=/tmp/c.toml"
            ]))?,
            Invocation::Serve(ServeOptions {
                data_dir: Some(PathBuf::from("/tmp/d")),
                config: Some(PathBuf::from("/tmp/c.toml")),
                refuse_public: None,
            })
        );
        Ok(())
    }

    #[test]
    fn serve_without_options_uses_defaults() -> Result<()> {
        assert_eq!(
            parse(&args(&["serve"]))?,
            Invocation::Serve(ServeOptions::default())
        );
        Ok(())
    }

    #[test]
    fn source_policy_flags_are_recorded_and_mutually_exclusive() -> Result<()> {
        assert_eq!(
            parse(&args(&["serve", "--refuse-public"]))?,
            Invocation::Serve(ServeOptions {
                refuse_public: Some(true),
                ..ServeOptions::default()
            })
        );
        assert_eq!(
            parse(&args(&["serve", "--allow-public"]))?,
            Invocation::Serve(ServeOptions {
                refuse_public: Some(false),
                ..ServeOptions::default()
            })
        );
        assert!(parse(&args(&["serve", "--refuse-public", "--allow-public"])).is_err());
        Ok(())
    }

    #[test]
    fn no_arguments_and_help_show_usage() -> Result<()> {
        assert_eq!(parse(&[])?, Invocation::Help);
        assert_eq!(parse(&args(&["--help"]))?, Invocation::Help);
        Ok(())
    }

    #[test]
    fn unknown_commands_and_options_fail() {
        assert!(parse(&args(&["bogus"])).is_err());
        assert!(parse(&args(&["serve", "--bogus"])).is_err());
        assert!(parse(&args(&["serve", "--data-dir"])).is_err());
    }
}
