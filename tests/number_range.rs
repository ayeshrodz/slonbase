//! Values that the database's arithmetic refuses: texts that look like numbers but can't be read
//! as one (out of a double's range, or with a space a cast doesn't take), and numbers so close to 0
//! or so large that a distance or a map index underflows or overflows. No stored or given one may
//! fail a request.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

const RECORDS: &str = "/api/collections/items/records";

async fn admin(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

async fn guest(
    app: &Arc<App>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    request(app, method, uri, &[], body).await
}

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Texts a number can't be read from, though they look like one.
fn not_numbers() -> Vec<String> {
    vec![
        "1e999".into(),
        "-1e999".into(),
        "1e-999".into(),
        "9".repeat(400),
        format!("0.{}1", "0".repeat(400)),
        // (spaces that a `\s` pattern takes and a cast doesn't)
        "1\u{3000}".into(),
        "\u{2003}1".into(),
        "1\u{2028}".into(),
    ]
}

/// A guest's `filter` answers, and the names it matches.
async fn matched(app: &Arc<App>, filter: &str) -> Vec<String> {
    let uri = format!("{RECORDS}?sort=name&filter={}", encode(filter));
    let (status, res) = guest(app, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{filter}: {res}");
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

async fn items(app: &Arc<App>, token: &str, rule: &str) {
    let (status, res) = admin(
        app,
        token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "items",
            "listRule": rule, "viewRule": rule, "updateRule": rule, "deleteRule": rule,
            "createRule": "",
            "fields": [
                { "name": "name", "type": "text" },
                { "name": "doc", "type": "json" },
                { "name": "count", "type": "number", "storage": "bigint" },
                { "name": "size", "type": "number" },
                { "name": "loc", "type": "geoPoint" },
                { "name": "day", "type": "date" },
                { "name": "code", "type": "text", "caseInsensitive": true },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

async fn add(app: &Arc<App>, body: Value) -> String {
    let (status, res) = guest(app, "POST", RECORDS, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_stored_value_that_is_no_number_fails_no_filter() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "").await;
    add(
        &app,
        json!({ "name": "good", "doc": 5, "count": 5, "size": 5 }),
    )
    .await;
    for (i, text) in not_numbers().into_iter().enumerate() {
        // (a text sent for a JSON field is read as JSON, so one too small for a double is stored
        // as the number 0: `size` and `count` tell those records from the good one)
        add(
            &app,
            json!({ "name": format!("bad{i}"), "doc": text, "count": 1, "size": 9 }),
        )
        .await;
        add(
            &app,
            json!({ "name": format!("nested{i}"), "doc": { "n": text } }),
        )
        .await;
    }

    assert_eq!(matched(&app, "doc = 5").await, ["good"]);
    assert_eq!(matched(&app, "doc > 1").await, ["good"]);
    assert_eq!(matched(&app, "doc.n > 1").await, [] as [&str; 0]);
    // against another column, floating and exact
    assert_eq!(matched(&app, "size = doc").await, ["good"]);
    assert_eq!(matched(&app, "count = doc").await, ["good"]);
    matched(&app, "doc != 5 && doc < 0").await;
    matched(&app, "strftime('%s', doc) != ''").await;
    matched(&app, "strftime('%s', doc, 'unixepoch') != ''").await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_stored_value_that_is_no_number_fails_no_rule() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "doc > 1 || doc.n > 1").await;
    let good = add(&app, json!({ "name": "good", "doc": 5 })).await;
    let bad = add(&app, json!({ "name": "bad", "doc": "1e999" })).await;

    let (status, res) = guest(&app, "GET", RECORDS, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");
    assert_eq!(res["items"][0]["id"], good.as_str(), "{res}");
    let one = format!("{RECORDS}/{bad}");
    let (status, res) = guest(&app, "GET", &one, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let (status, res) = guest(&app, "PATCH", &one, Some(json!({ "doc": 7 }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let (status, res) = guest(&app, "DELETE", &one, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn strftime_of_a_value_out_of_range_has_no_time() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "").await;
    add(&app, json!({ "name": "huge", "size": 1e308 })).await;

    let long_fraction = format!("'2026-01-01 10:00:00.{}1'", "0".repeat(400));
    for call in [
        "strftime('%Y', '1e999')",
        "strftime('%Y', '1e308', 'unixepoch')",
        "strftime('%Y', size, 'unixepoch')",
        "strftime('%Y', 'now', '+1e999 days')",
        "strftime('%Y', 'now', '1e999 years')",
    ] {
        assert_eq!(
            matched(&app, &format!("{call} = ''")).await,
            ["huge"],
            "{call}"
        );
    }
    // a fraction of a second with more digits than a double keeps is still one
    let filter = format!("strftime('%Y', {long_fraction}) = '2026'");
    assert_eq!(matched(&app, &filter).await, ["huge"]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn numbers_are_read_as_before() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (_app, _token, _dir) = ready_app(&tdb).await;
    let client = tdb.pool().get().await.unwrap();
    for text in [
        "0",
        "-0",
        "5",
        "+5",
        "-1.5",
        ".5",
        "5.",
        " 5 ",
        "\t5\n",
        "2e-3",
        "1E+3",
        "0e999",
        "0e1000",
        "-0.0e99999",
        "1e00001",
        "1.7976931348623157e308",
        "5e-324",
        "1e308",
        "1e-323",
        "100000000000000000000000000000000000000",
    ]
    .into_iter()
    .map(String::from)
    // (longer than the fast look takes, and as long as a number is read)
    .chain([
        format!("1.{}", "0".repeat(300)),
        format!("1.{}", "0".repeat(998)),
    ]) {
        let text = text.as_str();
        let row = client
            .query_one(
                "SELECT float8send(_slonbase.to_num($1)) IS NOT DISTINCT FROM float8send($1::text::float8)",
                &[&text],
            )
            .await
            .unwrap_or_else(|err| panic!("{text:?}: {err}"));
        assert!(row.get::<_, bool>(0), "{text:?} is read differently");
    }
    for text in [
        "1e309",
        "1.8e308",
        "1e-325",
        "2e-324",
        "1e99999999999999999999",
        "abc",
        "",
        " ",
        "1 2",
        "0x10",
        "Infinity",
        "NaN",
    ]
    .into_iter()
    .map(String::from)
    .chain([format!("1.{}", "0".repeat(999))])
    {
        let text = text.as_str();
        let row = client
            .query_one("SELECT _slonbase.to_num($1) IS NULL", &[&text])
            .await
            .unwrap_or_else(|err| panic!("{text:?}: {err}"));
        assert!(row.get::<_, bool>(0), "{text:?} should be no number");
    }
    drop(client);
    tdb.drop_db().await;
}

/// The status and names of a guest's list with `query`.
async fn listed(app: &Arc<App>, query: &str) -> Vec<String> {
    let (status, res) = guest(app, "GET", &format!("{RECORDS}?{query}"), None).await;
    assert_eq!(status, StatusCode::OK, "{query}: {res}");
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_distance_of_any_stored_number_fails_no_request() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "").await;
    for body in [
        json!({ "name": "a", "loc": { "lon": 0, "lat": 1e-200 }, "size": 1e-200, "doc": 5e-324 }),
        json!({ "name": "b", "loc": { "lon": 1e-200, "lat": 0 }, "size": 1e308, "doc": 1e308 }),
        json!({ "name": "c", "loc": { "lon": 1e-200, "lat": 1e-200 }, "size": -1e308 }),
    ] {
        add(&app, body).await;
    }

    let near = "geoDistance(loc.lon, loc.lat, 0, 0) < 30000";
    assert_eq!(matched(&app, near).await, ["a", "b", "c"]);
    let sorted = format!("sort={}", encode("@nearest(loc,[0,0]),name"));
    assert_eq!(listed(&app, &sorted).await, ["a", "b", "c"]);
    // a number too large to subtract is no coordinate
    assert_eq!(matched(&app, "geoDistance(size, 0, 0, 0) < 1").await, ["a"]);
    assert_eq!(matched(&app, "geoDistance(0, size, 0, 0) < 1").await, ["a"]);
    matched(&app, "geoDistance(doc, 0, '-1e308', 0) < 1").await;
    // a number's latitude can be beyond 90: the same place named the other way round, where the
    // rounding leaves less than 0 to take the root of
    add(
        &app,
        json!({ "name": "d", "doc": { "lon": 319.69, "lat": 144.32 } }),
    )
    .await;
    let other_way = "geoDistance(doc.lon, doc.lat, 139.69, 35.68) < 5";
    assert_eq!(matched(&app, other_way).await, ["d"]);
    matched(&app, "geoDistance(doc, doc, loc.lon, loc.lat) < 1").await;
    // nor may what a request gives
    matched(&app, "geoDistance('1e-999', 0, 0, 0) < 1").await;
    matched(&app, "geoDistance('1e-300', '1e-300', 0, 0) < 1").await;
    tdb.drop_db().await;
}

const MAP_INDEX: &str = "CREATE INDEX idx_items_loc ON items USING gist (loc)";

async fn set_indexes(app: &Arc<App>, token: &str, indexes: Value) {
    let body = json!({ "indexes": indexes });
    let (status, res) = admin(app, token, "PATCH", "/api/collections/items", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// Points whose boxes are too small to measure: enough of them in a map index made most later
/// writes fail.
async fn add_tiny_points(app: &Arc<App>) {
    for i in 0..250 {
        let at = f64::from(1000 + i * 7919 % 1000) * 1e-203;
        let other = f64::from(1000 + i * 104_729 % 1000) * 1e-203;
        add(
            app,
            json!({ "name": "tiny", "loc": { "lon": at, "lat": other } }),
        )
        .await;
    }
}

async fn add_usual_points(app: &Arc<App>) {
    for i in 0..50 {
        let loc = json!({ "lon": i * 3 - 75, "lat": i - 24 });
        add(app, json!({ "name": "usual", "loc": loc })).await;
    }
}

/// The names of the records within 1 km of a place, found through the map index.
async fn near_zero(app: &Arc<App>) -> usize {
    let filter = encode("geoDistance(loc.lon, loc.lat, 0, 0) < 1");
    let uri = format!("{RECORDS}?perPage=1&filter={filter}");
    let (status, res) = guest(app, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["totalItems"].as_u64().unwrap() as usize
}

#[tokio::test]
async fn coordinates_next_to_zero_break_no_map_index() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "").await;
    set_indexes(&app, &token, json!([MAP_INDEX])).await;

    add_tiny_points(&app).await;
    add_usual_points(&app).await;
    assert_eq!(near_zero(&app).await, 250);
    // they are stored as they were given
    let (_, res) = guest(
        &app,
        "GET",
        &format!("{RECORDS}?filter=name%3D%27tiny%27"),
        None,
    )
    .await;
    assert!(
        res["items"][0]["loc"]["lat"].as_f64().unwrap() > 0.0,
        "{res}"
    );

    // an index added to records that are there, and a restore, which fills the indexed table
    set_indexes(&app, &token, json!([])).await;
    set_indexes(&app, &token, json!([MAP_INDEX])).await;
    add_usual_points(&app).await;
    for (method, uri, body) in [
        (
            "POST",
            "/api/backups",
            Some(json!({ "name": "points.zip" })),
        ),
        ("POST", "/api/backups/points.zip/restore", None),
    ] {
        let (status, res) = admin(&app, &token, method, uri, body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}: {res}");
    }
    add_usual_points(&app).await;
    assert_eq!(near_zero(&app).await, 250);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_remakes_a_map_index_of_an_earlier_release() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "").await;
    add_tiny_points(&app).await;
    set_indexes(&app, &token, json!([MAP_INDEX])).await;
    let client = tdb.pool().get().await.unwrap();
    // as 2.8.5 made it, over records it had let in
    client
        .batch_execute(
            "DROP INDEX slonbase.idx_items_loc;
             CREATE INDEX idx_items_loc ON slonbase.items USING gist \
             ((point(_slonbase.to_num(loc ->> 'lon'), _slonbase.to_num(loc ->> 'lat'))))",
        )
        .await
        .unwrap();

    let (_dir, path) = temp_config();
    let again = new_app(&path, Some(tdb.url.clone()));
    again.bootstrap().await.unwrap();
    let remade: String = client
        .query_one(
            "SELECT pg_get_indexdef(to_regclass('slonbase.idx_items_loc'))",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(remade.contains("_slonbase.coordinate("), "{remade}");
    add_usual_points(&again).await;
    assert_eq!(near_zero(&again).await, 250);
    drop(client);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_case_insensitive_text_is_read_as_a_number_or_a_time() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "").await;
    add(
        &app,
        json!({ "name": "one", "code": "5", "size": 5, "count": 5, "doc": 5 }),
    )
    .await;
    add(
        &app,
        json!({ "name": "two", "code": "2026-05-01", "day": "2026-05-01 00:00:00.000Z" }),
    )
    .await;

    assert_eq!(
        matched(&app, "strftime('%Y', code) = '2026'").await,
        ["two"]
    );
    assert_eq!(matched(&app, "size = code").await, ["one"]);
    assert_eq!(matched(&app, "count = code").await, ["one"]);
    assert_eq!(matched(&app, "doc = code").await, ["one"]);
    assert_eq!(matched(&app, "code = 5").await, ["one"]);
    matched(&app, "code > 1").await;
    matched(&app, "day > code").await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_date_out_of_the_databases_range_is_answered() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    items(&app, &token, "").await;
    add(
        &app,
        json!({ "name": "one", "day": "2026-05-01 00:00:00.000Z" }),
    )
    .await;
    for (filter, found) in [
        ("day < '+262000-01-01'", true),
        ("day > '+262000-01-01'", false),
        ("day != '+262000-01-01'", true),
    ] {
        let expected: &[&str] = if found { &["one"] } else { &[] };
        assert_eq!(matched(&app, filter).await, expected, "{filter}");
    }
    // a year before 1 is refused, however far back it is
    for year in ["0000", "-0001", "-0100", "-5000"] {
        let filter = encode(&format!("day > '{year}-01-01'"));
        let uri = format!("{RECORDS}?filter={filter}");
        let (status, res) = guest(&app, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{year}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_stored_time_with_a_zone_fails_no_path_with_datetimes() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let path = r#"jsonPath(doc, '$.until ? (@.datetime() > "2026-12-01".datetime())') = true"#;
    items(&app, &token, path).await;
    add(
        &app,
        json!({ "name": "zone", "doc": { "until": "2027-01-01T00:00:00+01:00" } }),
    )
    .await;
    add(
        &app,
        json!({ "name": "plain", "doc": { "until": "2027-01-01" } }),
    )
    .await;
    add(
        &app,
        json!({ "name": "past", "doc": { "until": "2020-01-01" } }),
    )
    .await;
    add(&app, json!({ "name": "word", "doc": { "until": "never" } })).await;
    assert_eq!(listed(&app, "sort=name").await, ["plain", "zone"]);
    // the other ways to write the method
    for method in [".DATETIME()", ".datetime ()", "./* of */datetime()"] {
        let path =
            format!(r#"jsonPath(doc, '$.until ? (@{method} < "2026-12-01".datetime())') = true"#);
        assert_eq!(matched(&app, &path).await, [] as [&str; 0], "{method}");
    }
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_remakes_a_map_index_of_a_materialized_view() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    items(&app, &token, "").await;
    let body = json!({
        "name": "places",
        "type": "view",
        "materialized": true,
        "viewQuery": "SELECT id, loc FROM items",
        "indexes": ["CREATE INDEX idx_places_loc ON places USING gist (loc)"],
    });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    // as 2.8.5 made it
    client
        .batch_execute(
            "DROP INDEX slonbase.idx_places_loc;
             CREATE INDEX idx_places_loc ON slonbase.places USING gist \
             ((point(_slonbase.to_num(loc ->> 'lon'), _slonbase.to_num(loc ->> 'lat'))))",
        )
        .await
        .unwrap();

    let (_dir, path) = temp_config();
    let again = new_app(&path, Some(tdb.url.clone()));
    again.bootstrap().await.unwrap();
    let remade: String = client
        .query_one(
            "SELECT pg_get_indexdef(to_regclass('slonbase.idx_places_loc'))",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(remade.contains("_slonbase.coordinate("), "{remade}");
    drop(client);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_number_compared_with_a_formatted_text_is_answered() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    items(&app, &token, "").await;
    add(&app, json!({ "name": "one", "size": 3000 })).await;
    let view = json!({
        "name": "seen", "type": "view", "listRule": "",
        "viewQuery": "SELECT id, name, size, code FROM items",
    });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(view)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // a view's text, and any read after a case-insensitive field, may have a collation of its own
    for (collection, filter, found) in [
        ("seen", "size > strftime('%Y', 'now')", 1),
        ("seen", "size < strftime('%Y', '2026-01-01')", 0),
        ("seen", "strftime('%Y', @now) < size", 1),
        ("seen", "size < strftime('%q', 0)", 0),
        ("items", "code != 'x' && size > strftime('%Y', 'now')", 1),
    ] {
        let filter_query = encode(filter);
        let uri = format!("/api/collections/{collection}/records?filter={filter_query}");
        let (status, res) = guest(&app, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{collection} {filter}: {res}");
        assert_eq!(res["totalItems"], found, "{collection} {filter}: {res}");
    }
    tdb.drop_db().await;
}
