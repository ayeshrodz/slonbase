//! The records a truncate gives the after-success hooks, kept off the heap.
//!
//! A truncate that hooks see record by record deletes (and may clear references in) as many
//! records as the collection holds, and the hooks are told of each of them once the transaction
//! commits. Holding them all until then holds the whole collection in memory. A
//! [`ChangeSpool`] takes each change as it is made, as one line of JSON, and keeps the lines in
//! a buffer until they pass [`SPOOL_BUFFER`], when they go to a temporary file. After the
//! commit it is read back, change by change, in the order they were made.
//!
//! The file is created unlinked, next to the backups (not in the system's temporary directory,
//! which is often memory), so it goes with the spool: when it is dropped, because the
//! transaction rolled back, once it was read, or with the process.

use std::collections::HashMap;
use std::io::{self, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};

use crate::collections::model::Collection;
use crate::hooks::Change;
use crate::realtime::Action;

/// How much a spool holds in memory before it writes to its file.
pub(crate) const SPOOL_BUFFER: usize = 1024 * 1024;

#[derive(Serialize)]
struct LineOut<'a> {
    /// The collection, by its place in [`ChangeSpool::collections`].
    c: usize,
    a: &'static str,
    v: &'a Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    o: Option<&'a Map<String, Value>>,
}

#[derive(Deserialize)]
struct LineIn {
    c: usize,
    a: String,
    v: Map<String, Value>,
    #[serde(default)]
    o: Option<Map<String, Value>>,
}

/// Changes made by a transaction, kept as lines of JSON.
pub(crate) struct ChangeSpool {
    /// Where the file is made.
    dir: PathBuf,
    /// The buffer's size at which it is written out.
    limit: usize,
    /// The collections the changes belong to, each once, as the walk saw them.
    collections: Vec<Arc<Collection>>,
    index: HashMap<String, usize>,
    buffer: Vec<u8>,
    file: Option<File>,
    len: usize,
}

impl ChangeSpool {
    /// A spool that writes its file in `dir` (made if it is missing) when it holds more than
    /// [`SPOOL_BUFFER`] bytes.
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self::with_limit(dir, SPOOL_BUFFER)
    }

    fn with_limit(dir: PathBuf, limit: usize) -> Self {
        Self {
            dir,
            limit,
            collections: Vec::new(),
            index: HashMap::new(),
            buffer: Vec::new(),
            file: None,
            len: 0,
        }
    }

    /// How many changes it holds.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Adds a change. The secret fields (password hashes, token keys) are not kept: no hook is
    /// given them.
    pub(crate) async fn push(&mut self, mut change: Change) -> io::Result<()> {
        for field in change.collection.fields.iter().filter(|f| f.is_secret()) {
            change.values.remove(&field.name);
            if let Some(original) = &mut change.original {
                original.remove(&field.name);
            }
        }
        let c = match self.index.get(&change.collection.id) {
            Some(&i) => i,
            None => {
                self.collections.push(change.collection.clone());
                self.index
                    .insert(change.collection.id.clone(), self.collections.len() - 1);
                self.collections.len() - 1
            }
        };
        let a = match change.action {
            Action::Create => "create",
            Action::Update => "update",
            Action::Delete => "delete",
        };
        serde_json::to_writer(
            &mut self.buffer,
            &LineOut {
                c,
                a,
                v: &change.values,
                o: change.original.as_ref(),
            },
        )?;
        self.buffer.push(b'\n');
        self.len += 1;
        if self.buffer.len() >= self.limit {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            tokio::fs::create_dir_all(&self.dir).await?;
            let file = tempfile::tempfile_in(&self.dir)?;
            self.file = Some(File::from_std(file));
        }
        if let Some(file) = &mut self.file {
            file.write_all(&self.buffer).await?;
        }
        self.buffer.clear();
        Ok(())
    }

    /// Writes what is still in memory to the file and waits for it to be on disk, so that a
    /// write that fails (a full disk) fails here, while the transaction can still be rolled
    /// back, and not when the spool is read after the commit. A spool that never wrote a file
    /// has nothing to confirm.
    pub(crate) async fn finish(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            file.write_all(&self.buffer).await?;
            self.buffer.clear();
            file.flush().await?;
            file.sync_data().await?;
        }
        Ok(())
    }

    /// Reads the changes back, in the order they were added.
    pub(crate) async fn into_reader(mut self) -> io::Result<SpoolReader> {
        let source = match self.file.take() {
            Some(mut file) => {
                if !self.buffer.is_empty() {
                    file.write_all(&self.buffer).await?;
                }
                file.flush().await?;
                file.seek(SeekFrom::Start(0)).await?;
                Source::File(BufReader::new(file))
            }
            None => Source::Memory {
                buffer: std::mem::take(&mut self.buffer),
                at: 0,
            },
        };
        Ok(SpoolReader {
            collections: self.collections,
            source,
        })
    }
}

enum Source {
    Memory { buffer: Vec<u8>, at: usize },
    File(BufReader<File>),
}

/// The changes of a [`ChangeSpool`], read one by one.
pub(crate) struct SpoolReader {
    collections: Vec<Arc<Collection>>,
    source: Source,
}

impl SpoolReader {
    /// The next change, or `None` once they have all been read.
    pub(crate) async fn next(&mut self) -> io::Result<Option<Change>> {
        let mut line = String::new();
        let parsed = match &mut self.source {
            Source::Memory { buffer, at } => {
                if *at >= buffer.len() {
                    return Ok(None);
                }
                let end = buffer[*at..]
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(buffer.len(), |p| *at + p);
                let parsed = serde_json::from_slice::<LineIn>(&buffer[*at..end]);
                *at = end + 1;
                parsed
            }
            Source::File(file) => {
                if file.read_line(&mut line).await? == 0 {
                    return Ok(None);
                }
                serde_json::from_str::<LineIn>(&line)
            }
        };
        let line = parsed?;
        let corrupt = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
        let collection = self
            .collections
            .get(line.c)
            .ok_or_else(|| corrupt("a spooled change names an unknown collection"))?;
        let action = match line.a.as_str() {
            "create" => Action::Create,
            "update" => Action::Update,
            "delete" => Action::Delete,
            _ => return Err(corrupt("a spooled change has an unknown action")),
        };
        Ok(Some(Change {
            collection: collection.clone(),
            action,
            values: line.v,
            original: line.o,
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn collection(id: &str, kind: &str) -> Arc<Collection> {
        let c: Collection = serde_json::from_value(json!({
            "id": id,
            "name": id,
            "type": kind,
            "fields": [],
        }))
        .unwrap();
        Arc::new(c)
    }

    fn delete(c: &Arc<Collection>, n: usize) -> Change {
        let Value::Object(values) = json!({
            "id": format!("r{n:014}"),
            "body": "x".repeat(100),
            "ratio": 0.1 + n as f64,
            "meta": { "z": 1, "a": [n, null] },
        }) else {
            unreachable!()
        };
        Change {
            collection: c.clone(),
            action: Action::Delete,
            values,
            original: None,
        }
    }

    async fn read_all(spool: ChangeSpool) -> Vec<Change> {
        let mut reader = spool.into_reader().await.unwrap();
        let mut all = Vec::new();
        while let Some(change) = reader.next().await.unwrap() {
            all.push(change);
        }
        all
    }

    #[tokio::test]
    async fn changes_come_back_in_order_across_a_flush() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (collection("pbc_a", "base"), collection("pbc_b", "base"));
        // a buffer of about three lines: the file is written several times
        let mut spool = ChangeSpool::with_limit(dir.path().to_path_buf(), 400);
        for n in 0..10 {
            let c = if n % 2 == 0 { &a } else { &b };
            spool.push(delete(c, n)).await.unwrap();
        }
        assert_eq!(spool.len(), 10);
        assert!(spool.file.is_some(), "the buffer was written out");
        let all = read_all(spool).await;
        assert_eq!(all.len(), 10);
        for (n, change) in all.iter().enumerate() {
            let expected = delete(&a, n);
            assert_eq!(
                change.collection.id,
                if n % 2 == 0 { "pbc_a" } else { "pbc_b" }
            );
            assert_eq!(change.action, Action::Delete);
            // equal, with the keys in the order they were written
            assert_eq!(
                serde_json::to_string(&change.values).unwrap(),
                serde_json::to_string(&expected.values).unwrap()
            );
        }
        // nothing was left in the directory: the file is unlinked
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_small_spool_never_creates_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-made");
        let c = collection("pbc_a", "base");
        let mut spool = ChangeSpool::new(missing.clone());
        for n in 0..3 {
            spool.push(delete(&c, n)).await.unwrap();
        }
        assert!(spool.file.is_none());
        assert_eq!(read_all(spool).await.len(), 3);
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn secret_fields_are_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let c: Collection = serde_json::from_value(json!({
            "id": "pbc_u",
            "name": "u",
            "type": "auth",
            "fields": [
                { "id": "f1", "name": "password", "type": "password" },
                { "id": "f2", "name": "tokenKey", "type": "text", "hidden": true, "system": true },
                { "id": "f3", "name": "name", "type": "text" },
            ],
        }))
        .unwrap();
        assert!(c.fields.iter().any(|f| f.is_secret()));
        let c = Arc::new(c);
        let Value::Object(values) = json!({
            "id": "u00000000000001",
            "password": "$2a$hash",
            "tokenKey": "key",
            "name": "n",
        }) else {
            unreachable!()
        };
        let mut spool = ChangeSpool::with_limit(dir.path().to_path_buf(), 1);
        spool
            .push(Change {
                collection: c,
                action: Action::Delete,
                values,
                original: None,
            })
            .await
            .unwrap();
        let all = read_all(spool).await;
        let keys: Vec<_> = all[0].values.keys().collect();
        assert!(!keys.contains(&&"password".to_string()), "{keys:?}");
        assert!(!keys.contains(&&"tokenKey".to_string()), "{keys:?}");
        assert!(keys.contains(&&"name".to_string()));
    }

    #[tokio::test]
    async fn the_last_write_is_confirmed_by_finish() {
        let dir = tempfile::tempdir().unwrap();
        let c = collection("pbc_a", "base");
        let mut spool = ChangeSpool::with_limit(dir.path().to_path_buf(), 1 << 20);
        spool.push(delete(&c, 0)).await.unwrap();
        // a file that was made and can't be written to: the buffered change is only found
        // out not to fit when it is written
        let unwritable = std::fs::File::open("/dev/null").unwrap();
        spool.file = Some(File::from_std(unwritable));
        assert!(spool.finish().await.is_err());
    }

    #[tokio::test]
    async fn a_spool_that_cannot_be_written_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let c = collection("pbc_a", "base");
        let mut spool = ChangeSpool::with_limit(file, 1);
        assert!(spool.push(delete(&c, 0)).await.is_err());
    }
}
