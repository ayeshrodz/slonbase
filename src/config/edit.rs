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

const BOM: &str = "\u{feff}";

/// What the server would refuse in a file's configuration, beyond what [`super::read`] checks.
pub type Check<'a> = &'a dyn Fn(&Config) -> Result<()>;

/// A config file as it is on disk.
struct Existing {
    /// Without a byte order mark.
    text: String,
    bom: bool,
    /// None for a link: what it leads to isn't what gets replaced.
    metadata: Option<fs::Metadata>,
}

/// What to do about a config file that is a link: writing would replace it with a file.
#[derive(Clone, Copy, PartialEq)]
enum Link {
    Replace,
    Refuse,
}

/// Atomically writes `config` to the config file, with owner-only permissions for a new file
/// (it contains the database password). In a file that exists, only the keys that differ are
/// changed, and its comments, order, owner and permissions stay. A link is replaced, and so
/// is an owner that can't be kept, by the one running, who alone can then read the file.
pub fn save(path: &Path, config: &Config) -> Result<()> {
    let existing = existing(path, Link::Replace)?;
    let body = match &existing {
        Some(existing) => merged(path, &existing.text, config)?,
        None => format!("{HEADER}{}", toml::to_string_pretty(config)?),
    };
    write(path, &body, existing.as_ref(), false)
}

/// Sets `key` in the config file, creating the file if needed. A value the server would refuse
/// is refused, and nothing is written.
pub fn set(path: &Path, key: &Key, value: Value, check: Check) -> Result<()> {
    let existing = existing(path, Link::Refuse)?;
    let mut document = document(path, existing.as_ref())?;
    put(&mut document, key, value)?;
    let mut body = render(&document, existing.as_ref().map_or("", |e| &e.text))?;
    if existing.is_none() {
        body.insert_str(0, HEADER);
    }
    check_text(path, &body, check)?;
    write(path, &body, existing.as_ref(), true)
}

/// Removes `key` from the config file, which gives it its default; the comments around it
/// stay. False when the file doesn't have it.
pub fn unset(path: &Path, key: &Key, check: Check) -> Result<bool> {
    let Some(existing) = existing(path, Link::Refuse)? else {
        return Ok(false);
    };
    // (reports a file that doesn't parse)
    document(path, Some(&existing))?;
    let Some(body) = without(&existing.text, key)? else {
        return Ok(false);
    };
    check_text(path, &body, check)?;
    write(path, &body, Some(&existing), true)?;
    Ok(true)
}

/// Whether `set` could start on this file: it can be read, and it isn't a link.
pub fn check_writable(path: &Path) -> Result<()> {
    existing(path, Link::Refuse).map(drop)
}

/// Whether the file's text sets `key`.
pub fn sets(text: &str, key: &Key) -> bool {
    let (section, name) = key.section_and_key();
    text.parse::<toml::Table>()
        .ok()
        .is_some_and(|table| table.get(section).and_then(|s| s.get(name)).is_some())
}

/// Checks the text a file is about to get, on its own (no flags or environment variables).
fn check_text(path: &Path, text: &str, check: Check) -> Result<()> {
    let file = super::parse(path, text)?;
    let loaded = super::resolve(path, file, Overrides::default())?;
    check(&loaded.effective)
}

fn existing(path: &Path, link: Link) -> Result<Option<Existing>> {
    let context = || format!("failed to read {}", path.display());
    let is_link = match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(context),
        Ok(metadata) => metadata.is_symlink(),
    };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    if link == Link::Refuse {
        if is_link {
            anyhow::bail!(
                "{} is a link: give --config the file it leads to",
                path.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
    }
    let mut file = match options.open(path) {
        // a link that leads nowhere: there is nothing to keep
        Err(err) if is_link && err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        opened => opened.with_context(context)?,
    };
    let metadata = file.metadata().with_context(context)?;
    let mut text = String::new();
    file.read_to_string(&mut text).with_context(context)?;
    let bom = text.starts_with(BOM);
    if bom {
        text.drain(..BOM.len());
    }
    Ok(Some(Existing {
        text,
        bom,
        metadata: (!is_link).then_some(metadata),
    }))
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
    let mut text = text.to_string();
    let mut changed = Vec::new();
    for key in KEYS {
        let (section, name) = key.section_and_key();
        let old = before.get(section).and_then(|s| s.get(name));
        let new = after.get(section).and_then(|s| s.get(name));
        match new {
            _ if old == new => {}
            Some(value) => changed.push((key, value.to_string().parse::<Value>()?)),
            None => {
                if let Some(rest) = without(&text, key)? {
                    text = rest;
                }
            }
        }
    }
    let mut document: DocumentMut = text.parse()?;
    for (key, value) in changed {
        put(&mut document, key, value)?;
    }
    render(&document, &text)
}

/// The text of `document`, which was read from `before`. A file of comments only keeps them
/// at its top: the editor would put what was added above them.
fn render(document: &DocumentMut, before: &str) -> Result<String> {
    let body = document.to_string();
    if before.trim().is_empty() || !before.parse::<toml::Table>()?.is_empty() {
        return Ok(body);
    }
    let added = body.strip_suffix(before).unwrap_or(&body);
    let added = added
        .strip_suffix('\n')
        .filter(|a| a.ends_with('\n'))
        .unwrap_or(added);
    Ok(format!("{}\n\n{added}", before.trim_end()))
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

/// `text` without `key`: its own lines are cut out, so that every comment around them stays.
/// None when the text doesn't set it.
fn without(text: &str, key: &Key) -> Result<Option<String>> {
    let (section, name) = key.section_and_key();
    let parsed = toml_edit::Document::parse(text)?;
    let Some((found, item)) = parsed
        .get(section)
        .and_then(Item::as_table_like)
        .and_then(|table| table.get_key_value(name))
    else {
        return Ok(None);
    };
    if let (Some(key_span), Some(value_span)) = (found.span(), item.span()) {
        let start = text[..key_span.start].rfind('\n').map_or(0, |at| at + 1);
        let before = text[start..key_span.start].trim();
        if before.is_empty() || before.strip_suffix('.') == Some(section) {
            let end = text[value_span.end..]
                .find('\n')
                .map_or(text.len(), |at| value_span.end + at + 1);
            let rest = [&text[..start], &text[end..]].concat();
            return Ok(Some(without_empty_header(&rest, section)));
        }
    }
    // it shares its line with others: in an inline table
    let mut document: DocumentMut = text.parse()?;
    if let Some(table) = document.get_mut(section).and_then(Item::as_table_like_mut) {
        table.remove(name);
    }
    Ok(Some(document.to_string()))
}

/// `text` without the `[section]` line when nothing, not even a comment, is left under it.
fn without_empty_header(text: &str, section: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let header = format!("[{section}]");
    let Some(at) = lines.iter().position(|line| line.trim() == header) else {
        return text.to_string();
    };
    let empty = lines[at + 1..]
        .iter()
        .take_while(|line| !line.trim_start().starts_with('['))
        .all(|line| line.trim().is_empty());
    if !empty {
        return text.to_string();
    }
    // (with the blank line that set it apart)
    let from = at - usize::from(at > 0 && lines[at - 1].trim().is_empty());
    [&lines[..from], &lines[at + 1..]].concat().concat()
}

/// Writes a temp file in the same directory, fsyncs it, then renames it over the file, with
/// the line endings and byte order mark it had. `strict`: fail rather than change the owner.
fn write(path: &Path, body: &str, existing: Option<&Existing>, strict: bool) -> Result<()> {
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
    let mut body = body.to_string();
    if existing.is_some_and(|e| e.text.contains("\r\n")) {
        body = body.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    if existing.is_some_and(|e| e.bom) {
        body.insert_str(0, BOM);
    }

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
        match existing.and_then(|e| e.metadata.as_ref()) {
            Some(old) => {
                let secret = KEYS
                    .iter()
                    .any(|key| key.secret.is_some() && sets(&body, key));
                let kept = keep_owner(&file, old, secret);
                if strict {
                    kept.with_context(|| format!("can't keep the owner of {}", path.display()))?;
                }
            }
            None => take_the_directory_owner(&file, &dir)?,
        }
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
/// doesn't lock the service out of its own config. A file that holds a secret isn't left open
/// to every user of the machine. When the owner can't be given, the file stays 0600.
#[cfg(unix)]
fn keep_owner(file: &fs::File, old: &fs::Metadata, secret: bool) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
    let new = file.metadata()?;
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
    let mode = old.mode() & if secret { 0o770 } else { 0o777 };
    file.set_permissions(fs::Permissions::from_mode(mode))
}

/// A new file created by root belongs to the directory's owner (the service's user).
#[cfg(unix)]
fn take_the_directory_owner(file: &fs::File, dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let dir = fs::metadata(dir)?;
    if dir.uid() != file.metadata()?.uid() {
        // (only root can: anyone else keeps the file)
        let _ = fchown(file, Some(dir.uid()), Some(dir.gid()));
    }
    Ok(())
}
