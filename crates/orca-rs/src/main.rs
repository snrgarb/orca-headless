//! The orca-rs CLI: `serve`, `pair`, `devices` and `cutover`.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::json;

mod cutover;
mod rpc;

const USAGE: &str = "\
orca-rs: the lightweight Orca runtime

USAGE:
    orca-rs serve [--data-dir <path>] [--config <toml>] [--refuse-public|--allow-public]
    orca-rs pair [--scope runtime] [--address <ip|host>]
    orca-rs devices list
    orca-rs devices revoke <device-id>
    orca-rs cutover --enable|--disable|--status [--shim-dir <dir>] [--dry-run]

OPTIONS:
    --data-dir <path>   Where orca-runtime.json and the socket go.
                        Defaults to $ORCA_USER_DATA_PATH, else ~/.config/orca-rs.
    --config <toml>     Optional TOML configuration file.
    --refuse-public     Refuse public source addresses on the WebSocket transport
                        (the default; requires a [websocket] config section).
    --allow-public      Allow public source addresses on the WebSocket transport.
    --scope <scope>     Pairing scope; orca-rs supports `runtime` only.
    --address <host>    Advertise this host (IP or hostname) in the pairing link,
                        keeping the runtime's published port.
    --shim-dir <dir>    Cutover shim directory (default ~/.config/orca-rs/cutover/bin).
    --dry-run           Print what `cutover --enable/--disable` would do, write nothing.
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
        Invocation::Pair(options) => pair(options).await,
        Invocation::Devices(command) => devices(command).await,
        Invocation::Cutover(options) => cutover(options),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Serve(ServeOptions),
    Pair(PairOptions),
    Devices(DevicesCommand),
    Cutover(CutoverOptions),
    Help,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ServeOptions {
    data_dir: Option<PathBuf>,
    config: Option<PathBuf>,
    refuse_public: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PairOptions {
    scope: Option<String>,
    address: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum DevicesCommand {
    List,
    Revoke(String),
}

#[derive(Debug, PartialEq, Eq)]
struct CutoverOptions {
    action: CutoverAction,
    shim_dir: Option<PathBuf>,
    dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CutoverAction {
    Enable,
    Disable,
    Status,
}

/// Turn overriding of the stock CLI on or off, or report its state (D7).
fn cutover(options: CutoverOptions) -> Result<()> {
    let home =
        std::env::var_os("HOME").context("HOME is not set; cutover needs your home folder")?;
    let paths = cutover::CutoverPaths::resolve(Path::new(&home), options.shim_dir.as_deref());
    match options.action {
        CutoverAction::Enable => cutover::enable(&paths, options.dry_run),
        CutoverAction::Disable => cutover::disable(&paths, options.dry_run),
        CutoverAction::Status => cutover::status(&paths),
    }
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

/// Ask the running runtime for an offer and print the link the CLI accepts.
async fn pair(options: PairOptions) -> Result<()> {
    let scope = options.scope.as_deref().unwrap_or("runtime");
    if scope == "mobile" {
        bail!("mobile pairing is not available in orca-rs; use --scope runtime");
    }
    if scope != "runtime" {
        bail!("unknown pairing scope {scope:?}; orca-rs supports runtime scope only");
    }
    let mut params = json!({ "scope": scope });
    if let Some(address) = options.address.as_deref() {
        params["address"] = json!(address);
    }
    let mut client = rpc::Client::connect().await?;
    let result = client.call("pairing.createOffer", Some(params)).await?;
    if result.get("available").and_then(serde_json::Value::as_bool) != Some(true) {
        let reason = result
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unavailable");
        let guidance = result
            .get("guidance")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("No further guidance is available.");
        bail!("pairing is unavailable ({reason}). {guidance}");
    }
    let url = result
        .get("pairingUrl")
        .and_then(serde_json::Value::as_str)
        .context("the runtime returned an offer without a pairingUrl")?;
    if std::io::stdout().is_terminal() {
        print_qr(url)?;
    }
    println!("{url}");
    if let Some(endpoint) = result.get("endpoint").and_then(serde_json::Value::as_str) {
        println!("\nThe client will connect to {endpoint}.");
    }
    println!("Treat the link like a password: it grants access to this Orca.");
    Ok(())
}

/// Render `url` as a terminal QR code (double-height half blocks).
fn print_qr(url: &str) -> Result<()> {
    use qrcode::render::unicode;
    use qrcode::QrCode;
    let code = QrCode::new(url.as_bytes()).context("encode the pairing link as a QR code")?;
    println!("{}", code.render::<unicode::Dense1x2>().build());
    Ok(())
}

async fn devices(command: DevicesCommand) -> Result<()> {
    let mut client = rpc::Client::connect().await?;
    match command {
        DevicesCommand::List => {
            let result = client.call("orcaRs.devices.list", None).await?;
            let devices = result
                .get("devices")
                .and_then(serde_json::Value::as_array)
                .context("the runtime returned no device list")?;
            if devices.is_empty() {
                println!("no paired devices");
                return Ok(());
            }
            for device in devices {
                let id = device
                    .get("deviceId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?");
                let name = device
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(escaped_name)
                    .unwrap_or_else(|| "-".to_owned());
                let state =
                    if device.get("revoked").and_then(serde_json::Value::as_bool) == Some(true) {
                        "revoked"
                    } else if device
                        .get("pendingTicket")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                    {
                        "pending-ticket"
                    } else {
                        "active"
                    };
                let created = number(device.get("createdAt"));
                let seen = number(device.get("lastSeenAt"));
                let key = if device
                    .get("hasPublicKey")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                {
                    "key"
                } else {
                    "no-key"
                };
                println!("{id}\t{name}\t{state}\tcreated={created}\tlastSeen={seen}\t{key}");
            }
            Ok(())
        }
        DevicesCommand::Revoke(device_id) => {
            let result = client
                .call(
                    "orcaRs.devices.revoke",
                    Some(json!({ "deviceId": device_id })),
                )
                .await?;
            if result.get("revoked").and_then(serde_json::Value::as_bool) == Some(true) {
                println!("revoked {device_id}");
                Ok(())
            } else {
                bail!("no device {device_id:?} in the registry")
            }
        }
    }
}

/// Escape control characters so a device name can never move the cursor.
///
/// Registration already strips them, but an older registry (or a hand-edited
/// file) may still contain one: escaping at print time is defence in depth.
fn escaped_name(name: &str) -> String {
    let mut escaped = String::with_capacity(name.len());
    for character in name.chars() {
        if is_unsafe_display_char(character) {
            escaped.push_str(&format!("\\u{{{:x}}}", character as u32));
        } else {
            escaped.push(character);
        }
    }
    escaped
}

/// Whether `character` could break a one-line terminal rendering of a name.
///
/// Mirrors the runtime's store-time filter: control characters plus the bidi
/// overrides/isolates, zero-width marks, line/paragraph separators and the BOM.
fn is_unsafe_display_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
        )
}

fn number(value: Option<&serde_json::Value>) -> String {
    value
        .and_then(serde_json::Value::as_i64)
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

fn parse(args: &[String]) -> Result<Invocation> {
    let Some(subcommand) = args.first() else {
        return Ok(Invocation::Help);
    };
    if args[1..]
        .iter()
        .any(|argument| argument == "-h" || argument == "--help")
    {
        return Ok(Invocation::Help);
    }
    match subcommand.as_str() {
        "serve" => parse_serve(&args[1..]).map(Invocation::Serve),
        "pair" => parse_pair(&args[1..]).map(Invocation::Pair),
        "devices" => parse_devices(&args[1..]).map(Invocation::Devices),
        "cutover" => parse_cutover(&args[1..]).map(Invocation::Cutover),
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

fn parse_pair(args: &[String]) -> Result<PairOptions> {
    let mut options = PairOptions::default();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        match argument.as_str() {
            "--scope" => options.scope = Some(next_value(args, &mut index)?),
            "--address" => options.address = Some(next_value(args, &mut index)?),
            other => {
                if let Some(value) = other.strip_prefix("--scope=") {
                    options.scope = Some(value.to_owned());
                } else if let Some(value) = other.strip_prefix("--address=") {
                    options.address = Some(value.to_owned());
                } else {
                    bail!("unknown argument {other:?}\n\n{USAGE}");
                }
            }
        }
        index += 1;
    }
    Ok(options)
}

fn parse_cutover(args: &[String]) -> Result<CutoverOptions> {
    let mut selected: Option<CutoverAction> = None;
    let mut shim_dir = None;
    let mut dry_run = false;
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let action = match argument.as_str() {
            "--enable" => Some(CutoverAction::Enable),
            "--disable" => Some(CutoverAction::Disable),
            "--status" => Some(CutoverAction::Status),
            "--dry-run" => {
                dry_run = true;
                None
            }
            "--shim-dir" => {
                shim_dir = Some(PathBuf::from(next_value(args, &mut index)?));
                None
            }
            other => {
                if let Some(value) = other.strip_prefix("--shim-dir=") {
                    shim_dir = Some(PathBuf::from(value));
                    None
                } else {
                    bail!("unknown argument {other:?}\n\n{USAGE}");
                }
            }
        };
        if let Some(action) = action {
            if selected.is_some() {
                bail!("use exactly one of --enable, --disable or --status");
            }
            selected = Some(action);
        }
        index += 1;
    }
    let action = selected.context("cutover needs --enable, --disable or --status")?;
    Ok(CutoverOptions {
        action,
        shim_dir,
        dry_run,
    })
}

fn parse_devices(args: &[String]) -> Result<DevicesCommand> {
    match args {
        [command] if command == "list" => Ok(DevicesCommand::List),
        [command, device_id] if command == "revoke" && !device_id.is_empty() => {
            Ok(DevicesCommand::Revoke(device_id.clone()))
        }
        [] => bail!("`orca-rs devices` needs `list` or `revoke <device-id>`\n\n{USAGE}"),
        _ => bail!("unknown devices command {:?}\n\n{USAGE}", args.join(" ")),
    }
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
    use super::escaped_name;
    use super::{parse, parse_cutover, CutoverAction, Invocation};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn cutover_needs_exactly_one_action() {
        assert!(parse_cutover(&args(&[])).is_err());
        assert!(parse_cutover(&args(&["--enable", "--status"])).is_err());
        let enable = parse_cutover(&args(&["--enable"])).unwrap();
        assert_eq!(enable.action, CutoverAction::Enable);
        assert!(!enable.dry_run && enable.shim_dir.is_none());
        let status = parse_cutover(&args(&["--status", "--shim-dir=/tmp/s"])).unwrap();
        assert_eq!(status.action, CutoverAction::Status);
        assert_eq!(status.shim_dir.unwrap().to_str(), Some("/tmp/s"));
        let dry = parse_cutover(&args(&["--disable", "--dry-run"])).unwrap();
        assert!(dry.dry_run);
    }

    #[test]
    fn cutover_is_a_subcommand() {
        match parse(&args(&["cutover", "--status"])).unwrap() {
            Invocation::Cutover(options) => {
                assert_eq!(options.action, CutoverAction::Status)
            }
            other => panic!("expected cutover, got {other:?}"),
        }
    }

    #[test]
    fn device_names_cannot_write_control_sequences() {
        assert_eq!(escaped_name("laptop"), "laptop");
        assert_eq!(
            escaped_name("evil\u{1b}[31mred\n"),
            "evil\\u{1b}[31mred\\u{a}"
        );
        assert!(!escaped_name("a\u{7f}b").contains('\u{7f}'));
        // Bidi overrides and separators must not reach the terminal raw either.
        assert_eq!(
            escaped_name("a\u{202e}b\u{2028}c\u{feff}"),
            "a\\u{202e}b\\u{2028}c\\u{feff}"
        );
    }
}
