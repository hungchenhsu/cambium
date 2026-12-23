//! The images contain no shell, Python or tar, so this program does what the
//! Compose deployment needs besides the two servers: it initializes the
//! volumes, starts Enroute with the hook key, answers health checks, and
//! streams a volume to and from `scripts/compose_backup.py`.
//!
//! It is not a public interface. The Compose file and the scripts of the same
//! revision are its only callers.

mod initialize;
mod probe;
mod volume;

use std::{ffi::OsString, io, os::unix::process::CommandExt, path::Path, process::Command};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The answer to a check is "no", as opposed to a check that failed.
const NO: i32 = 3;
const USAGE: &str = "usage: ellinden-container initialize | enroute | check-ellinden | \
    connect ADDRESS:PORT | is-empty DIR | list DIR | archive DIR | extract DIR BYTES | \
    begin-restore | finish-restore";

fn main() {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run(&arguments) {
        Ok(true) => {}
        Ok(false) => std::process::exit(NO),
        Err(error) => {
            eprintln!("ellinden-container: {error}");
            std::process::exit(1);
        }
    }
}

fn run(arguments: &[OsString]) -> Result<bool> {
    let words: Vec<&str> = arguments
        .iter()
        .map(|argument| argument.to_str().ok_or(USAGE))
        .collect::<std::result::Result<_, _>>()?;
    match words[..] {
        ["initialize"] => initialize::Deployment::default().initialize()?,
        ["enroute"] => return Err(start_enroute()),
        ["check-ellinden"] => return Ok(probe::requires_a_token("127.0.0.1:8080")),
        ["connect", address] => return probe::accepts_connections(address),
        ["is-empty", directory] => return Ok(volume::is_empty(Path::new(directory))?),
        ["list", directory] => volume::list(Path::new(directory), &mut io::stdout().lock())?,
        ["archive", directory] => volume::archive(Path::new(directory), io::stdout().lock())?,
        ["extract", directory, bytes] => {
            volume::extract(Path::new(directory), io::stdin().lock(), bytes.parse()?)?;
        }
        ["begin-restore"] => initialize::Deployment::default().begin_restore()?,
        ["finish-restore"] => initialize::Deployment::default().finish_restore()?,
        _ => return Err(USAGE.into()),
    }
    Ok(true)
}

/// Replace this process with Enroute. Only the shared hook key is loaded, into
/// the variable that `deploy/enroute.toml` names.
fn start_enroute() -> Box<dyn std::error::Error> {
    let path = initialize::SHARED_KEY;
    match std::fs::read_to_string(path) {
        Ok(key) => Command::new("enroute")
            .args(["--config", "file:///etc/enroute.toml", "serve"])
            .env("ENROUTE_HOOK_SIGNING_KEY", key)
            .exec()
            .into(),
        Err(error) => format!("cannot read {path}: {error}").into(),
    }
}
