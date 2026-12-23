//! The members of the hook API's objects, kept as a list so that the table of what PocketBase
//! has and slonbase hasn't (docs/migrating-from-pocketbase.md) stays complete, and the request
//! values and the app store. See `setup_flow.rs` for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::config::HooksConfig;

const HOOKS: &str = r#"
const names = (o) => Object.keys(o).filter((k) => !k.startsWith("_")).sort().join(" ");

routerUse((e) => {
  e.set("from", "middleware");
  e.set("seen", { n: 1 });
  e.next();
});

routerAdd("GET", "/api/js/members", (e) => {
  const record = Object.getOwnPropertyNames(Record.prototype)
    .filter((k) => k !== "constructor" && !k.startsWith("_"))
    .sort()
    .join(" ");
  e.json(200, {
    app: names($app),
    record,
    event: names(e),
    security: names($security),
    apis: names($apis),
    os: names($os),
    filepath: names($filepath),
    filesystem: names($filesystem),
    mails: names($mails),
    dbx: names($dbx),
    missing: ("$template $http AppleClientSecretCreateForm Command Context Cookie DateTime " +
      "FieldsList FormData Middleware RecordUpsertForm SubscriptionMessage TestEmailSendForm " +
      "TestS3FilesystemForm TimeoutContext Timezone ValidationError AutodateField BoolField " +
      "DateField EditorField EmailField FileField GeoPointField JSONField NumberField " +
      "PasswordField RelationField SelectField TextField URLField nullArray nullBool nullFloat " +
      "nullInt nullObject nullString readerToString sleep toBytes toString")
      .split(" ").filter((n) => eval("typeof " + n) === "undefined" || (n === "toString" && toString === Object.prototype.toString)).join(" "),
  });
});

routerAdd("POST", "/api/js/values", (e) => {
  const store = $app.store();
  const calls = store.getOrSet("calls", () => 0) + 1;
  store.set("calls", calls);
  store.set("gone", 1);
  store.remove("gone");

  const shape = new DynamicModel({ name: "", age: 0, ok: false, tags: [] });
  e.bindBody(shape);
  const plain = {};
  e.bindBody(plain);
  const mine = { list: [] };
  e.set("mine", mine);
  let wrong = "";
  try {
    e.bindBody(new DynamicModel({ extra: false }));
  } catch (err) {
    wrong = err.message;
  }
  e.json(200, {
    calls,
    has: [store.has("calls"), store.has("gone")],
    stored: [store.length(), store.get("gone"), store.getAll().calls],
    from: e.get("from"),
    seen: e.get("seen"),
    missing: e.get("nothing"),
    same: e.get("mine") === mine,
    shape,
    plain,
    wrong,
  });
});
"#;

const APP: &str = "countRecords createBackup db delete findAllCollections findAuthRecordByEmail \
    findCollectionByNameOrId findFirstRecordByData findFirstRecordByFilter findRecordById \
    findRecordsByFilter findRecordsByIds importCollections isBootstrapped logger \
    newMailClient publish realtime recordQuery restoreBackup runInTransaction save settings \
    store";
const RECORD: &str = "clone collection email emailVisibility expand expandedAll expandedOne get getBool \
    getDateTime getFloat getInt getString getStringSlice hide id ignoreEmailVisibility isNew \
    isSuperuser load markAsNew newAuthToken newEmailChangeToken newFileToken \
    newPasswordResetToken newStaticAuthToken newVerificationToken original publicExport set \
    setEmail setEmailVisibility setPassword setVerified toJSON unhide validatePassword \
    verified withCustomData";
const EVENT: &str = "app auth badRequestError bindBody blob error fileFS findUploadedFiles forbiddenError get \
    hasSuperuserAuth html internalServerError isAuth json next noContent notFoundError realIP \
    redirect remoteIP request requestInfo set setHeader string tooManyRequestsError \
    unauthorizedError";
const SECURITY: &str = "equal hs256 md5 pseudorandomString randomString randomStringByRegex \
    randomStringWithAlphabet sha256 sha512";
const OS: &str = "dirFS getenv readFile";
const FILEPATH: &str = "base clean dir ext fromSlash glob isAbs join toSlash walkDir";
const FILESYSTEM: &str = "fileFromBytes fileFromPath fileFromURL";
const MAILS: &str = "sendRecordAuthAlert sendRecordChangeEmail sendRecordOTP sendRecordPasswordReset \
    sendRecordVerification";
const DBX: &str = "and between enclose exists exp hashExp in like not notBetween notExists notIn notLike or \
    orLike orNotLike";
const MISSING: &str = "AppleClientSecretCreateForm Command Context Cookie DateTime FieldsList FormData \
    Middleware RecordUpsertForm SubscriptionMessage TestEmailSendForm TestS3FilesystemForm \
    TimeoutContext Timezone ValidationError";
const APIS: &str = "requireAuth requireGuestOnly requireSuperuserAuth requireSuperuserOrOwnerAuth";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hook_api_is_as_listed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.pb.js"), HOOKS).unwrap();
    let mut ext = slonbase::Extensions::default();
    let config = HooksConfig {
        dir: dir.path().to_path_buf(),
        pool_size: 2,
        watch: false,
        ..Default::default()
    };
    slonbase::js::load(&config, &mut ext).await.unwrap();
    let (app, _token, _dir) = ready_app_with(&tdb, ext).await;

    let (status, res) = request(&app, "GET", "/api/js/members", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        res,
        json!({ "app": APP, "record": RECORD, "event": EVENT, "security": SECURITY, "apis": APIS,
            "os": OS, "filepath": FILEPATH, "filesystem": FILESYSTEM, "mails": MAILS, "dbx": DBX,
            "missing": MISSING }),
        "a member was added or removed: update the list here and the table of the migration guide"
    );

    let body = json!({ "name": 5, "age": "7", "ok": "true", "extra": 1 });
    let values = async || -> Value {
        let (status, res) = request(&app, "POST", "/api/js/values", &[], Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res
    };
    assert_eq!(
        values().await,
        json!({
            "calls": 1, "has": [true, false], "stored": [1, null, 1],
            "from": "middleware", "seen": { "n": 1 }, "missing": null, "same": true,
            "shape": { "name": "5", "age": 7, "ok": true, "tags": [] },
            "plain": body,
            "wrong": "Failed to read the submitted data: extra has the wrong type.",
        })
    );
    // the store is kept between requests
    assert_eq!(values().await["calls"], 2);

    drop(app);
    tdb.drop_db().await;
}
