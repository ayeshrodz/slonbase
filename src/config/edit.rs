//! Writing the config file: `setup` and `slonbase config set` and `unset`.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use toml_edit::{DocumentMut, Item, Table, Value};

use super::keys::{KEYS, Key};
use super::{Config, Overrides};

/// The first lines of a file slonbase creates.
const HEADER: &str =
    "# Written by slonbase. You can edit this file; restart slonbase to apply changes.\n\n";

/// A config file as it is on disk.
struct Existing {
    text: String,
    metadata: fs::Metadata,
}

/// Atomically writes `config` to the config file, with owner-only permissions for a new file
/// (it contains the database password). In a file that exists, only the keys that differ are
/// changed, and its comments, order, owner and permissions stay.
pub fn save(path: &Path, config: &Config) -> Result<()> {
    let existing = existing(path)?;
    let body = match &existing {
        Some(existing) => merged(path, &existing.text, config)?,
        None => format!("{HEADER}{}", toml::to_string_pretty(config)?),
    };
    write(path, &body, existing.as_ref())
}

/// Sets `key` in the config file, creating the file if needed. A value the server would refuse
/// is refused, and nothing is written.
pub fn set(path: &Path, key: &Key, value: Value) -> Result<()> {
    let existing = existing(path)?;
    let mut document = document(path, existing.as_ref())?;
    put(&mut document, key, value)?;
    let mut body = document.to_string();
    if existing.is_none() {
        body.insert_str(0, HEADER);
    }
    check(path, &body)?;
    write(path, &body, existing.as_ref())
}

/// Removes `key` from the config file, which gives it its default. False when the file
/// doesn't have it.
pub fn unset(path: &Path, key: &Key) -> Result<bool> {
    let Some(existing) = existing(path)? else {
        return Ok(false);
    };
    let mut document = document(path, Some(&existing))?;
    if !remove(&mut document, key) {
        return Ok(false);
    }
    let body = document.to_string();
    check(path, &body)?;
    write(path, &body, Some(&existing))?;
    Ok(true)
}

/// Whether the file's text sets `key`.
pub fn sets(text: &str, key: &Key) -> bool {
    let (section, name) = key.section_and_key();
    text.parse::<toml::Table>()
        .ok()
        .is_some_and(|table| table.get(section).and_then(|s| s.get(name)).is_some())
}

/// What the server would refuse at start, beyond what [`super::read`] checks.
pub fn check_values(config: &Config) -> Result<()> {
    let binds = [
        ("server.bind", Some(&config.server.bind)),
        ("server.metrics_bind", config.server.metrics_bind.as_ref()),
    ];
    for (name, bind) in binds {
        if let Some(bind) = bind
            && !bind
                .rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
        {
            anyhow::bail!("{name} must be an address and a port, such as 127.0.0.1:8090");
        }
    }
    let urls = [
        ("database.url", &config.database.url),
        ("database.listen_url", &config.database.listen_url),
        ("server.sql_console_url", &config.server.sql_console_url),
    ];
    for (name, url) in urls {
        // (the parser's message isn't repeated: it may quote the URL)
        if let Some(url) = url
            && url.parse::<tokio_postgres::Config>().is_err()
        {
            anyhow::bail!("{name} must be a PostgreSQL connection URL");
        }
    }
    Ok(())
}

/// Checks the text a file is about to get, on its own (no flags or environment variables).
fn check(path: &Path, text: &str) -> Result<()> {
    let file = super::parse(path, text)?;
    let loaded = super::resolve(path, file, Overrides::default())?;
    check_values(&loaded.effective)
}

fn existing(path: &Path) -> Result<Option<Existing>> {
    let context = || format!("failed to read {}", path.display());
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(context),
        // (writing would replace the link with a file)
        Ok(metadata) if metadata.is_symlink() => anyhow::bail!(
            "{} is a link: give --config the file it leads to",
            path.display()
        ),
        Ok(_) => {}
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).with_context(context)?;
    let metadata = file.metadata().with_context(context)?;
    let mut text = String::new();
    file.read_to_string(&mut text).with_context(context)?;
    Ok(Some(Existing { text, metadata }))
}

fn document(path: &Path, existing: Option<&Existing>) -> Result<DocumentMut> {
    let text = existing.map_or("", |e| e.text.as_str());
    // (a file that doesn't parse is reported as `read` reports it)
    text.parse::<toml::Table>()
        .ok()
        .and_then(|_| text.parse::<DocumentMut>().ok())
        .with_context(|| match super::parse(path, text) {
            Err(err) => format!("{err:#}"),
            Ok(_) => format!("invalid config file {}", path.display()),
        })
}

/// `text` with the keys whose value in `config` differs from the one it gives.
fn merged(path: &Path, text: &str, config: &Config) -> Result<String> {
    let before = toml::Table::try_from(super::parse(path, text)?)?;
    let after = toml::Table::try_from(config)?;
    let mut document: DocumentMut = text.parse()?;
    for key in KEYS {
        let (section, name) = key.section_and_key();
        let old = before.get(section).and_then(|s| s.get(name));
        let new = after.get(section).and_then(|s| s.get(name));
        match new {
            _ if old == new => {}
            Some(value) => put(&mut document, key, value.to_string().parse()?)?,
            None => {
                remove(&mut document, key);
            }
        }
    }
    Ok(document.to_string())
}

fn put(document: &mut DocumentMut, key: &Key, mut value: Value) -> Result<()> {
    let (section, name) = key.section_and_key();
    let table = document
        .entry(section)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .with_context(|| format!("{section} is not a section in this file"))?;
    match table.get_mut(name).and_then(Item::as_value_mut) {
        // (what surrounds the old value stays: a comment after it)
        Some(old) => {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
        None => {
            table.insert(name, Item::Value(value));
        }
    }
    Ok(())
}

fn remove(document: &mut DocumentMut, key: &Key) -> bool {
    let (section, name) = key.section_and_key();
    let Some(table) = document.get_mut(section).and_then(Item::as_table_like_mut) else {
        return false;
    };
    let removed = table.remove(name).is_some();
    // a section left empty goes too, unless a comment belongs to it
    if removed && table.is_empty() && !commented(&document[section]) {
        document.remove(section);
    }
    removed
}

fn commented(section: &Item) -> bool {
    section.as_table().is_some_and(|table| {
        let decor = table.decor();
        [decor.prefix(), decor.suffix()]
            .into_iter()
            .flatten()
            .any(|text| text.as_str().is_none_or(|text| text.contains('#')))
    })
}

/// Writes a temp file in the same directory, fsyncs it, then renames it over the file.
fn write(path: &Path, body: &str, existing: Option<&Existing>) -> Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;

    let file_name = path
        .file_name()
        .context("config path has no file name")?
        .to_string_lossy();
    let tmp_path = dir.join(format!(".{file_name}.tmp-{}", crate::ids::random_id(8)));

    let result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp_path)
            .with_context(|| format!("failed to create {}", tmp_path.display()))?;
        file.write_all(body.as_bytes())?;
        #[cfg(unix)]
        keep_owner(&file, &dir, existing)
            .with_context(|| format!("can't keep the owner of {}", path.display()))?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)
            .with_context(|| format!("failed to write {}", path.display()))?;
        // persist the rename itself
        #[cfg(unix)]
        fs::File::open(&dir)?.sync_all()?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Gives the new file the old one's owner and permissions, so that a change made with `sudo`
/// doesn't lock the service out of its own config.
#[cfg(unix)]
fn keep_owner(file: &fs::File, dir: &Path, existing: Option<&Existing>) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let new = file.metadata()?;
    let Some(old) = existing.map(|e| &e.metadata) else {
        // a new file created by root belongs to the directory's owner (the service's user)
        let dir = fs::metadata(dir)?;
        if dir.uid() != new.uid() {
            let _ = fchown(file, Some(dir.uid()), Some(dir.gid()));
        }
        return Ok(());
    };
    if old.uid() != new.uid() {
        fchown(file, Some(old.uid()), None)?;
    }
    if old.gid() != new.gid()
        && let Err(err) = fchown(file, None, Some(old.gid()))
        // (a group that may read the file must stay the same one)
        && old.mode() & 0o070 != 0
    {
        return Err(err);
    }
    file.set_permissions(old.permissions())
}
