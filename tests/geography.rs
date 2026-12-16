//! Places: distance filters and the nearest-first sort of `geoPoint` fields, and the
//! `geography` fields of PostGIS. The latter are skipped where the server has no `postgis`
//! extension; CI points `SLONBASE_TEST_EXTENSIONS_DATABASE_URL` at one that has it.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

async fn call(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    let headers: &[(&str, &str)] = if token.is_empty() {
        &[]
    } else {
        &[("authorization", auth.as_str())]
    };
    request(app, method, uri, headers, body).await
}

async fn ok(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Value) -> Value {
    let (status, res) = call(app, token, method, uri, Some(body)).await;
    assert!(status.is_success(), "{method} {uri}: {res}");
    res
}

async fn names(app: &Arc<App>, collection: &str, params: &[(&str, &str)]) -> Vec<String> {
    let mut query = form_urlencoded::Serializer::new(String::new());
    let query = query.extend_pairs(params).finish();
    let uri = format!("/api/collections/{collection}/records?{query}");
    let (status, res) = call(app, "", "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

async fn refused(app: &Arc<App>, collection: &str, key: &str, value: &str) {
    let query: String = form_urlencoded::Serializer::new(String::new())
        .append_pair(key, value)
        .finish();
    let uri = format!("/api/collections/{collection}/records?{query}");
    let (status, res) = call(app, "", "GET", &uri, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{value}: {res}");
}

/// Waits for PostgreSQL to have counted a scan of `index`.
async fn assert_scanned(tdb: &TestDb, index: &str) {
    let client = tdb.pool().get().await.unwrap();
    for _ in 0..150 {
        let row = client
            .query_one(
                "SELECT coalesce(sum(idx_scan), 0)::bigint FROM pg_stat_user_indexes
                 WHERE indexrelname = $1",
                &[&index],
            )
            .await
            .unwrap();
        if row.get::<_, i64>(0) > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{index} was never read");
}

#[tokio::test]
async fn distance_filters_use_an_index_of_the_point_and_mean_the_same() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // (so that the few rows here are read through the index where one serves)
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET enable_seqscan = off', \
             current_database()); END $$",
        )
        .await
        .unwrap();
    drop(client);
    let (app, token, _dir) = ready_app(&tdb).await;
    let places = json!({
        "name": "places", "listRule": "",
        "fields": [ { "name": "name", "type": "text" }, { "name": "at", "type": "geoPoint" } ],
    });
    ok(&app, &token, "POST", "/api/collections", places).await;
    let uri = "/api/collections/places/records";
    for (name, lon, lat) in [
        ("sofia", 23.32, 42.69),
        ("plovdiv", 24.75, 42.14),
        ("london", -0.12, 51.5),
        ("fiji", 179.9, -17.0),
        ("samoa", -179.9, -17.0),
        ("pole", 100.0, 89.9),
        ("across", -80.0, 89.9),
    ] {
        let body = json!({ "name": name, "at": { "lon": lon, "lat": lat } });
        ok(&app, &token, "POST", uri, body).await;
    }
    let near =
        |lon: f64, lat: f64, km: u32| format!("geoDistance(at.lon, at.lat, {lon}, {lat}) < {km}");
    let cases = [
        (near(23.32, 42.69, 200), vec!["sofia", "plovdiv"]),
        (near(23.32, 42.69, 100), vec!["sofia"]),
        // across the antimeridian, and over a pole
        (near(179.95, -17.0, 100), vec!["fiji", "samoa"]),
        (near(100.0, 89.9, 50), vec!["pole", "across"]),
        // written the other way around, with `<=`
        (
            "200 >= geoDistance(23.32, 42.69, at.lon, at.lat)".into(),
            vec!["sofia", "plovdiv"],
        ),
        (near(23.32, 42.69, 0), vec![]),
    ];
    let check = async || {
        for (filter, expected) in &cases {
            let mut found = names(&app, "places", &[("filter", filter)]).await;
            let mut expected: Vec<&str> = expected.clone();
            found.sort();
            expected.sort();
            assert_eq!(found, expected, "{filter}");
        }
    };
    check().await;
    let body = json!({ "indexes": ["CREATE INDEX i_at ON places USING gist (at)"] });
    ok(&app, &token, "PATCH", "/api/collections/places", body).await;
    check().await;
    assert_scanned(&tdb, "i_at").await;

    let nearest = names(&app, "places", &[("sort", "@nearest(at,[24.7,42.1])")]).await;
    assert_eq!(nearest[..3], ["plovdiv", "sofia", "london"]);
    let farthest = names(&app, "places", &[("sort", "-@nearest(at,[24.7,42.1])")]).await;
    assert_eq!(farthest.last().unwrap(), "plovdiv");
    refused(&app, "places", "sort", "@nearest(at,[200,0])").await;
    refused(&app, "places", "sort", "@nearest(name,[0,0])").await;
    refused(&app, "places", "sort", "@nearest(at,[0,0]) --").await;
    tdb.drop_db().await;
}

/// An empty point is (0, 0), and in a view it can be NULL: neither is a place.
#[tokio::test]
async fn a_missing_point_is_nowhere() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let places = json!({
        "name": "places", "listRule": "",
        "fields": [ { "name": "name", "type": "text" }, { "name": "at", "type": "geoPoint" } ],
    });
    ok(&app, &token, "POST", "/api/collections", places).await;
    let uri = "/api/collections/places/records";
    for (name, at) in [
        ("lagos", json!({ "lon": 3.38, "lat": 6.52 })),
        ("cairo", json!({ "lon": 31.24, "lat": 30.04 })),
        ("none", Value::Null),
    ] {
        ok(&app, &token, "POST", uri, json!({ "name": name, "at": at })).await;
    }
    let nearest = names(&app, "places", &[("sort", "@nearest(at,[3,6])")]).await;
    assert_eq!(nearest, ["lagos", "cairo", "none"]);
    let farthest = names(&app, "places", &[("sort", "-@nearest(at,[3,6])")]).await;
    assert_eq!(farthest, ["cairo", "lagos", "none"]);

    // (only lagos has a place in the view: the others' are NULL)
    let view = json!({ "name": "v", "type": "view", "listRule": "",
        "viewQuery": "SELECT p.id, p.name, q.at FROM places p \
                      LEFT JOIN places q ON q.id = p.id AND q.name = 'lagos'" });
    ok(&app, &token, "POST", "/api/collections", view).await;
    for sort in ["@nearest(at,[31,30])", "-@nearest(at,[31,30])"] {
        let found = names(&app, "v", &[("sort", sort)]).await;
        assert_eq!(found[0], "lagos", "{sort}");
    }
    // a NULL point is at no distance: neither near nor far
    for (filter, expected) in [
        ("geoDistance(at.lon, at.lat, 0, 0) < 21000", vec!["lagos"]),
        ("geoDistance(at.lon, at.lat, 0, 0) > 100", vec!["lagos"]),
        (
            "geoDistance(at.lon, at.lat, 0, 0) = null",
            vec!["cairo", "none"],
        ),
    ] {
        let mut found = names(&app, "v", &[("filter", filter)]).await;
        found.sort();
        assert_eq!(found, expected, "{filter}");
    }
    tdb.drop_db().await;
}

fn point(lon: f64, lat: f64) -> Value {
    json!({ "type": "Point", "coordinates": [lon, lat] })
}

fn square(west: i32, south: i32, size: i32) -> Value {
    let (east, north) = (west + size, south + size);
    json!({ "type": "Polygon", "coordinates":
        [[[west, south], [east, south], [east, north], [west, north], [west, south]]] })
}

#[tokio::test]
async fn geography_fields_are_stored_searched_and_indexed() {
    let Some(tdb) = TestDb::create_with_extension("postgis").await else {
        eprintln!("no PostGIS, skipping");
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let shapes = json!({
        "name": "shapes", "listRule": "", "history": {},
        "fields": [ { "name": "name", "type": "text" }, { "name": "area", "type": "geography" } ],
    });
    ok(&app, &token, "POST", "/api/collections", shapes).await;
    let uri = "/api/collections/shapes/records";
    let mut made = Value::Null;
    for (name, area) in [
        ("home", point(1.5, 1.0)),
        ("park", square(0, 0, 3)),
        ("far", point(40.0, 40.0)),
        (
            "path",
            json!({ "type": "LineString", "coordinates": [[10, 10], [11, 11]] }),
        ),
    ] {
        made = ok(
            &app,
            &token,
            "POST",
            uri,
            json!({ "name": name, "area": area }),
        )
        .await;
    }
    assert_eq!(
        made["area"]["coordinates"],
        json!([[10, 10], [11, 11]]),
        "{made}"
    );
    let none = ok(
        &app,
        &token,
        "POST",
        uri,
        json!({ "name": "none", "area": "" }),
    )
    .await;
    assert_eq!(none["area"], Value::Null);
    // (as forms send it)
    let text = point(1.0, 2.0).to_string();
    let sent = ok(
        &app,
        &token,
        "POST",
        uri,
        json!({ "name": "text", "area": text }),
    )
    .await;
    assert_eq!(
        sent["area"],
        json!({ "type": "Point", "coordinates": [1, 2] })
    );
    let delete = format!("{uri}/{}", sent["id"].as_str().unwrap());
    let (status, _) = call(&app, &token, "DELETE", &delete, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // the history holds GeoJSON too
    let history = format!("{uri}/{}/history", made["id"].as_str().unwrap());
    let (_, res) = call(&app, &token, "GET", &history, None).await;
    assert_eq!(res["items"][0]["after"]["area"], made["area"], "{res}");
    // with the coordinates written as a read writes them
    let body = json!({ "name": "tiny", "area": point(4e-10, 0.9999999996) });
    let tiny = ok(&app, &token, "POST", uri, body).await;
    assert_eq!(
        tiny["area"],
        json!({ "type": "Point", "coordinates": [4e-10, 1] })
    );
    let tiny_uri = format!("{uri}/{}", tiny["id"].as_str().unwrap());
    let (_, res) = call(&app, &token, "GET", &format!("{tiny_uri}/history"), None).await;
    assert_eq!(res["items"][0]["after"]["area"], tiny["area"], "{res}");
    let (status, _) = call(&app, &token, "DELETE", &tiny_uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // and so do the changes waiting for realtime and automations, whatever the field is
    // called by the time they are read, with the coordinates as stored
    let client = app.core().unwrap().db().get().await.unwrap();
    let events: Vec<Value> = client
        .query(
            "SELECT record->'area' FROM _slonbase.events WHERE record ? 'area' ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    let at = |lon, lat| json!({ "type": "Point", "coordinates": [lon, lat] });
    let exact = at(json!(4e-10), json!(0.9999999996));
    assert_eq!(
        events,
        [
            at(json!(1.5), json!(1)),
            square(0, 0, 3),
            at(json!(40), json!(40)),
            made["area"].clone(),
            Value::Null,
            sent["area"].clone(),
            sent["area"].clone(),
            exact.clone(),
            exact
        ]
    );

    let area = square(1, 0, 2).to_string();
    let filters = [
        (
            format!("geoIntersects(area, '{area}') = true"),
            vec!["home", "park"],
        ),
        (format!("geoWithin(area, '{area}') = true"), vec!["home"]),
        (
            format!("geoWithin(area, '{area}') != true"),
            vec!["park", "far", "path", "none"],
        ),
        (
            format!("geoDWithin(area, '{}', 200000) = true", point(4.0, 1.0)),
            vec!["park"],
        ),
        (
            format!("geoDWithin(area, '{}', 300000) = true", point(4.0, 1.0)),
            vec!["home", "park"],
        ),
        ("area = ''".to_string(), vec!["none"]),
    ];
    let nearest = [("sort", "@nearest(area,[41,41])")];
    let check = async || {
        for (filter, expected) in &filters {
            let found = names(&app, "shapes", &[("filter", filter), ("sort", "@rowid")]).await;
            assert_eq!(&found, expected, "{filter}");
        }
        let found = names(&app, "shapes", &nearest).await;
        assert_eq!(found[..2], ["far", "path"]);
        assert_eq!(found[4], "none");
    };
    check().await;
    let body = json!({ "indexes": ["CREATE INDEX i_area ON shapes USING gist (area)"] });
    ok(&app, &token, "PATCH", "/api/collections/shapes", body).await;
    check().await;

    for filter in [
        "geoIntersects(name, '{}') = true",
        "geoIntersects(area, 'x') = true",
        "geoDWithin(area, '{\"type\":\"Point\",\"coordinates\":[0,0]}') = true",
    ] {
        refused(&app, "shapes", "filter", filter).await;
    }
    refused(&app, "shapes", "sort", "area").await;
    for area in [
        json!("nope"),
        point(200.0, 0.0),
        json!({ "type": "LineString", "coordinates": [[0, 0], [180, 0]] }),
        json!({ "type": "GeometryCollection", "geometries": [] }),
    ] {
        let body = json!({ "name": "bad", "area": area });
        let (status, res) = call(&app, &token, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(res["data"]["area"].is_object(), "{res}");
    }

    let view = json!({ "name": "v", "type": "view", "listRule": "",
        "viewQuery": "SELECT id, name, area FROM shapes" });
    ok(&app, &token, "POST", "/api/collections", view).await;
    let found = names(&app, "v", &nearest).await;
    assert_eq!(found[..2], ["far", "path"]);
    let (status, res) = call(&app, &token, "DELETE", "/api/collections/v", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    let body = json!({ "name": "b.zip" });
    let (status, res) = call(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = call(&app, &token, "POST", "/api/backups/b.zip/restore", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    check().await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_shape_limits_a_field_and_a_missing_extension_is_named() {
    let body = |fields: Value| json!({ "name": "c", "fields": fields });
    let field = |shape: &str| json!([{ "name": "g", "type": "geography", "shape": shape }]);
    if let Some(tdb) = TestDb::create_with_extension("postgis").await {
        let (app, token, _dir) = ready_app(&tdb).await;
        let (status, res) = call(
            &app,
            &token,
            "POST",
            "/api/collections",
            Some(body(field("Circle"))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        let made = ok(
            &app,
            &token,
            "POST",
            "/api/collections",
            body(field("Point")),
        )
        .await;
        let record = json!({ "g": square(0, 0, 1) });
        let (status, res) = call(
            &app,
            &token,
            "POST",
            "/api/collections/c/records",
            Some(record),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        // the shape can be lifted, not changed
        let mut fields = made["fields"].clone();
        fields[1]["shape"] = json!("Polygon");
        let change = json!({ "fields": fields });
        let (status, res) = call(&app, &token, "PATCH", "/api/collections/c", Some(change)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        fields[1]["shape"] = json!("");
        ok(
            &app,
            &token,
            "PATCH",
            "/api/collections/c",
            json!({ "fields": fields }),
        )
        .await;
        let body = json!({ "indexes": ["CREATE INDEX i ON c (g)"] });
        let (status, res) = call(&app, &token, "PATCH", "/api/collections/c", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        tdb.drop_db().await;
    }
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(body(field(""))),
    )
    .await;
    // (a server whose template database has the extension lets it through)
    if status != StatusCode::OK {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(
            res.to_string().contains("CREATE EXTENSION postgis"),
            "{res}"
        );
    }
    tdb.drop_db().await;
}
