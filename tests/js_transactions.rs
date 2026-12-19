//! `$app.runInTransaction` in a hook: one transaction, rolled back when the function throws.
//! See `setup_flow.rs` for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use axum::http::StatusCode;
use serde_json::json;

use common::*;
use slonbase::config::HooksConfig;

const HOOKS: &str = r#"
function add(app, title) {
  const r = new Record(app.findCollectionByNameOrId("notes"));
  r.set("title", title);
  app.save(r);
}

// saves, then never ends: the hook timeout stops it inside the transaction
routerAdd("POST", "/api/js/spin", (e) => {
  $app.runInTransaction((txApp) => {
    add(txApp, "spin-1");
    for (;;) {}
  });
});

// the error is caught outside the transaction, and the handler goes on writing: the
// transaction has ended at the throw, so only the later save stays
routerAdd("POST", "/api/js/catch-after", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      add(txApp, "catch-1");
      add(txApp, "catch-2");
      throw new Error("stop");
    });
  } catch (_) {}
  add($app, "catch-after");
  e.json(200, { ok: true });
});

// saves, then runs out of memory: the runtime is stopped inside the transaction
routerAdd("POST", "/api/js/oom", (e) => {
  $app.runInTransaction((txApp) => {
    add(txApp, "oom-1");
    const kept = [];
    for (;;) kept.push("x".repeat(1024 * 1024) + kept.length);
  });
});

// holds its transaction (and so a connection) until the test lets go of a lock
routerAdd("POST", "/api/js/hold", (e) => {
  $app.runInTransaction((txApp) => {
    txApp.db().newQuery("SELECT pg_advisory_xact_lock(424246)").execute();
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/tx/{mode}", (e) => {
  const mode = e.request.pathValue("mode");
  try {
    $app.runInTransaction((txApp) => {
      add(txApp, mode + "-1");
      add(txApp, mode + "-2");
      if (mode === "throws") throw new Error("stop");
      if (mode === "nested") {
        try {
          $app.runInTransaction((inner) => {
            add(inner, "nested-3");
            throw new Error("inner");
          });
        } catch (_) {}
      }
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});
"#;

/// More hooks, for the tests of what a call inside the transaction runs and waits for.
const MORE_HOOKS: &str = r#"
// creating the record "B-trigger" saves another row (the one the route's transaction holds)
onRecordCreate((e) => {
  if (e.record.get("title") === "B-trigger") {
    const [a] = $app.findRecordsByFilter("notes", "title != 'B-trigger'", "title", 1, 0);
    a.set("title", a.get("title") + "+hook");
    $app.save(a);
  }
  e.next();
}, "notes");

routerAdd("POST", "/api/js/hook-row", (e) => {
  add($app, "A");
  $app.runInTransaction((txApp) => {
    const [a] = txApp.findRecordsByFilter("notes", "title = 'A'", "", 1, 0);
    a.set("title", "A-locked");
    txApp.save(a);
    add(txApp, "B-trigger");
  });
  e.json(200, { ok: true });
});

// the first call waits for a table the test has locked; what comes after it fails too
routerAdd("POST", "/api/js/wait", (e) => {
  const seen = { first: "", second: "" };
  try {
    $app.runInTransaction((txApp) => {
      try { txApp.findRecordsByFilter("notes", "", "", 1, 0); } catch (err) { seen.first = String(err); }
      try { add(txApp, "after-wait"); } catch (err) { seen.second = String(err); }
    });
  } catch (err) {
    seen.ended = String(err);
    return e.json(400, seen);
  }
  e.json(200, seen);
});

// a record with the note "hook" gets another one, with a file, from its model hook
onRecordCreate((e) => {
  if (e.record.get("note") === "hook") {
    const r = new Record($app.findCollectionByNameOrId("docs"));
    r.set("title", "from-hook");
    r.set("doc", $filesystem.fileFromBytes("hookfile", "hookfile.txt"));
    $app.save(r);
  }
  e.next();
}, "docs");

// the save that runs the hook then fails on the unique index, and is caught
routerAdd("POST", "/api/js/caught-hook-upload", (e) => {
  const docs = $app.findCollectionByNameOrId("docs");
  let caught = "";
  $app.runInTransaction((txApp) => {
    const first = new Record(docs);
    first.set("title", "v");
    first.set("doc", $filesystem.fileFromBytes("first", "first.txt"));
    txApp.save(first);
    const again = new Record(docs);
    again.set("title", "v");
    again.set("note", "hook");
    try { txApp.save(again); } catch (err) { caught = String(err); }
  });
  e.json(200, { caught });
});

// a save that fails on a unique index and is caught, after one that stored a file
routerAdd("POST", "/api/js/caught-upload", (e) => {
  const docs = $app.findCollectionByNameOrId("docs");
  const save = (title, text) => {
    const r = new Record(docs);
    r.set("title", title);
    r.set("doc", $filesystem.fileFromBytes(text, text + ".txt"));
    $app.save(r);
  };
  let caught = "";
  $app.runInTransaction((txApp) => {
    save("u", "first");
    try { save("u", "second"); } catch (err) { caught = String(err); }
  });
  e.json(200, { caught });
});
"#;

/// Hooks for the second round of tests: what a rolled back or ended call leaves behind.
const ROUND2_HOOKS: &str = r#"
// a record made with a file and deleted in one call ("gone"), or made, deleted and made again
// with another file, twice ("again")
routerAdd("POST", "/api/js/doc-versions/{mode}", (e) => {
  const mode = e.request.pathValue("mode");
  try {
    $app.runInTransaction((txApp) => {
      const make = (file) => {
        const r = new Record($app.findCollectionByNameOrId("docs"));
        r.set("id", "versionedrec001");
        r.set("title", "versioned");
        r.set("doc", $filesystem.fileFromBytes(file, file + ".txt"));
        txApp.save(r);
        return r;
      };
      txApp.delete(make("v1"));
      if (mode === "again") {
        txApp.delete(make("v2"));
        make("v3");
      }
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// a collection deleted and made again with the same id, and a record with a file in the new one
routerAdd("POST", "/api/js/recreate-collection", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      const old = txApp.findCollectionByNameOrId("recreated");
      txApp.delete(old);
      txApp.save(new Collection({
        id: old.id,
        name: "recreated",
        type: "base",
        fields: [{ name: "doc", type: "file", maxSelect: 1 }],
      }));
      const r = new Record(txApp.findCollectionByNameOrId("recreated"));
      r.set("doc", $filesystem.fileFromBytes("replacement", "replacement.txt"));
      txApp.save(r);
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// settings that name an asset that doesn't exist
routerAdd("POST", "/api/js/settings-missing-asset", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      const s = txApp.settings();
      s.meta.logo = "noSuchAsset00001";
      txApp.save(s);
    });
  } catch (err) {
    return e.json(400, { message: String(err), data: JSON.stringify(err.data || {}) });
  }
  e.json(200, { ok: true });
});

// a record made, deleted and made again with a file, in a collection (or a file field) that the
// same call makes
routerAdd("POST", "/api/js/made-here-files/{mode}", (e) => {
  const mode = e.request.pathValue("mode");
  try {
    $app.runInTransaction((txApp) => {
      let name = "freshfiles";
      if (mode === "collection") {
        txApp.save(new Collection({
          name,
          type: "base",
          fields: [{ name: "doc", type: "file", maxSelect: 1 }],
        }));
      } else {
        name = "nofilefield";
        const c = txApp.findCollectionByNameOrId(name);
        c.fields.push({ name: "doc", type: "file", maxSelect: 1 });
        txApp.save(c);
      }
      // (the name of the file says the mode: each mode's files are told apart in storage)
      const make = (file) => {
        file = mode + file;
        const r = new Record(txApp.findCollectionByNameOrId(name));
        r.set("id", "recreatedrec001");
        r.set("doc", $filesystem.fileFromBytes(file, file + ".txt"));
        txApp.save(r);
        return r;
      };
      txApp.delete(make("v1"));
      make("v2");
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// a collection saved by a model hook, in a save that then fails (rolled back with it), and a
// collection saved after the call waited for the test to let go of a lock
onRecordCreate((e) => {
  if (e.record.get("note") === "schema-hook") $app.save(new Collection({ name: "hooked_coll" }));
  e.next();
}, "docs");

routerAdd("POST", "/api/js/rolled-back-check", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      const docs = $app.findCollectionByNameOrId("docs");
      const first = new Record(docs);
      first.set("title", "dup");
      txApp.save(first);
      const second = new Record(docs);
      second.set("title", "dup");
      second.set("note", "schema-hook");
      try { txApp.save(second); } catch (_) {}
      txApp.db().newQuery("SELECT pg_advisory_xact_lock(424245)").execute();
      txApp.save(new Collection({ name: "after_rollback" }));
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// a record with a file, made outside any transaction; says the stored name of the file
routerAdd("POST", "/api/js/doc-made", (e) => {
  const r = new Record($app.findCollectionByNameOrId("docs"));
  r.set("id", "reinsertedrec01");
  r.set("title", "reinserted");
  r.set("doc", $filesystem.fileFromBytes("original", "original.txt"));
  $app.save(r);
  e.json(200, { name: r.get("doc") });
});

// the record deleted, and put back by SQL naming the same file: no upload in the call
routerAdd("POST", "/api/js/doc-reinsert/{name}", (e) => {
  const name = e.request.pathValue("name");
  try {
    $app.runInTransaction((txApp) => {
      txApp.delete(txApp.findRecordById("docs", "reinsertedrec01"));
      txApp.db().newQuery("INSERT INTO docs (id, title, doc) VALUES ({:id}, {:title}, {:doc})")
        .bind({ id: "reinsertedrec01", title: "reinserted", doc: name }).execute();
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// SQL that ends the call's own transaction is refused, and the call goes on and commits
routerAdd("POST", "/api/js/sql-commit", (e) => {
  let caught = [];
  $app.runInTransaction((txApp) => {
    txApp.save(doc("kept", "keptfile"));
    for (const sql of ["/* c */ COMMIT", "-- c\n rollback", "Savepoint x", "PREPARE TRANSACTION 'x'"]) {
      try { txApp.db().newQuery(sql).execute(); } catch (err) { caught.push(String(err)); }
    }
  });
  e.json(200, { caught });
});

// a statement that waits for a lock the test holds
routerAdd("POST", "/api/js/lock-wait", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      txApp.db().newQuery("SELECT pg_advisory_xact_lock(424247)").execute();
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// a record with a file, committed at the end of the call
routerAdd("POST", "/api/js/doc-commit", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      const r = new Record($app.findCollectionByNameOrId("docs"));
      r.set("title", "lost");
      r.set("doc", $filesystem.fileFromBytes("lostfile", "lostfile.txt"));
      txApp.save(r);
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

const doc = (title, file) => {
  const r = new Record($app.findCollectionByNameOrId("docs"));
  r.set("title", title);
  if (file) r.set("doc", $filesystem.fileFromBytes(file, file + ".txt"));
  return r;
};

onRecordCreate((e) => {
  const note = e.record.get("note");
  if (note === "nest") {
    // a file that is kept, then a save that fails and is caught
    $app.save(doc("h1", "hookfile"));
    try { $app.save(doc("h1", "dup")); } catch (_) {}
  }
  if (note === "drop") {
    $app.delete($app.findCollectionByNameOrId("other"));
    throw new Error("no");
  }
  if (note === "outer-nest") {
    const n = doc("h3", "nestfile");
    n.set("note", "slow-execute");
    $app.save(n);
  }
  if (note === "slow") {
    $app.save(doc("h2", "slowfile"));
    $app.db().newQuery("SELECT pg_sleep(10)").execute();
  }
  e.next();
}, "docs");

// the file of this save is stored by now; its execute step takes longer than db_wait_seconds
onRecordCreateExecute((e) => {
  if (e.record.get("note") === "slow-execute") {
    $app.db().newQuery("SELECT pg_sleep(10)").execute();
  }
  e.next();
}, "docs");

// the outer save fails on the unique index after a hook's caught failure
routerAdd("POST", "/api/js/nested-failure", (e) => {
  let caught = "";
  $app.runInTransaction((txApp) => {
    txApp.save(doc("v", "first"));
    const again = doc("v");
    again.set("note", "nest");
    try { txApp.save(again); } catch (err) { caught = String(err); }
  });
  e.json(200, { caught });
});

// a hook deletes a collection and throws; the call is caught and the transaction commits
routerAdd("POST", "/api/js/rolled-back-delete", (e) => {
  $app.runInTransaction((txApp) => {
    const r = doc("d");
    r.set("note", "drop");
    try { txApp.save(r); } catch (_) {}
    txApp.save(doc("after-drop"));
  });
  e.json(200, { ok: true });
});

// a hook stores a file, then its next call takes longer than hooks.db_wait_seconds
routerAdd("POST", "/api/js/slow-hook", (e) => {
  $app.runInTransaction((txApp) => {
    const r = doc("s");
    r.set("note", "slow");
    txApp.save(r);
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/slow-nested", (e) => {
  $app.runInTransaction((txApp) => {
    const r = doc("t");
    r.set("note", "outer-nest");
    txApp.save(r);
  });
  e.json(200, { ok: true });
});

// saves the settings as they are
routerAdd("POST", "/api/js/settings-same", (e) => {
  $app.runInTransaction((txApp) => {
    txApp.save(txApp.settings());
  });
  e.json(200, { ok: true });
});

// lowers the number of automatic backups to keep
routerAdd("POST", "/api/js/keep-one", (e) => {
  $app.runInTransaction((txApp) => {
    const s = txApp.settings();
    s.backups.cronMaxKeep = 1;
    txApp.save(s);
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/keep-one-then-throw", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      const s = txApp.settings();
      s.backups.cronMaxKeep = 1;
      txApp.save(s);
      throw new Error("stop");
    });
  } catch (_) {}
  e.json(200, { ok: true });
});

// a token's duration is the one the transaction just set on the collection
routerAdd("POST", "/api/js/token-duration", (e) => {
  let seconds = 0;
  $app.runInTransaction((txApp) => {
    const c = txApp.findCollectionByNameOrId("people");
    c.verificationToken.duration = 123;
    txApp.save(c);
    const u = new Record(c);
    u.set("email", "d@example.com");
    u.setPassword("secret-pass-1");
    txApp.save(u);
    const payload = JSON.parse(atob(u.newVerificationToken().split(".")[1].replace(/-/g, "+").replace(/_/g, "/")));
    seconds = payload.exp - Math.floor(Date.now() / 1000);
  });
  e.json(200, { seconds });
});

// catches the timeout of a statement inside the transaction, and says when
routerAdd("POST", "/api/js/catch-timeout", (e) => {
  let caughtAt = 0;
  let message = "";
  try {
    $app.runInTransaction((txApp) => {
      try {
        txApp.db().newQuery("SELECT pg_sleep(10)").execute();
      } catch (err) {
        caughtAt = Date.now();
        message = String(err);
        // (the callback goes on for a while, so the pool is looked at after the catch)
        while (Date.now() < caughtAt + 400) {}
      }
    });
  } catch (_) {}
  e.json(200, { caughtAt, message });
});

// a record deleted and created again with the same id in one transaction
routerAdd("POST", "/api/js/recreate", (e) => {
  const make = (file) => {
    const r = doc("t-" + file, file);
    r.set("id", "recreated000001");
    return r;
  };
  $app.save(make("old"));
  $app.runInTransaction((txApp) => {
    txApp.delete(txApp.findRecordById("docs", "recreated000001"));
    txApp.save(make("new"));
  });
  e.json(200, { ok: true });
});

// saves two collections, after a pause if asked to
routerAdd("POST", "/api/js/schema-after-pause", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      if (e.request.url.query().get("pause")) {
        // (held until the test lets go of the lock, after the other change was made)
        txApp.db().newQuery("SELECT pg_advisory_xact_lock(424244)").execute();
      }
      txApp.save(new Collection({ name: "staged_first" }));
      txApp.save(new Collection({ name: "staged_second" }));
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// an async function: its writes after an await would run outside the transaction
routerAdd("POST", "/api/js/async-tx", (e) => {
  try {
    $app.runInTransaction(async (txApp) => {
      add(txApp, "async-1");
      await Promise.resolve();
      add(txApp, "async-2");
      throw new Error("late");
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// a plain function that returns a promise: found out after it ran
routerAdd("POST", "/api/js/promise-tx", (e) => {
  try {
    $app.runInTransaction((txApp) => {
      add(txApp, "promise-1");
      return Promise.resolve();
    });
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// a callback with no database call of its own
routerAdd("POST", "/api/js/empty-tx", (e) => {
  try {
    $app.runInTransaction(() => {});
  } catch (err) {
    return e.json(400, { message: String(err) });
  }
  e.json(200, { ok: true });
});

// holds a connection for a while, outside a transaction
routerAdd("POST", "/api/js/sleep-plain", (e) => {
  $app.db().newQuery("SELECT pg_sleep(4)").execute();
  e.json(200, { ok: true });
});

// a hook saves the settings, then fails
onRecordCreate((e) => {
  if (e.record.get("note") === "keep-five-then-fail") {
    const s = $app.settings();
    s.backups.cronMaxKeep = 5;
    $app.save(s);
    throw new Error("no");
  }
  e.next();
}, "docs");

// the first call that saves settings is rolled back; the stored number changes; the next one
// saves the settings as the cache has them (3)
routerAdd("POST", "/api/js/keep-rewind", (e) => {
  $app.runInTransaction((txApp) => {
    const r = doc("k");
    r.set("note", "keep-five-then-fail");
    try { txApp.save(r); } catch (_) {}
    txApp.db().newQuery("UPDATE _slonbase.params SET value = jsonb_set(value, '{cronMaxKeep}', '2') WHERE key = 'settings:backups'").execute();
    txApp.save(txApp.settings());
  });
  e.json(200, { ok: true });
});

// two saves: the first lowers the number, the second puts it back
routerAdd("POST", "/api/js/keep-first-wins", (e) => {
  $app.runInTransaction((txApp) => {
    const s = txApp.settings();
    s.backups.cronMaxKeep = 1;
    txApp.save(s);
    const back = txApp.settings();
    back.backups.cronMaxKeep = 3;
    txApp.save(back);
  });
  e.json(200, { ok: true });
});

// a select field becomes a multiple one
routerAdd("POST", "/api/js/widen", (e) => {
  $app.runInTransaction((txApp) => {
    const c = txApp.findCollectionByNameOrId("picks");
    c.fields.getByName("kind").maxSelect = 3;
    txApp.save(c);
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/truncate", (e) => {
  $app.runInTransaction((txApp) => {
    txApp.db().newQuery("TRUNCATE notes").execute();
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/drop-collection", (e) => {
  $app.runInTransaction((txApp) => {
    txApp.delete(txApp.findCollectionByNameOrId("dropped"));
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/truncate-outside", (e) => {
  $app.db().newQuery("TRUNCATE notes").execute();
  e.json(200, { ok: true });
});

// rows written by SQL, in a transaction and outside one
routerAdd("POST", "/api/js/insert-in-transaction", (e) => {
  $app.runInTransaction((txApp) => {
    txApp.db().newQuery("INSERT INTO notes (id, title) VALUES ('bysql0000000001', 'a')").execute();
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/insert-outside", (e) => {
  $app.db().newQuery("INSERT INTO notes (id, title) VALUES ('bysql0000000002', 'b')").execute();
  e.json(200, { ok: true });
});

// a record saved in the transaction: its password and tokens are read there
routerAdd("POST", "/api/js/new-user", (e) => {
  let result = {};
  $app.runInTransaction((txApp) => {
    const u = new Record(txApp.findCollectionByNameOrId("people"));
    u.set("email", "a@example.com");
    u.setPassword("secret-pass-1");
    txApp.save(u);
    result = {
      right: u.validatePassword("secret-pass-1"),
      wrong: u.validatePassword("other-pass-1"),
      token: u.newVerificationToken().length > 0,
    };
  });
  e.json(200, result);
});
"#;

async fn app_with_hooks(
    tdb: &TestDb,
    pool_size: usize,
    timeout_seconds: u64,
    memory_limit_mb: usize,
) -> (
    std::sync::Arc<slonbase::app::App>,
    String,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    app_with(tdb, HOOKS, pool_size, timeout_seconds, memory_limit_mb, 0).await
}

async fn app_with(
    tdb: &TestDb,
    source: &str,
    pool_size: usize,
    timeout_seconds: u64,
    memory_limit_mb: usize,
    db_wait_seconds: u64,
) -> (
    std::sync::Arc<slonbase::app::App>,
    String,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    app_with_pool(
        tdb,
        source,
        pool_size,
        timeout_seconds,
        memory_limit_mb,
        db_wait_seconds,
        |_| {},
    )
    .await
}

async fn app_with_pool(
    tdb: &TestDb,
    source: &str,
    pool_size: usize,
    timeout_seconds: u64,
    memory_limit_mb: usize,
    db_wait_seconds: u64,
    configure: impl FnOnce(&mut slonbase::config::Overrides),
) -> (
    std::sync::Arc<slonbase::app::App>,
    String,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let hooks_dir = tempfile::tempdir().unwrap();
    std::fs::write(hooks_dir.path().join("main.pb.js"), source).unwrap();
    let mut ext = slonbase::Extensions::default();
    slonbase::js::load(
        &HooksConfig {
            dir: hooks_dir.path().to_path_buf(),
            pool_size,
            watch: false,
            timeout_seconds,
            memory_limit_mb,
            db_wait_seconds,
            ..Default::default()
        },
        &mut ext,
    )
    .await
    .unwrap();
    let (app, token, dir) = ready_app_configured(tdb, ext, configure).await;
    let bearer = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &[("authorization", bearer.as_str())],
        Some(json!({ "name": "notes", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    (app, token, dir, hooks_dir)
}

async fn titles(app: &std::sync::Arc<slonbase::app::App>, token: &str) -> Vec<String> {
    let bearer = format!("Bearer {token}");
    let (_, res) = request(
        app,
        "GET",
        "/api/collections/notes/records?sort=title",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_throw_in_run_in_transaction_rolls_everything_back() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = app_with_hooks(&tdb, 2, 1, 0).await;
    let titles = async || titles(&app, &token).await;

    // two saves, then a throw: neither stays
    let (status, res) = request(&app, "POST", "/api/js/tx/throws", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["message"].as_str().unwrap().contains("stop"), "{res}");
    assert_eq!(titles().await, Vec::<String>::new());

    // no throw: both are saved
    let (status, res) = request(&app, "POST", "/api/js/tx/commits", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(titles().await, ["commits-1", "commits-2"]);

    // an inner call joins the outer transaction: its throw (caught here) leaves the
    // outer one running, and what the inner one saved is kept with it
    let (status, res) = request(&app, "POST", "/api/js/tx/nested", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        titles().await,
        ["commits-1", "commits-2", "nested-1", "nested-2", "nested-3"]
    );

    // the throw caught outside: the transaction has ended there (the rollback is explicit),
    // so the save after it is a write of its own and the two before it are gone
    let (status, res) = request(&app, "POST", "/api/js/catch-after", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        titles().await,
        [
            "catch-after",
            "commits-1",
            "commits-2",
            "nested-1",
            "nested-2",
            "nested-3"
        ]
    );

    // a handler stopped by the hook timeout inside the transaction leaves nothing saved,
    // and the next requests work
    for _ in 0..3 {
        let (status, _) = request(&app, "POST", "/api/js/spin", &[], None).await;
        assert!(
            status.is_server_error() || status.is_client_error(),
            "{status}"
        );
        assert_eq!(titles().await.len(), 6);
    }
    let (status, res) = request(&app, "POST", "/api/js/tx/after", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(titles().await.len(), 8);
}

/// A runtime stopped for running out of memory inside the transaction: the transaction ends
/// with it (the handler-end cleanup, `abandon_hook_tx`), not at the next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_stopped_by_the_memory_limit_leaves_no_transaction_open() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = app_with_hooks(&tdb, 2, 0, 32).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);

    for _ in 0..3 {
        let (status, _) = request(&app, "POST", "/api/js/oom", &[], None).await;
        assert!(status.is_server_error(), "{status}");
        // (the cleanup runs on the runtime's thread right after the answer is made)
        let mut waited = 0;
        let (idle_in_tx, saved) = loop {
            let idle_in_tx: i64 = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database() AND state LIKE 'idle in transaction%'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            let saved = titles(&app, &token).await;
            if (idle_in_tx == 0 && saved.is_empty()) || waited >= 50 {
                break (idle_in_tx, saved);
            }
            waited += 1;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        assert_eq!(idle_in_tx, 0, "a transaction is still open");
        assert_eq!(saved, Vec::<String>::new());
    }
    let (status, _) = request(&app, "GET", "/api/health", &[], None).await;
    assert_eq!(status, StatusCode::OK);
}

/// Hooks' transactions hold connections, so only half the pool may be taken by them at once:
/// the rest wait for a slot (within the hook's timeout, 1 second here) and then fail, and the
/// API keeps answering meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transactions_of_hooks_never_take_the_whole_pool() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // 10 connections, 2 of them for jobs: an API pool of 8, so 4 transactions at once
    let (app, token, _dir, _hooks) =
        app_with_pool(&tdb, HOOKS, 32, 1, 0, 0, |o| o.max_connections = Some(10)).await;
    let most = 4;
    let max = 10;

    // (the transactions that fit wait on this lock, so they stay open until the test is done with
    // what it checks while they are)
    let (gate, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    gate.batch_execute("SELECT pg_advisory_lock(424246)")
        .await
        .unwrap();
    let holders: Vec<_> = (0..most + 4)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { request(&app, "POST", "/api/js/hold", &[], None).await })
        })
        .collect();
    // (until PostgreSQL shows the transactions that fit holding their connections; the rest wait
    // for a slot)
    until_active(&tdb.url, "%pg_advisory_xact_lock(424246)%", most as i64).await;
    let started = std::time::Instant::now();
    for _ in 0..5 {
        assert_eq!(titles(&app, &token).await.len(), 0);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_millis(900),
        "listing records waited for the transactions: {:?}",
        started.elapsed()
    );

    // (the ones that didn't fit are refused after their wait for a slot, 1 second: the ones
    // that did stay open until then, and are let go of after)
    let mut waited = 0;
    while holders.iter().filter(|h| h.is_finished()).count() < 4 {
        assert!(
            waited < 300,
            "the requests that didn't fit were not refused"
        );
        waited += 1;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    gate.batch_execute("SELECT pg_advisory_unlock(424246)")
        .await
        .unwrap();
    let (mut served, mut refused, mut cap) = (0, 0, None);
    for holder in holders {
        let (status, res) = holder.await.unwrap();
        match status {
            StatusCode::OK => served += 1,
            StatusCode::BAD_REQUEST => {
                let message = res["message"].as_str().unwrap();
                assert!(
                    message.contains("Too many $app.runInTransaction calls"),
                    "{res}"
                );
                // "... are running (7 at most at once, ..."
                cap = message
                    .split('(')
                    .nth(1)
                    .and_then(|s| s.split(' ').next())
                    .and_then(|n| n.parse::<usize>().ok());
                refused += 1;
            }
            other => panic!("{other}: {res}"),
        }
    }
    // (the count is the one the message names too)
    assert_eq!(cap, Some(most), "pool max {max}");
    assert_eq!(served, most, "pool max {max}");
    assert_eq!(served + refused, most + 4);

    // the slots are free again
    let (status, res) = request(&app, "POST", "/api/js/tx/commits", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// A model hook of a record saved in a transaction saves a row that the transaction holds
/// locked: its calls run in the transaction, so there is no lock to wait for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_hook_of_a_save_in_a_transaction_does_not_wait_for_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let source = format!("{HOOKS}{MORE_HOOKS}");
    let (app, token, _dir, _hooks) = app_with(&tdb, &source, 4, 0, 0, 0).await;
    let call = tokio::spawn({
        let app = app.clone();
        async move { request(&app, "POST", "/api/js/hook-row", &[], None).await }
    });
    let answered = tokio::time::timeout(std::time::Duration::from_secs(10), call).await;
    let (status, res) = answered
        .expect("the request waits for a row its own transaction holds")
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    // the hook changed the row the transaction had changed, and both were committed
    assert_eq!(titles(&app, &token).await, ["A-locked+hook", "B-trigger"]);
}

/// A call in a transaction that waits longer than `hooks.db_wait_seconds` fails, and ends the
/// transaction: what follows it fails too and nothing is committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_in_a_transaction_is_bound_by_the_database_wait() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let source = format!("{HOOKS}{MORE_HOOKS}");
    let (app, token, _dir, _hooks) = app_with(&tdb, &source, 4, 0, 0, 1).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let table: String = client
        .query_one(
            "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables WHERE tablename = 'notes'",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // the table is locked for a while, as by a long migration or a stuck transaction
    client.batch_execute("BEGIN").await.unwrap();
    client
        .batch_execute(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
        .await
        .unwrap();
    // (let go after a while, so that a call that isn't bound ends late instead of never)
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        client.batch_execute("ROLLBACK").await.unwrap();
    });
    let started = std::time::Instant::now();
    let (status, res) = request(&app, "POST", "/api/js/wait", &[], None).await;
    let waited = started.elapsed();
    release.await.unwrap();

    assert!(
        waited < std::time::Duration::from_secs(4),
        "the call waited {waited:?}: {res}"
    );
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let first = res["first"].as_str().unwrap();
    assert!(first.contains("hooks.db_wait_seconds"), "{res}");
    let second = res["second"].as_str().unwrap();
    assert!(second.contains("rolled back"), "{res}");
    assert!(
        res["ended"].as_str().unwrap().contains("rolled back"),
        "{res}"
    );
    assert_eq!(titles(&app, &token).await, Vec::<String>::new());
    // (the connection went back to the pool and the next call works)
    let (status, res) = request(&app, "POST", "/api/js/tx/after-wait", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// A save that failed and was caught inside the transaction removes the files it stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caught_failed_save_in_a_transaction_removes_its_files() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let source = format!("{HOOKS}{MORE_HOOKS}");
    let (app, token, dir, _hooks) = app_with(&tdb, &source, 2, 0, 0, 0).await;
    let bearer = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &[("authorization", bearer.as_str())],
        Some(json!({
            "name": "docs",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "doc", "type": "file", "maxSelect": 1 },
                { "name": "note", "type": "text" },
            ],
            "indexes": ["CREATE UNIQUE INDEX idx_docs_title ON docs (title)"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (status, res) = request(&app, "POST", "/api/js/caught-upload", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!res["caught"].as_str().unwrap().is_empty(), "{res}");
    let stored = stored_files(&dir);
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(stored[0].contains("first"), "{stored:?}");

    // the file that a model hook of the failed save stored goes with the call
    let (status, res) = request(&app, "POST", "/api/js/caught-hook-upload", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!res["caught"].as_str().unwrap().is_empty(), "{res}");
    let stored = stored_files(&dir);
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert!(stored.iter().all(|f| !f.contains("hookfile")), "{stored:?}");
}

fn stored_files(dir: &tempfile::TempDir) -> Vec<String> {
    let mut stored = Vec::new();
    let mut stack = vec![dir.path().join("storage")];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                stored.push(path.file_name().unwrap().to_string_lossy().to_string());
            }
        }
    }
    stored
}

/// Makes ending the session of a killed transaction slow, in this app only, until it is dropped.
struct SlowKill(std::sync::Arc<slonbase::core::Core>);

impl SlowKill {
    fn start(app: &std::sync::Arc<slonbase::app::App>, ms: u64) -> Self {
        let core = app.core().unwrap();
        core.db()
            .slow_kill_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
        SlowKill(core)
    }
}

impl Drop for SlowKill {
    fn drop(&mut self) {
        self.0
            .db()
            .slow_kill_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Makes the connection of a killed transaction look like one a pooler gave to someone else, in
/// this app only, until it is dropped.
struct ForeignBackend(std::sync::Arc<slonbase::core::Core>);

impl ForeignBackend {
    fn start(app: &std::sync::Arc<slonbase::app::App>) -> Self {
        let core = app.core().unwrap();
        core.db()
            .foreign_backend
            .store(true, std::sync::atomic::Ordering::Relaxed);
        ForeignBackend(core)
    }
}

impl Drop for ForeignBackend {
    fn drop(&mut self) {
        self.0
            .db()
            .foreign_backend
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

async fn collection(
    app: &std::sync::Arc<slonbase::app::App>,
    token: &str,
    body: serde_json::Value,
) {
    let bearer = format!("Bearer {token}");
    let (status, res) = request(
        app,
        "POST",
        "/api/collections",
        &[("authorization", bearer.as_str())],
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// `app_with` for the second round: `docs` (unique titles), `other` and `people`.
async fn round2_app(
    tdb: &TestDb,
    db_wait_seconds: u64,
) -> (
    std::sync::Arc<slonbase::app::App>,
    String,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let source = format!("{HOOKS}{ROUND2_HOOKS}");
    let (app, token, dir, hooks) = app_with(tdb, &source, 4, 0, 0, db_wait_seconds).await;
    collection(
        &app,
        &token,
        json!({
            "name": "docs",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "doc", "type": "file", "maxSelect": 1 },
                { "name": "note", "type": "text" },
            ],
            "indexes": ["CREATE UNIQUE INDEX idx_docs_title ON docs (title)"],
        }),
    )
    .await;
    collection(
        &app,
        &token,
        json!({ "name": "other", "fields": [{ "name": "title", "type": "text" }] }),
    )
    .await;
    collection(&app, &token, json!({ "name": "people", "type": "auth" })).await;
    (app, token, dir, hooks)
}

async fn doc_titles(app: &std::sync::Arc<slonbase::app::App>, token: &str) -> Vec<String> {
    let bearer = format!("Bearer {token}");
    let (_, res) = request(
        app,
        "GET",
        "/api/collections/docs/records?sort=title",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap().to_string())
        .collect()
}

/// A failed call that a hook caught must not leave its savepoint for the rollback of the call
/// that ran the hook to find: what the hook saved goes with the call, row and file alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nested_failure_does_not_make_the_rollback_of_its_parent_incomplete() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/nested-failure", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!res["caught"].as_str().unwrap().is_empty(), "{res}");
    assert_eq!(doc_titles(&app, &token).await, vec!["v".to_string()]);
    let stored = stored_files(&dir);
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(stored[0].contains("first"), "{stored:?}");
}

/// A collection that a rolled back call deleted is still there once the transaction commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_deleted_in_a_rolled_back_call_stays() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/rolled-back-delete", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let bearer = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/other",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/other/records",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        doc_titles(&app, &token).await,
        vec!["after-drop".to_string()]
    );
}

/// Calls `route` (a call whose hook stores a file and then blocks past `hooks.db_wait_seconds`),
/// sees the file in storage while the hook is blocked, and returns what the call answered.
async fn blocked_hook_call(
    app: &std::sync::Arc<slonbase::app::App>,
    dir: &tempfile::TempDir,
    route: &str,
) -> (StatusCode, serde_json::Value) {
    let call = tokio::spawn({
        let app = app.clone();
        let route = route.to_string();
        async move { request(&app, "POST", &route, &[], None).await }
    });
    let mut seen = false;
    while !call.is_finished() {
        if !stored_files(dir).is_empty() {
            seen = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        seen,
        "the upload was never in storage while the hook was blocked"
    );
    call.await.unwrap()
}

/// The files a model hook stored are removed when a later call ends the transaction by taking
/// too long.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timeout_removes_the_files_a_model_hook_stored() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 1).await;
    let (status, res) = blocked_hook_call(&app, &dir, "/api/js/slow-hook").await;
    assert_ne!(status, StatusCode::OK, "{res}");
    assert!(
        res["message"]
            .as_str()
            .unwrap_or_default()
            .contains("hooks.db_wait_seconds"),
        "{res}"
    );
    assert_eq!(doc_titles(&app, &token).await, Vec::<String>::new());
    let stored = stored_files(&dir);
    assert!(stored.is_empty(), "{stored:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timeout_removes_the_files_of_a_nested_call_that_was_dropped() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 1).await;
    let (status, res) = blocked_hook_call(&app, &dir, "/api/js/slow-nested").await;
    assert_ne!(status, StatusCode::OK, "{res}");
    assert!(
        res["message"]
            .as_str()
            .unwrap_or_default()
            .contains("hooks.db_wait_seconds"),
        "{res}"
    );
    assert_eq!(doc_titles(&app, &token).await, Vec::<String>::new());
    let stored = stored_files(&dir);
    assert!(stored.is_empty(), "{stored:?}");
}

/// Saving the settings in a transaction writes only what changed (so nothing, here), as the
/// settings API does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_unchanged_settings_in_a_transaction_changes_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let revision = || async {
        client
            .query_opt(
                "SELECT value::text FROM _slonbase.params WHERE key = 'settingsRevision'",
                &[],
            )
            .await
            .unwrap()
            .map(|row| row.get::<_, String>(0))
    };
    let before = revision().await;
    let (status, res) = request(&app, "POST", "/api/js/settings-same", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(revision().await, before);
}

/// A TRUNCATE in a transaction drops the cached list totals once it commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncate_in_a_transaction_drops_the_cached_totals() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let bearer = format!("Bearer {token}");
    for title in ["one", "two"] {
        let (status, res) = request(
            &app,
            "POST",
            "/api/collections/notes/records",
            &[("authorization", bearer.as_str())],
            Some(json!({ "title": title })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let total = || async {
        let (_, res) = request(
            &app,
            "GET",
            "/api/collections/notes/records",
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        res["totalItems"].as_i64().unwrap()
    };
    assert_eq!(total().await, 2);
    let (status, res) = request(&app, "POST", "/api/js/truncate", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(total().await, 0);
}

/// Rows SQL in a hook writes, in a transaction or outside one, drop the cached totals before the
/// hook answers, also when no event reports them (the realtime trigger of `notes` is off here,
/// so a total that stays is one served from the cache).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_written_by_sql_in_a_hook_drop_the_cached_totals() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("ALTER TABLE slonbase.notes DISABLE TRIGGER _slonbase_realtime")
        .await
        .unwrap();
    let bearer = format!("Bearer {token}");
    let total = || async {
        let (status, res) = request(
            &app,
            "GET",
            "/api/collections/notes/records?perPage=1",
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res["totalItems"].as_i64().unwrap()
    };
    assert_eq!(total().await, 0);
    for (route, expected) in [("insert-in-transaction", 1), ("insert-outside", 2)] {
        let uri = format!("/api/js/{route}");
        let (status, res) = request(&app, "POST", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{route}: {res}");
        assert_eq!(total().await, expected, "{route}");
    }
}

/// The files of a collection deleted in a transaction go once it commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_files_of_a_collection_deleted_in_a_transaction_go() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 0).await;
    collection(
        &app,
        &token,
        json!({
            "id": "droppedcoll001",
            "name": "dropped",
            "fields": [{ "name": "doc", "type": "file", "maxSelect": 1 }],
        }),
    )
    .await;
    let folder = dir.path().join("storage/droppedcoll001/record00000001");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.txt"), b"x").unwrap();
    let (status, res) = request(&app, "POST", "/api/js/drop-collection", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!folder.exists(), "the collection's files go with it");
}

/// Listens on the channel the instances tell each other on, and passes on what is said there.
async fn listen(
    url: &str,
) -> (
    tokio_postgres::Client,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let (client, mut connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .unwrap();
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(message)) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
            if let tokio_postgres::AsyncMessage::Notification(notice) = message {
                let _ = sender.send(notice.payload().to_string());
            }
        }
    });
    client.batch_execute("LISTEN slonbase").await.unwrap();
    (client, receiver)
}

/// Whether `what` is said on the channel within a few seconds.
async fn told(said: &mut tokio::sync::mpsc::UnboundedReceiver<String>, what: &str) -> bool {
    let wait = async {
        while let Some(payload) = said.recv().await {
            if payload == what {
                return true;
            }
        }
        false
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), wait)
        .await
        .unwrap_or(false)
}

/// A TRUNCATE run by SQL in a hook, which the realtime triggers don't see, is told to the other
/// instances once it commits (their cached totals go), in a transaction and outside one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncate_by_sql_in_a_hook_is_told_to_the_other_instances() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (_listening, mut said) = listen(&tdb.url).await;
    for route in ["truncate", "truncate-outside"] {
        let uri = format!("/api/js/{route}");
        let (status, res) = request(&app, "POST", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{route}: {res}");
        assert!(told(&mut said, "counts").await, "{route}");
    }
}

/// A password and tokens are read from the record as the transaction has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_password_and_tokens_of_a_record_saved_in_the_transaction_are_read_there() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/new-user", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res, json!({ "right": true, "wrong": false, "token": true }));
}

/// Lowering `backups.cronMaxKeep` in a transaction deletes the automatic backups beyond it once
/// the transaction commits (and not when it rolls back), as the settings API does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lowering_the_backups_to_keep_in_a_transaction_prunes_them() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir, _hooks) = round2_app(&tdb, 0).await;
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    for n in 1..=3 {
        std::fs::write(
            backups.join(format!("auto_backup_2026010{n}000000.zip")),
            b"x",
        )
        .unwrap();
    }
    // rolled back: nothing is pruned
    let (status, res) = request(&app, "POST", "/api/js/keep-one-then-throw", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 3);
    // committed: pruned
    let (status, res) = request(&app, "POST", "/api/js/keep-one", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let mut left = Vec::new();
    for _ in 0..100 {
        left = std::fs::read_dir(&backups)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        if left.len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(left, vec!["auto_backup_20260103000000.zip".to_string()]);
}

/// A transaction ended by a timeout doesn't leave its statement running on a connection that the
/// pool hands out again: the session is ended, and the next request doesn't wait behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timeout_ends_the_connection_of_the_transaction() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 1).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let started = std::time::Instant::now();
    let (status, res) = request(&app, "POST", "/api/js/slow-hook", &[], None).await;
    assert_ne!(status, StatusCode::OK, "{res}");
    // (the statement sleeps for 10 s)
    let busy = || async {
        client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND pid <> pg_backend_pid()
                   AND ((state = 'active' AND query LIKE '%pg_sleep%') OR state LIKE 'idle in transaction%')
                   AND query NOT LIKE 'LISTEN%'",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    let mut now = busy().await;
    for _ in 0..40 {
        if now == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        now = busy().await;
    }
    assert_eq!(now, 0, "a statement is still running");
    assert_eq!(doc_titles(&app, &token).await, Vec::<String>::new());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
}

/// A token is made with the collection as the transaction has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_follows_the_collection_changed_in_the_transaction() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/token-duration", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let seconds = res["seconds"].as_i64().unwrap_or_default();
    assert!((120..=124).contains(&seconds), "{res}");
}

/// Whether to prune is decided against the settings the transaction read, not the cache of this
/// instance (which may have been updated, or not, by then).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backups_to_keep_are_compared_with_the_stored_settings() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir, _hooks) = round2_app(&tdb, 0).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    // another instance raised the number to 5; this one still has 3
    let changed = client
        .execute(
            "UPDATE _slonbase.params SET value = jsonb_set(value, '{cronMaxKeep}', '5')
             WHERE key = 'settings:backups'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    for n in 1..=5 {
        std::fs::write(
            backups.join(format!("auto_backup_2026010{n}000000.zip")),
            b"x",
        )
        .unwrap();
    }
    // saves the cached settings (3): the stored 5 becomes 3, which keeps three
    let (status, res) = request(&app, "POST", "/api/js/settings-same", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let mut left = 5;
    for _ in 0..100 {
        left = std::fs::read_dir(&backups).unwrap().count();
        if left == 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(left, 3);
}

/// The error of a timed out call isn't given to the callback before the statement is gone from
/// the server: what runs after it is caught finds no session of the database busy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caught_timeout_is_reported_once_the_session_is_gone() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 1).await;
    // (the server is told a moment late, as on a busy one)
    let _slow = SlowKill::start(&app, 400);
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    };
    let watching = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let poller = {
        let watching = watching.clone();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            while watching.load(std::sync::atomic::Ordering::Relaxed) {
                let started = now_ms();
                let busy: i64 = client
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database() AND pid <> pg_backend_pid()
                           AND ((state = 'active' AND query LIKE '%pg_sleep%') OR state LIKE 'idle in transaction%')
                           AND query NOT LIKE 'LISTEN%'",
                        &[],
                    )
                    .await
                    .unwrap()
                    .get(0);
                seen.push((started, busy));
            }
            seen
        })
    };
    let (status, res) = request(&app, "POST", "/api/js/catch-timeout", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // (a moment for the last samples)
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    watching.store(false, std::sync::atomic::Ordering::Relaxed);
    let seen = poller.await.unwrap();
    let caught_at = res["caughtAt"].as_i64().unwrap();
    assert!(caught_at > 0, "{res}");
    // (the session was shown gone, so the error says rolled back)
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("was rolled back"), "{message}");
    assert!(
        seen.iter().any(|(_, busy)| *busy > 0),
        "the statement was never seen running"
    );
    let late: Vec<_> = seen
        .iter()
        // (strictly after: a sample that began in the millisecond of the catch can't tell)
        .filter(|(started, busy)| *started > caught_at && *busy > 0)
        .collect();
    assert!(
        late.is_empty(),
        "still busy after the error was caught at {caught_at}: {late:?}"
    );
}

/// A TCP proxy to a database that counts the connections made through it.
struct CountingProxy {
    url: String,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingProxy {
    async fn start(database_url: &str) -> Self {
        let config: tokio_postgres::Config = database_url.parse().unwrap();
        let tokio_postgres::config::Host::Tcp(host) = &config.get_hosts()[0] else {
            panic!("the test database is reached over TCP");
        };
        let target = format!(
            "{host}:{}",
            config.get_ports().first().copied().unwrap_or(5432)
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxied = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
        // the URL's host (and port, when it has one) replaced: everything else is kept
        let (scheme, rest) = database_url.split_once("://").unwrap();
        let (credentials, rest) = rest.rsplit_once('@').map_or(("", rest), |(c, r)| (c, r));
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let at = if credentials.is_empty() { "" } else { "@" };
        let url = format!("{scheme}://{credentials}{at}{proxied}{}", &rest[end..]);
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = connections.clone();
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let target = target.clone();
                tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(&target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        CountingProxy { url, connections }
    }

    fn connections(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Behind a pooler, the session of a timed-out transaction is ended through the direct
/// connection (`database.listen_url`), not through the pooler, which may be full by the very
/// requests that wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_session_is_ended_through_the_direct_connection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let direct = CountingProxy::start(&tdb.url).await;
    let listen_url = direct.url.clone();
    let source = format!("{HOOKS}{ROUND2_HOOKS}");
    let (app, _token, _dir, _hooks) = app_with_pool(&tdb, &source, 4, 0, 0, 1, |o| {
        o.database_listen_url = Some(listen_url)
    })
    .await;
    // (the listener connects there too, in a task of its own)
    assert!(eventually_true(|| direct.connections() >= 1).await);
    let before = direct.connections();
    let (status, res) = request(&app, "POST", "/api/js/catch-timeout", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("was rolled back"), "{message}");
    assert!(direct.connections() > before, "{message}");
}

/// Waits up to 5 s for `check` to hold.
async fn eventually_true(check: impl Fn() -> bool) -> bool {
    for _ in 0..200 {
        if check() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    false
}

/// When the direct address can't be reached, the session is ended through the pool's address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_session_is_ended_through_the_pool_when_the_direct_address_is_down() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // a port nothing listens on
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (scheme, rest) = tdb.url.split_once("://").unwrap();
    let (credentials, rest) = rest.rsplit_once('@').unwrap();
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let listen_url = format!(
        "{scheme}://{credentials}@127.0.0.1:{closed}{}",
        &rest[end..]
    );
    let source = format!("{HOOKS}{ROUND2_HOOKS}");
    let (app, _token, _dir, _hooks) = app_with_pool(&tdb, &source, 4, 0, 0, 1, |o| {
        o.database_listen_url = Some(listen_url)
    })
    .await;
    let (status, res) = request(&app, "POST", "/api/js/catch-timeout", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("was rolled back"), "{message}");
}

/// When the direct connection signs in as a role that may not end the transaction's session,
/// it is ended through the pool's address, as without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_session_the_direct_role_cant_end_is_ended_through_the_pool() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let role = format!("{}_listener", tdb.name);
    let (admin, connection) = tokio_postgres::connect(&tdb.admin_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'listener-pass'"
        ))
        .await
        .unwrap();
    let (scheme, rest) = tdb.url.split_once("://").unwrap();
    let (_, host) = rest.split_once('@').unwrap();
    let listen_url = format!("{scheme}://{role}:listener-pass@{host}");
    let source = format!("{HOOKS}{ROUND2_HOOKS}");
    let (app, _token, _dir, _hooks) = app_with_pool(&tdb, &source, 4, 0, 0, 1, |o| {
        o.database_listen_url = Some(listen_url)
    })
    .await;
    let (status, res) = request(&app, "POST", "/api/js/catch-timeout", &[], None).await;
    // (the role is the server's, not the test database's: dropped before anything can fail)
    drop(app);
    tdb.drop_db().await;
    admin
        .batch_execute(&format!("DROP ROLE IF EXISTS {role}"))
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("was rolled back"), "{message}");
}

/// When the server isn't shown to have ended the session within the bound, the error says the
/// rollback is not confirmed, rather than that it happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timeout_whose_session_isnt_shown_gone_says_the_rollback_is_unconfirmed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 1).await;
    // (the session is ended too late for the 5 s the callback waits)
    let _slow = SlowKill::start(&app, 6_000);
    let (status, res) = request(&app, "POST", "/api/js/catch-timeout", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("rollback is not confirmed"), "{message}");
    assert!(!message.contains("was rolled back"), "{message}");
    assert!(message.contains("hooks.db_wait_seconds"), "{message}");
}

/// A record deleted and created again with the same id in one transaction keeps the files of the
/// new one; the files of the old one go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_record_created_again_with_its_id_keeps_its_files() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/recreate", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let bearer = format!("Bearer {token}");
    let (_, record) = request(
        &app,
        "GET",
        "/api/collections/docs/records/recreated000001",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    let name = record["doc"].as_str().unwrap().to_string();
    assert!(name.starts_with("new"), "{record}");
    let stored = stored_files(&dir);
    assert_eq!(stored, vec![name], "the files of the record");
}

/// A collection written in a transaction after another change to the collections was installed
/// is refused, and the transaction rolls back; without such a change both collections are saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collection_written_after_the_schema_changed_elsewhere_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    // (nothing changes meanwhile: both are saved)
    let (status, res) = request(&app, "POST", "/api/js/schema-after-pause", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let bearer = format!("Bearer {token}");
    for name in ["staged_first", "staged_second"] {
        let (status, res) = request(
            &app,
            "GET",
            &format!("/api/collections/{name}"),
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
    }
    // (a collection is created through the API while the transaction waits: it holds no lock on
    // the schema yet)
    let (status, res) = request(
        &app,
        "DELETE",
        "/api/collections/staged_second",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = request(
        &app,
        "DELETE",
        "/api/collections/staged_first",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // (the transaction waits for this lock until the other change has been made and installed)
    let (gate, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    gate.batch_execute("SELECT pg_advisory_lock(424244)")
        .await
        .unwrap();
    let running = {
        let app = app.clone();
        tokio::spawn(async move {
            request(
                &app,
                "POST",
                "/api/js/schema-after-pause?pause=1",
                &[],
                None,
            )
            .await
        })
    };
    until_active(&tdb.url, "%pg_advisory_xact_lock(424244)%", 1).await;
    collection(&app, &token, json!({ "name": "elsewhere" })).await;
    gate.batch_execute("SELECT pg_advisory_unlock(424244)")
        .await
        .unwrap();
    let (status, res) = running.await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("collections were changed"), "{message}");
    // (rolled back: neither collection of the transaction exists, the other change does)
    for (name, expected) in [
        ("staged_first", StatusCode::NOT_FOUND),
        ("staged_second", StatusCode::NOT_FOUND),
        ("elsewhere", StatusCode::OK),
    ] {
        let (status, res) = request(
            &app,
            "GET",
            &format!("/api/collections/{name}"),
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(status, expected, "{name}: {res}");
    }
}

/// A writer on the schema that holds its lock and has not committed yet (another instance, whose
/// commit this one has not been told of) is waited for, and what it commits is seen: the
/// collection of the transaction isn't written over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collection_write_waits_for_the_schema_lock_and_sees_what_was_committed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let bearer = format!("Bearer {token}");
    collection(&app, &token, json!({ "name": "elsewhere" })).await;

    // another writer: it holds the schema lock, and changes a collection without this instance
    // being told
    let (mut other, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let writer = other.transaction().await.unwrap();
    writer
        .execute(
            "SELECT pg_advisory_xact_lock($1)",
            &[&slonbase::migrations::SCHEMA_LOCK_KEY],
        )
        .await
        .unwrap();
    let changed = writer
        .execute(
            "UPDATE _slonbase.collections
             SET data = jsonb_set(data, '{listRule}', '\"@request.auth.id != \'\'\"')
             WHERE data->>'name' = 'elsewhere'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);

    let running = {
        let app = app.clone();
        tokio::spawn(
            async move { request(&app, "POST", "/api/js/schema-after-pause", &[], None).await },
        )
    };
    // (it waits for the lock: nothing it has seen of the collections tells it of the change)
    until_active(&tdb.url, "%pg_advisory_xact_lock%", 1).await;
    writer.commit().await.unwrap();
    let (status, res) = running.await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("collections were changed"), "{message}");
    for name in ["staged_first", "staged_second"] {
        let (status, res) = request(
            &app,
            "GET",
            &format!("/api/collections/{name}"),
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {res}");
    }
    tdb.drop_db().await;
}

/// An async function is refused: it would commit at its first await, and run the rest outside.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_async_function_in_run_in_transaction_is_refused_and_rolled_back() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/async-tx", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(
        message.contains("expects a synchronous function"),
        "{message}"
    );
    // (refused before it ran: neither the save before the first await nor the one after it, which
    // would run later as the promise's own, was made)
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let kept = titles(&app, &token).await;
    assert!(!kept.iter().any(|t| t.starts_with("async-")), "{kept:?}");

    // a plain function that returns a promise has run by the time that is seen: rolled back
    let (status, res) = request(&app, "POST", "/api/js/promise-tx", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(
        message.contains("expects a synchronous function"),
        "{message}"
    );
    let kept = titles(&app, &token).await;
    assert!(!kept.contains(&"promise-1".to_string()), "{kept:?}");
}

/// Waits until PostgreSQL shows `count` statements with `text` active (a bound of a few seconds).
async fn until_active(url: &str, text: &str, count: i64) {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut seen = 0i64;
    for _ in 0..400 {
        seen = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND state = 'active'
                   AND query LIKE $1 AND pid <> pg_backend_pid()",
                &[&format!("%{text}%")],
            )
            .await
            .unwrap()
            .get(0);
        if seen == count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{seen} of {count} statements with {text} became active");
}

/// The connection of a transaction that timed out is out of the pool when the callback catches
/// the error, even while the server is slow to end its session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_connection_is_out_of_the_pool_before_the_callback_goes_on() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 1).await;
    let _slow = SlowKill::start(&app, 6_000);
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    };
    // (the connections in use, sampled while the request runs)
    let watching = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let poller = {
        let (watching, core) = (watching.clone(), app.core().unwrap());
        tokio::spawn(async move {
            let mut seen = Vec::new();
            while watching.load(std::sync::atomic::Ordering::Relaxed) {
                let status = core.db().status();
                seen.push((now_ms(), status.size - status.available));
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            seen
        })
    };
    let (status, res) = request(&app, "POST", "/api/js/catch-timeout", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    watching.store(false, std::sync::atomic::Ordering::Relaxed);
    let seen = poller.await.unwrap();
    let caught_at = res["caughtAt"].as_i64().unwrap();
    assert!(
        seen.iter().any(|(_, in_use)| *in_use > 0),
        "the connection was never seen in use"
    );
    // (the server is still told late: what ends the session waits 6 s, the callback 5 s.) A
    // connection is used briefly after the catch (the request is logged, say); the one of the
    // transaction, still held, would show in use in every sample until the session is ended.
    let after: Vec<_> = seen.iter().filter(|(at, _)| *at > caught_at).collect();
    // (the callback held on for 400 ms after the catch: samples every 5 ms were taken meanwhile)
    assert!(
        after.len() >= 10,
        "only {} samples after the error was caught at {caught_at}",
        after.len()
    );
    let busy = after.iter().filter(|(_, in_use)| *in_use > 0).count();
    assert!(
        busy * 2 <= after.len(),
        "a connection was in use in {busy} of {} samples after the error was caught at {caught_at}",
        after.len()
    );
}

/// With every connection in use the session of a timed out transaction is still ended, from a
/// connection of its own, and the error says it was rolled back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_session_is_ended_when_the_pool_is_full() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let source = format!("{HOOKS}{ROUND2_HOOKS}");
    let (app, _token, _dir, _hooks) =
        app_with_pool(&tdb, &source, 4, 0, 0, 2, |o| o.max_connections = Some(3)).await;
    let timed = {
        let app = app.clone();
        tokio::spawn(async move { request(&app, "POST", "/api/js/catch-timeout", &[], None).await })
    };
    until_active(&tdb.url, "%pg_sleep(10)", 1).await;
    let mut sleeps: Vec<_> = (0..2)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(
                async move { request(&app, "POST", "/api/js/sleep-plain", &[], None).await },
            )
        })
        .collect();
    until_active(&tdb.url, "%pg_sleep(4)", 2).await;
    // one more request waits for a connection: it takes the one the timed out transaction gives
    // up, so the cleanup finds the pools full
    sleeps.push({
        let app = app.clone();
        tokio::spawn(async move { request(&app, "POST", "/api/js/sleep-plain", &[], None).await })
    });
    for _ in 0..400 {
        if app.core().unwrap().db().status().waiting > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        app.core().unwrap().db().status().waiting > 0,
        "no request is waiting for a connection"
    );
    let (status, res) = timed.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("was rolled back"), "{message}");
    for sleep in sleeps {
        sleep.await.unwrap();
    }
}

/// A callback that makes no database call doesn't wait for a connection past
/// `hooks.db_wait_seconds`: its commit is bound by it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_waiting_for_a_connection_is_bound_by_the_database_wait() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let source = format!("{HOOKS}{ROUND2_HOOKS}");
    let (app, _token, _dir, _hooks) =
        app_with_pool(&tdb, &source, 4, 0, 0, 1, |o| o.max_connections = Some(3)).await;
    let sleeps: Vec<_> = (0..3)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(
                async move { request(&app, "POST", "/api/js/sleep-plain", &[], None).await },
            )
        })
        .collect();
    until_active(&tdb.url, "%pg_sleep(4)", 3).await;
    let started = std::time::Instant::now();
    let (status, res) = request(&app, "POST", "/api/js/empty-tx", &[], None).await;
    let took = started.elapsed();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res} after {took:?}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("hooks.db_wait_seconds"), "{message}");
    assert!(message.contains("was rolled back"), "{message}");
    assert!(
        took < std::time::Duration::from_millis(3000),
        "took {took:?}"
    );
    for sleep in sleeps {
        sleep.await.unwrap();
    }
}

/// A commit cut short after COMMIT was sent is reported as not known, never as rolled back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_cut_short_is_reported_as_not_known() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 1).await;
    // (the commit runs a deferred trigger that takes 3 s)
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let table: String = client
        .query_one(
            "SELECT quote_ident(table_schema) || '.' || quote_ident(table_name)
             FROM information_schema.tables WHERE table_name = 'notes' AND table_type = 'BASE TABLE'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    client
        .batch_execute(&format!(
            "CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN PERFORM pg_sleep(3); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER slow_commit AFTER INSERT ON {table}
               DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_commit();"
        ))
        .await
        .unwrap();
    let (status, res) = request(&app, "POST", "/api/js/tx/commits", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("hooks.db_wait_seconds"), "{message}");
    assert!(message.contains("not known"), "{message}");
    assert!(!message.contains("was rolled back"), "{message}");
}

/// A commit that waits (for a lock, in a deferred trigger) ends the call at its time limit,
/// instead of holding the call until the lock is released: the outcome is not known, and the
/// session is not ended (COMMIT was sent: the connection is only dropped).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_waiting_for_a_lock_ends_with_the_time_limit() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 1).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let table: String = client
        .query_one(
            "SELECT quote_ident(table_schema) || '.' || quote_ident(table_name)
             FROM information_schema.tables WHERE table_name = 'notes' AND table_type = 'BASE TABLE'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    client
        .batch_execute(&format!(
            "CREATE FUNCTION stuck_commit() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN PERFORM pg_advisory_xact_lock(424242); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER stuck_commit AFTER INSERT ON {table}
               DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION stuck_commit();
             SELECT pg_advisory_lock(424242);"
        ))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let request = request(&app, "POST", "/api/js/tx/commits", &[], None);
    let answered = tokio::time::timeout(std::time::Duration::from_secs(8), request).await;
    let took = started.elapsed();
    // (the lock is held until here: an answer before it is not the lock's release)
    let waiting: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND wait_event = 'advisory' AND pid <> pg_backend_pid()",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    client
        .batch_execute("SELECT pg_advisory_unlock(424242)")
        .await
        .unwrap();
    let (status, res) = answered.unwrap_or_else(|_| panic!("no answer in {took:?}"));
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res} after {took:?}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("not known"), "{message}");
    assert!(
        took < std::time::Duration::from_secs(5),
        "took {took:?}: {message}"
    );
    // (the session that sent COMMIT was left alone: it still waited for the lock)
    assert_eq!(waiting, 1, "{message}");
}

/// `url` with the host and port of its authority (after any credentials, before the path and
/// the options) replaced by `address`; nothing else in it is touched. A port left out is the
/// default one.
fn url_through(url: &str, address: std::net::SocketAddr) -> String {
    let (scheme, rest) = url.split_once("://").expect("a url with a scheme");
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let credentials = authority.rfind('@').map_or("", |at| &authority[..=at]);
    format!("{scheme}://{credentials}{address}{tail}")
}

#[test]
fn the_relay_url_replaces_only_the_host_and_port() {
    let address: std::net::SocketAddr = "127.0.0.1:6000".parse().unwrap();
    for (url, expected) in [
        (
            "postgres://postgres:127.0.0.1@127.0.0.1:55432/db",
            "postgres://postgres:127.0.0.1@127.0.0.1:6000/db",
        ),
        (
            "postgres://u:p@localhost/db?host=localhost:5432&sslmode=disable",
            "postgres://u:p@127.0.0.1:6000/db?host=localhost:5432&sslmode=disable",
        ),
        ("postgres://localhost", "postgres://127.0.0.1:6000"),
    ] {
        assert_eq!(url_through(url, address), expected);
    }
}

/// A TCP relay to the database that can drop every connection it holds, as a network failure
/// would: no answer reaches the server's client, which doesn't know what the server did.
struct CutRelay {
    address: std::net::SocketAddr,
    cut: std::sync::Arc<tokio::sync::Notify>,
}

impl CutRelay {
    async fn start(to: std::net::SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let cut = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = cut.clone();
        tokio::spawn(async move {
            while let Ok((mut from, _)) = listener.accept().await {
                let cut = signal.clone();
                tokio::spawn(async move {
                    let Ok(mut onward) = tokio::net::TcpStream::connect(to).await else {
                        return;
                    };
                    let cut = cut.notified();
                    tokio::select! {
                        _ = cut => {}
                        _ = tokio::io::copy_bidirectional(&mut from, &mut onward) => {}
                    }
                });
            }
        });
        CutRelay { address, cut }
    }

    fn cut(&self) {
        self.cut.notify_waiters();
    }
}

/// A commit whose answer never arrives (the connection fails after COMMIT was sent) is not
/// known to have failed: the files of the records it may have committed stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_whose_answer_is_lost_keeps_the_files() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let config: tokio_postgres::Config = tdb.url.parse().unwrap();
    let port = config.get_ports()[0];
    // (the host as the url names it: an address, or a name such as localhost)
    let host = match &config.get_hosts()[0] {
        tokio_postgres::config::Host::Tcp(host) => host.clone(),
        other => panic!("a TCP host is needed: {other:?}"),
    };
    // (the first address the server answers on: a name may resolve to several, such as ::1 and
    // 127.0.0.1, and the server listen on one of them only)
    let mut target = None;
    for address in tokio::net::lookup_host((host.as_str(), port))
        .await
        .unwrap()
    {
        if tokio::net::TcpStream::connect(address).await.is_ok() {
            target = Some(address);
            break;
        }
    }
    let target = target.expect("no address of the database host answers");
    let relay = CutRelay::start(target).await;
    let through = tdb.through(url_through(&tdb.url, relay.address));
    assert_ne!(through.url, tdb.url);
    let (app, _token, dir, _hooks) = round2_app(&through, 0).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(
            "CREATE FUNCTION stuck_commit() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN PERFORM pg_advisory_xact_lock(424243); RETURN NULL; END $$;
             SELECT pg_advisory_lock(424243);",
        )
        .await
        .unwrap();
    let table: String = client
        .query_one(
            "SELECT quote_ident(table_schema) || '.' || quote_ident(table_name)
             FROM information_schema.tables WHERE table_name = 'docs' AND table_type = 'BASE TABLE'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    client
        .batch_execute(&format!(
            "CREATE CONSTRAINT TRIGGER stuck_commit AFTER INSERT ON {table}
               DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION stuck_commit();"
        ))
        .await
        .unwrap();
    let running = {
        let app = app.clone();
        tokio::spawn(async move { request(&app, "POST", "/api/js/doc-commit", &[], None).await })
    };
    // (COMMIT is sent, and waits in the trigger; then the network fails)
    until_active(&tdb.url, "COMMIT", 1).await;
    relay.cut();
    let (status, res) = running.await.unwrap();
    // (the callback caught the error and answered with it)
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("not known"), "{message}");
    let stored = stored_files(&dir);
    assert!(stored.iter().any(|f| f.contains("lostfile")), "{stored:?}");
    // (the server goes on: the row is committed once the lock is let go, and its file is there)
    client
        .batch_execute("SELECT pg_advisory_unlock(424243)")
        .await
        .unwrap();
    let mut rows = 0i64;
    for _ in 0..80 {
        rows = client
            .query_one(
                &format!("SELECT count(*) FROM {table} WHERE title = 'lost'"),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if rows == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(rows, 1);
}

/// The files of a record that was made and deleted in one call go with it, and a record made
/// again keeps only the file its last version names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_files_a_deleted_record_was_given_in_the_call_are_removed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/doc-versions/gone", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let stored = stored_files(&dir);
    assert!(stored.is_empty(), "{stored:?}");

    let (status, res) = request(&app, "POST", "/api/js/doc-versions/again", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let stored = stored_files(&dir);
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(stored[0].contains("v3"), "{stored:?}");
}

/// A collection deleted and made again with the same id keeps the files of its replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collection_made_again_with_the_same_id_keeps_its_files() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 0).await;
    collection(
        &app,
        &token,
        json!({
            "id": "recreatedcol01",
            "name": "recreated",
            "fields": [{ "name": "doc", "type": "file", "maxSelect": 1 }],
        }),
    )
    .await;
    let (status, res) = request(&app, "POST", "/api/js/recreate-collection", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let stored = stored_files(&dir);
    assert!(
        stored.iter().any(|f| f.contains("replacement")),
        "{stored:?}"
    );
}

/// Settings saved in a transaction are checked as the settings API checks them: a logo that
/// names an asset that doesn't exist is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_naming_a_missing_asset_are_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/settings-missing-asset", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // (the field that names the missing asset is the one reported)
    let data = res["data"].as_str().unwrap();
    assert!(data.contains("logo"), "{res}");
}

/// A record that was deleted and made again with a file, in a collection or a file field that the
/// same call made, keeps its file: what settles the files sees the committed collections.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_are_settled_against_the_collections_the_call_committed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 0).await;
    collection(
        &app,
        &token,
        json!({ "name": "nofilefield", "fields": [{ "name": "note", "type": "text" }] }),
    )
    .await;
    for mode in ["collection", "field"] {
        let (status, res) = request(
            &app,
            "POST",
            &format!("/api/js/made-here-files/{mode}"),
            &[],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mode}: {res}");
        let stored = stored_files(&dir);
        assert!(
            stored.iter().any(|f| f.starts_with(&format!("{mode}v2"))),
            "{mode}: {stored:?}"
        );
        assert!(
            !stored.iter().any(|f| f.starts_with(&format!("{mode}v1"))),
            "{mode}: {stored:?}"
        );
    }
}

/// A process that no longer runs the transaction that timed out (a pooler gave it to someone
/// else) is not ended: the call says the rollback is not confirmed, and the statement is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_process_that_runs_something_else_is_not_ended() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 1).await;
    let _foreign = ForeignBackend::start(&app);
    let (status, res) = request(&app, "POST", "/api/js/catch-timeout", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("not confirmed"), "{message}");
    assert!(!message.contains("was rolled back"), "{message}");
    // (the statement is still running on the server: it was not ended)
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let running: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND state = 'active'
               AND query LIKE '%pg_sleep(10)%' AND pid <> pg_backend_pid()",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(running, 1, "{res}");
    // (the test ends it, not to leave it running)
    client
        .batch_execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE datname = current_database() AND query LIKE '%pg_sleep(10)%'
               AND pid <> pg_backend_pid()",
        )
        .await
        .unwrap();
}

/// A check of the collections made inside a savepoint that is rolled back (its lock is released
/// with it) is made again by the next collection write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_collections_are_checked_again_after_a_rolled_back_check() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    let (gate, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    gate.batch_execute("SELECT pg_advisory_lock(424245)")
        .await
        .unwrap();
    let running = {
        let app = app.clone();
        tokio::spawn(
            async move { request(&app, "POST", "/api/js/rolled-back-check", &[], None).await },
        )
    };
    until_active(&tdb.url, "%pg_advisory_xact_lock(424245)%", 1).await;
    // (the save that checked, and its collection, were rolled back: the schema lock is free, and
    // another change can be made while the call waits)
    collection(&app, &token, json!({ "name": "elsewhere" })).await;
    gate.batch_execute("SELECT pg_advisory_unlock(424245)")
        .await
        .unwrap();
    let (status, res) = running.await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("collections were changed"), "{message}");
    let bearer = format!("Bearer {token}");
    for (name, expected) in [
        ("hooked_coll", StatusCode::NOT_FOUND),
        ("after_rollback", StatusCode::NOT_FOUND),
        ("elsewhere", StatusCode::OK),
    ] {
        let (status, res) = request(
            &app,
            "GET",
            &format!("/api/collections/{name}"),
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(status, expected, "{name}: {res}");
    }
}

/// A record deleted in a call and put back by SQL that names the same file keeps the file, also
/// when the call made no upload: what the committed record names is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_the_committed_record_names_is_kept_without_an_upload() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/doc-made", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let name = res["name"].as_str().unwrap().to_string();
    assert_eq!(stored_files(&dir).len(), 1);
    let (status, res) = request(
        &app,
        "POST",
        &format!("/api/js/doc-reinsert/{name}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(stored_files(&dir), [name]);
}

/// SQL that ends or splits the call's own transaction is refused with a clear error; the call
/// goes on, commits, and its row and file stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_that_ends_the_transaction_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = round2_app(&tdb, 0).await;
    let (status, res) = request(&app, "POST", "/api/js/sql-commit", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let caught = res["caught"].as_array().unwrap();
    assert_eq!(caught.len(), 4, "{res}");
    for (message, word) in
        caught
            .iter()
            .zip(["COMMIT", "ROLLBACK", "SAVEPOINT", "PREPARE TRANSACTION"])
    {
        let message = message.as_str().unwrap();
        assert!(
            message.contains(&format!("{word} can't be run inside")),
            "{message}"
        );
    }
    assert_eq!(doc_titles(&app, &token).await, vec!["kept".to_string()]);
    assert_eq!(stored_files(&dir).len(), 1);
}

/// The transaction of a killed call is not dropped (a ROLLBACK queued behind its statement)
/// before its process is ended: when its statement returns, the backend is still in the
/// transaction, not idle, so a pooler's reuse of it between looking and ending can't be told
/// from a rollback that happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_transaction_is_not_rolled_back_before_its_process_is_ended() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, _hooks) = round2_app(&tdb, 1).await;
    // (ending the process takes long, and ends nothing: the process looks like another's)
    let _slow = SlowKill::start(&app, 8000);
    let _foreign = ForeignBackend::start(&app);
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute("SELECT pg_advisory_lock(424247)")
        .await
        .unwrap();
    let call = tokio::spawn({
        let app = app.clone();
        async move { request(&app, "POST", "/api/js/lock-wait", &[], None).await }
    });
    until_active(&tdb.url, "%pg_advisory_xact_lock(424247)%", 1).await;
    let pid: i32 = client
        .query_one(
            "SELECT pid FROM pg_stat_activity
             WHERE datname = current_database() AND query LIKE '%pg_advisory_xact_lock(424247)%'
               AND pid <> pg_backend_pid()",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    // (the call is killed 1 s into its statement; ending the process then takes 8 s more, so
    // 3 s in the transaction is dropped, or it is not, with the process not yet ended)
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    client
        .batch_execute("SELECT pg_advisory_unlock(424247)")
        .await
        .unwrap();
    // the statement returns now; what the backend is left in is what the task did with its
    // transaction
    let mut state = String::new();
    for _ in 0..100 {
        state = client
            .query_one("SELECT state FROM pg_stat_activity WHERE pid = $1", &[&pid])
            .await
            .map(|row| row.get(0))
            .unwrap_or_default();
        if state != "active" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        state.starts_with("idle in transaction"),
        "the backend is '{state}' after its statement returned: the transaction was dropped"
    );
    let (status, res) = call.await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
}

async fn keep_files(dir: &tempfile::TempDir, count: usize) -> std::path::PathBuf {
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    for n in 1..=count {
        std::fs::write(
            backups.join(format!("auto_backup_2026010{n}000000.zip")),
            b"x",
        )
        .unwrap();
    }
    backups
}

async fn files_left(backups: &std::path::Path, expected: usize) -> usize {
    let mut left = 0;
    for _ in 0..60 {
        left = std::fs::read_dir(backups).unwrap().count();
        if left == expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    left
}

/// The number to keep that a rolled back call read is forgotten with the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stored_number_of_a_rolled_back_call_is_forgotten() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir, _hooks) = round2_app(&tdb, 0).await;
    let backups = keep_files(&dir, 5).await;
    let (status, res) = request(&app, "POST", "/api/js/keep-rewind", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // (the second save read 2 and wrote 3: that is more to keep than before, pruned to 3)
    assert_eq!(files_left(&backups, 3).await, 3);
}

/// Two saves in one transaction: the number the first one read is the one compared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_settings_save_of_a_transaction_sets_what_pruning_compares() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir, _hooks) = round2_app(&tdb, 0).await;
    let backups = keep_files(&dir, 5).await;
    let (status, res) = request(&app, "POST", "/api/js/keep-first-wins", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    // (3 before, 3 after: nothing to prune)
    assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 5);
}

/// A transaction that can't get a connection ends with the call's timeout, and frees its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transaction_that_cannot_get_a_connection_ends_with_the_timeout() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // 3 connections, all held by the sleeps below
    let source = format!("{HOOKS}{ROUND2_HOOKS}");
    let (app, _token, _dir, _hooks) =
        app_with_pool(&tdb, &source, 4, 0, 0, 1, |o| o.max_connections = Some(3)).await;
    let sleeps: Vec<_> = (0..3)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(
                async move { request(&app, "POST", "/api/js/sleep-plain", &[], None).await },
            )
        })
        .collect();
    // (until PostgreSQL shows all three sleeping, so the transaction finds no connection free)
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut sleeping = 0i64;
    for _ in 0..400 {
        sleeping = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND state = 'active'
                   AND query LIKE '%pg_sleep(4)%' AND pid <> pg_backend_pid()",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if sleeping == 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(sleeping, 3, "the sleeps never all ran");
    let started = std::time::Instant::now();
    let (status, res) = request(&app, "POST", "/api/js/tx/blocked", &[], None).await;
    let took = started.elapsed();
    assert_ne!(status, StatusCode::OK, "{res} after {took:?}");
    assert!(
        res.to_string().contains("hooks.db_wait_seconds"),
        "{res} after {took:?}"
    );
    assert!(
        took < std::time::Duration::from_millis(3200),
        "took {took:?}"
    );
    for sleep in sleeps {
        let (status, res) = sleep.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    // (the place is free again)
    let (status, res) = request(&app, "POST", "/api/js/tx/after", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// Statements prepared on the pooled connections for a select field of one value aren't used for
/// the field once it takes several.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_field_changed_in_a_transaction_doesnt_leave_stale_prepared_statements() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = round2_app(&tdb, 0).await;
    collection(
        &app,
        &token,
        json!({
            "name": "picks",
            "fields": [{ "name": "kind", "type": "select", "maxSelect": 1, "values": ["a", "b", "c"] }],
        }),
    )
    .await;
    let bearer = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/picks/records",
        &[("authorization", bearer.as_str())],
        Some(json!({ "kind": "a" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["id"].as_str().unwrap().to_string();
    // (every pooled connection prepares the statements)
    let reads = |app: std::sync::Arc<slonbase::app::App>| {
        let (bearer, id) = (bearer.clone(), id.clone());
        async move {
            let tasks: Vec<_> = (0..12)
                .map(|_| {
                    let (app, bearer, id) = (app.clone(), bearer.clone(), id.clone());
                    tokio::spawn(async move {
                        let (list, _) = (
                            request(
                                &app,
                                "GET",
                                "/api/collections/picks/records",
                                &[("authorization", bearer.as_str())],
                                None,
                            )
                            .await,
                            (),
                        );
                        let one = request(
                            &app,
                            "GET",
                            &format!("/api/collections/picks/records/{id}"),
                            &[("authorization", bearer.as_str())],
                            None,
                        )
                        .await;
                        (list, one)
                    })
                })
                .collect();
            for task in tasks {
                let (list, one) = task.await.unwrap();
                assert_eq!(list.0, StatusCode::OK, "{}", list.1);
                assert_eq!(one.0, StatusCode::OK, "{}", one.1);
            }
        }
    };
    reads(app.clone()).await;
    // (the statements the connections hold, all of them)
    let pool = app.core().unwrap().pool.clone();
    let cached = || async {
        let mut held = Vec::new();
        for _ in 0..pool.status().size {
            held.push(pool.get().await.unwrap());
        }
        held.iter()
            .map(|c| c.statement_cache.size())
            .collect::<Vec<_>>()
    };
    assert!(
        cached().await.iter().any(|n| *n > 0),
        "no statement was prepared"
    );
    let (status, res) = request(&app, "POST", "/api/js/widen", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let after = cached().await;
    assert!(after.iter().all(|n| *n == 0), "statements kept: {after:?}");
    reads(app.clone()).await;
}

/// Pauses the create of a `papers` record noted "pause" after its file is stored.
const PAUSED_CREATE: &str = r#"
onRecordCreateExecute((e) => {
  if (e.record.get("note") === "pause") {
    $app.db().newQuery("SELECT pg_sleep(1.5)").execute();
  }
  e.next();
}, "papers");
"#;

/// Creates a `papers` record with this id, note and file, from a multipart body.
async fn create_paper(
    app: &std::sync::Arc<slonbase::app::App>,
    bearer: &str,
    id: &str,
    note: &str,
    file: &str,
) -> (StatusCode, serde_json::Value) {
    let (content_type, body) = multipart(
        &[("id", id), ("note", note)],
        &[("doc", file, b"content".as_slice())],
    );
    let (status, _, bytes) = raw_request(
        app,
        "POST",
        "/api/collections/papers/records",
        &[
            ("authorization", bearer),
            ("content-type", content_type.as_str()),
        ],
        body,
    )
    .await;
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// The delete of a record doesn't remove the file of a record made again with its id while the
/// files of the old one are removed (#300).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_record_made_again_with_the_id_of_a_deleted_one_keeps_its_file() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir, _hooks) = app_with(&tdb, PAUSED_CREATE, 2, 0, 0, 0).await;
    collection(
        &app,
        &token,
        json!({
            "name": "papers",
            "fields": [
                { "name": "note", "type": "text" },
                { "name": "doc", "type": "file", "maxSelect": 1 },
            ],
        }),
    )
    .await;
    let bearer = format!("Bearer {token}");
    let id = "samepaperid0001";
    let (status, old) = create_paper(&app, &bearer, id, "old", "old.txt").await;
    assert_eq!(status, StatusCode::OK, "{old}");
    // the new record's file is stored, and its create waits
    let made = tokio::spawn({
        let (app, bearer) = (app.clone(), bearer.clone());
        async move { create_paper(&app, &bearer, id, "pause", "new.txt").await }
    });
    while stored_files(&dir).len() < 2 {
        assert!(!made.is_finished(), "{:?}", made.await);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let (status, res) = request(
        &app,
        "DELETE",
        &format!("/api/collections/papers/records/{id}"),
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, new) = made.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{new}");
    let name = new["doc"].as_str().unwrap();
    let stored = stored_files(&dir);
    assert_eq!(stored, [name.to_string()], "the new record names {name}");
}

/// A create that stores files holds its record's file lock until it commits, also when it would
/// otherwise run without a transaction (a superuser, no create rule, no hook): a removal of a
/// deleted record's files that takes the lock after it sees its row (#300).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_with_files_holds_the_record_lock_until_it_commits() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, _hooks) = app_with(&tdb, "", 1, 0, 0, 0).await;
    collection(
        &app,
        &token,
        json!({
            "name": "papers",
            "fields": [
                { "name": "note", "type": "text" },
                { "name": "doc", "type": "file", "maxSelect": 1 },
            ],
        }),
    )
    .await;
    let bearer = format!("Bearer {token}");
    let (_, papers) = request(
        &app,
        "GET",
        "/api/collections/papers",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    let id = "lockedpaper0001";
    let key = format!("slonbase.files:{}/{id}", papers["id"].as_str().unwrap());
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let lock = "SELECT pg_advisory_lock(hashtextextended($1, 0))";
    let unlock = "SELECT pg_advisory_unlock(hashtextextended($1, 0))";
    client.execute(lock, &[&key]).await.unwrap();
    let made = tokio::spawn({
        let (app, bearer) = (app.clone(), bearer.clone());
        async move { create_paper(&app, &bearer, id, "new", "new.txt").await }
    });
    // the create waits for the lock
    // (in this test's database: the tests running beside it take advisory locks of their own)
    let waiting = "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                   WHERE l.locktype = 'advisory' AND NOT l.granted AND d.datname = current_database()";
    while client
        .query_one(waiting, &[])
        .await
        .unwrap()
        .get::<_, i64>(0)
        == 0
    {
        assert!(!made.is_finished(), "{:?}", made.await);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    client.execute(unlock, &[&key]).await.unwrap();
    client.execute(lock, &[&key]).await.unwrap();
    // (read at once, as the removal does: an API request would be slow enough to see it anyway)
    let there: i64 = client
        .query_one(
            &format!(
                "SELECT count(*) FROM {} WHERE id = $1",
                slonbase::collections::schema::table_ref("papers")
            ),
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    client.execute(unlock, &[&key]).await.unwrap();
    let (status, res) = made.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        there, 1,
        "the lock was let go before the record was committed"
    );
}
