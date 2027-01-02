//! `slonbase config`: reading and changing the server's configuration.

use std::io::{BufRead, IsTerminal, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;

use crate::config::keys::{self, KEYS, Key};
use crate::config::{self, Config, Loaded, Overrides, edit};
use crate::db;

#[derive(Subcommand)]
pub(super) enum ConfigAction {
    /// List every setting, its value and where that comes from. Secrets are masked.
    Show,
    /// Print one setting, such as server.bind. A secret is masked.
    Get { key: String },
    /// Change a setting in the config file.
    Set {
        key: String,
        /// The new value. Leave it out for a secret, which is then typed (hidden) or read from
        /// the standard input.
        value: Option<String>,
    },
    /// Remove a setting from the config file, which gives it its default.
    Unset { key: String },
    /// Check the configuration as a start of the server would, without connecting to anything.
    Validate,
}

/// Where the packages keep the config file, and the environment of their service.
const PACKAGED: &str = "/etc/slonbase/config.toml";
const PACKAGED_ENVIRONMENT: &str = "/etc/default/slonbase";
/// The settings the packaged service passes as flags.
const SERVICE_FLAGS: [&str; 5] = [
    "storage.path",
    "backups.path",
    "hooks.dir",
    "migrations.dir",
    "projects.path",
];

/// The config file the commands work on, and whether `--config` or `SLONBASE_CONFIG` named it.
struct Target {
    path: PathBuf,
    named: bool,
}

pub(super) fn run(
    action: ConfigAction,
    config: &Path,
    named: bool,
    overrides: Overrides,
) -> Result<()> {
    let target = Target {
        path: if named {
            config.to_path_buf()
        } else {
            find_file(config)?
        },
        named,
    };
    match action {
        ConfigAction::Show => show(&target, overrides),
        ConfigAction::Get { key } => get(&target, keys::find(&key)?, overrides),
        ConfigAction::Set { key, value } => set(&target, keys::find(&key)?, value, &overrides),
        ConfigAction::Unset { key } => unset(&target, keys::find(&key)?),
        ConfigAction::Validate => validate(&target, overrides),
    }
}

/// The config file to work on when none is named: the one in this folder, or the one where an
/// installer puts it (a package's folder counts even before it has a file).
fn find_file(default: &Path) -> Result<PathBuf> {
    // (one that can't be looked at is still there: reading it says why)
    let there = |path: &Path| !matches!(path.try_exists(), Ok(false));
    if there(default) {
        refuse_another_users(default)?;
        return Ok(default.to_path_buf());
    }
    let packaged = Path::new(PACKAGED);
    if there(packaged) || packaged.parent().is_some_and(Path::is_dir) {
        return Ok(packaged.to_path_buf());
    }
    Ok(std::env::var_os("HOME")
        .map(|home| Path::new(&home).join("slonbase/slonbase.toml"))
        .filter(|path| there(path))
        .unwrap_or_else(|| default.to_path_buf()))
}

/// Run as root, a file that happens to be in the folder may be anyone's: a password written
/// into it would be theirs to read.
#[cfg(unix)]
fn refuse_another_users(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `geteuid` only returns the caller's user
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let owner = std::fs::symlink_metadata(path)?.uid();
    let caller = std::env::var("SUDO_UID")
        .ok()
        .and_then(|id| id.parse().ok());
    if owner != 0 && Some(owner) != caller {
        anyhow::bail!(
            "{} belongs to another user: name it with --config if you mean it",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn refuse_another_users(_path: &Path) -> Result<()> {
    Ok(())
}

/// Says which file is read, and what about it isn't visible from here.
fn announce(target: &Target) {
    let missing = matches!(target.path.try_exists(), Ok(false));
    eprintln!(
        "Config file: {}{}",
        target.path.display(),
        if missing { " (not there yet)" } else { "" }
    );
    if target.path == Path::new(PACKAGED) {
        match std::fs::read_to_string(PACKAGED_ENVIRONMENT) {
            Ok(text) => {
                let names = environment_names(&text);
                if !names.is_empty() {
                    eprintln!(
                        "Note: {PACKAGED_ENVIRONMENT} sets {}; the service uses those over this file.",
                        names.join(", ")
                    );
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => eprintln!(
                "Note: run with sudo to see what {PACKAGED_ENVIRONMENT} sets for the service."
            ),
            Err(_) => {}
        }
    }
}

/// The settings a service's environment file gives (their names, not their values).
fn environment_names(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|line| line.trim().split_once('='))
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("SLONBASE_"))
        .collect()
}

fn load(target: &Target, overrides: Overrides) -> Result<(Loaded, String)> {
    let loaded = config::read(&target.path, overrides)?;
    // (read again for which keys it sets; a file that isn't there sets none)
    let text = std::fs::read_to_string(&target.path).unwrap_or_default();
    Ok((loaded, text))
}

fn show(target: &Target, overrides: Overrides) -> Result<()> {
    let given = keys::overridden(&overrides);
    announce(target);
    let (loaded, text) = load(target, overrides)?;
    let mut out = std::io::stdout().lock();
    for key in KEYS {
        let source = if given.contains(&key.name) {
            "flag or environment"
        } else if edit::sets(&text, key) {
            "file"
        } else {
            "default"
        };
        match key.value(&loaded.effective)? {
            Some(value) => writeln!(out, "{} = {}  # {source}", key.name, key.masked(value))?,
            None => writeln!(out, "{}  # not set", key.name)?,
        }
    }
    if target.path == Path::new(PACKAGED) {
        eprintln!(
            "Note: the packaged service passes {} as flags, which win over this file.",
            SERVICE_FLAGS.join(", ")
        );
    }
    Ok(())
}

fn get(target: &Target, key: &Key, overrides: Overrides) -> Result<()> {
    announce(target);
    let (loaded, _) = load(target, overrides)?;
    let value = key
        .value(&loaded.effective)?
        .with_context(|| format!("{} is not set", key.name))?;
    let mut out = std::io::stdout().lock();
    match key.masked(value) {
        toml::Value::String(text) => writeln!(out, "{text}")?,
        other => writeln!(out, "{other}")?,
    }
    Ok(())
}

fn set(target: &Target, key: &Key, value: Option<String>, overrides: &Overrides) -> Result<()> {
    // before a secret is asked for: which file it goes into, and that it can
    announce(target);
    edit::check_writable(&target.path)?;
    let text = match (key.secret, value) {
        (Some(_), Some(_)) => anyhow::bail!(
            "{} is a secret: leave the value out, then type it or pipe it in, so that it isn't \
             in your shell history or the process list",
            key.name
        ),
        (Some(_), None) => read_secret(key.name)?,
        (None, Some(value)) => value,
        (None, None) => anyhow::bail!("give {} a value", key.name),
    };
    edit::set(&target.path, key, key.parse(&text)?, &check_startup)
        .context("nothing was written")?;
    eprintln!("Set {}. Restart slonbase to apply it.", key.name);
    warn_if_overridden(target, key, overrides);
    Ok(())
}

fn unset(target: &Target, key: &Key) -> Result<()> {
    announce(target);
    if edit::unset(&target.path, key, &check_startup).context("nothing was written")? {
        eprintln!("Removed {}. Restart slonbase to apply it.", key.name);
    } else {
        eprintln!("{} is not in the file: nothing to remove.", key.name);
    }
    Ok(())
}

fn warn_if_overridden(target: &Target, key: &Key, overrides: &Overrides) {
    if keys::overridden(overrides).contains(&key.name) {
        eprintln!(
            "Note: a flag or an environment variable sets {} too, and wins over the file.",
            key.name
        );
    }
    if target.path == Path::new(PACKAGED) && SERVICE_FLAGS.contains(&key.name) {
        eprintln!(
            "Note: the packaged service passes {} as a flag, which wins over the file.",
            key.name
        );
    }
}

/// A secret, typed without being shown, or piped in.
fn read_secret(name: &str) -> Result<String> {
    let stdin = std::io::stdin();
    let typed = stdin.is_terminal();
    let mut line = String::new();
    if typed {
        let hidden = hide_input()?;
        eprint!("{name}: ");
        let read = stdin.lock().read_line(&mut line);
        drop(hidden);
        eprintln!();
        read?;
    } else {
        stdin.lock().read_line(&mut line)?;
    }
    let value = line.trim_end_matches(['\r', '\n']);
    if value.is_empty() {
        anyhow::bail!("no value for {name} was given");
    }
    Ok(value.to_string())
}

/// Stops the terminal showing what is typed, until dropped.
#[cfg(unix)]
fn hide_input() -> Result<impl Drop> {
    struct Restore(libc::termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: standard input, with the settings `tcgetattr` gave for it
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.0) };
        }
    }
    // SAFETY: a `termios` is plain data, which `tcgetattr` fills before it is read
    let mut settings: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: standard input and a `termios` to write to
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut settings) } != 0 {
        return Err(std::io::Error::last_os_error()).context("can't hide the input: pipe it in");
    }
    let restore = Restore(settings);
    settings.c_lflag &= !libc::ECHO;
    // SAFETY: standard input and settings that came from it
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &settings) } != 0 {
        return Err(std::io::Error::last_os_error()).context("can't hide the input: pipe it in");
    }
    Ok(restore)
}

#[cfg(not(unix))]
fn hide_input() -> Result<std::io::Empty> {
    anyhow::bail!("typing a secret isn't supported here: pipe it in")
}

fn validate(target: &Target, overrides: Overrides) -> Result<()> {
    let missing = matches!(target.path.try_exists(), Ok(false));
    if missing && target.named {
        anyhow::bail!("there is no config file at {}", target.path.display());
    }
    announce(target);
    let loaded = config::read(&target.path, overrides)?;
    check_startup(&loaded.effective)?;
    eprintln!("The configuration is valid.");
    Ok(())
}

/// What the server would refuse at start, beyond what [`config::read`] checks: addresses it
/// can't listen on, database URLs it won't connect with, and CA files it can't load.
fn check_startup(config: &Config) -> Result<()> {
    let binds = [
        ("server.bind", Some(&config.server.bind)),
        ("server.metrics_bind", config.server.metrics_bind.as_ref()),
    ];
    for (name, bind) in binds {
        if bind.is_some_and(|bind| !is_address(bind)) {
            anyhow::bail!("{name} must be an address and a port, such as 127.0.0.1:8090");
        }
    }
    let urls = [
        ("database.url", &config.database.url),
        ("database.listen_url", &config.database.listen_url),
        ("server.sql_console_url", &config.server.sql_console_url),
    ];
    for (name, url) in urls {
        if let Some(url) = url {
            db::check_url(url, config.security.key_exchange()).context(name)?;
        }
    }
    db::roots(config.database.ca_file.as_deref()).context("database.ca_file")?;
    if let Some(path) = &config.server.http_ca_file {
        crate::http::certificates(path).context("server.http_ca_file")?;
    }
    Ok(())
}

/// Whether `bind` is a host and a port that can be listened on.
fn is_address(bind: &str) -> bool {
    bind.parse::<SocketAddr>().is_ok()
        || bind.rsplit_once(':').is_some_and(|(host, port)| {
            port.parse::<u16>().is_ok()
                && (host.parse::<IpAddr>().is_ok()
                    || !host.is_empty()
                        && host
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_file_gives_names_only() {
        let text = "# SLONBASE_BIND=x\nRUST_LOG=info\n SLONBASE_BIND=0.0.0.0:80\n\
                    SLONBASE_DATABASE_URL=postgres://u:pw@h/db\n";
        assert_eq!(
            environment_names(text),
            ["SLONBASE_BIND", "SLONBASE_DATABASE_URL"]
        );
    }
}
