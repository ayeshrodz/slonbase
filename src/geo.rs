//! Places on the globe: the GeoJSON of `geography` fields, great-circle distances, and the box
//! that lets an index narrow a distance filter.

use serde_json::{Value, json};

/// The radius PocketBase's `geoDistance` measures with, in kilometers.
const EARTH_KM: f64 = 6371.0;

/// The GeoJSON geometries a `geography` field can be limited to.
pub const SHAPES: [&str; 6] = [
    "Point",
    "LineString",
    "Polygon",
    "MultiPoint",
    "MultiLineString",
    "MultiPolygon",
];

/// Checks a GeoJSON geometry, and keeps only its type and coordinates. `shape` limits the
/// type, when not empty.
pub fn geometry(value: &Value, shape: &str) -> Result<Value, String> {
    let kind = value["type"].as_str().unwrap_or_default();
    let Some(kind) = SHAPES.into_iter().find(|s| *s == kind) else {
        return Err(format!("Must be a GeoJSON {}.", SHAPES.join(", ")));
    };
    if !shape.is_empty() && kind != shape {
        return Err(format!("Must be a GeoJSON {shape}."));
    }
    let coordinates = &value["coordinates"];
    let valid = match kind {
        "Point" => position(coordinates).is_some(),
        "MultiPoint" => list(coordinates, |p| position(p).is_some()),
        "LineString" => line(coordinates),
        "MultiLineString" => list(coordinates, line),
        "Polygon" => polygon(coordinates),
        _ => list(coordinates, polygon),
    };
    if !valid {
        return Err(format!(
            "Invalid {kind} coordinates: [longitude, latitude] positions, lines of two or more \
             of them, and closed rings of four or more."
        ));
    }
    Ok(json!({ "type": kind, "coordinates": coordinates }))
}

fn list(value: &Value, item: impl Fn(&Value) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|items| !items.is_empty() && items.iter().all(item))
}

fn position(value: &Value) -> Option<(f64, f64)> {
    let [lon, lat] = value.as_array()?.as_slice() else {
        return None;
    };
    let (lon, lat) = (lon.as_f64()?, lat.as_f64()?);
    is_place(lon, lat).then_some((lon, lat))
}

/// Whether a longitude and a latitude, in degrees, are a place on the globe.
pub fn is_place(lon: f64, lat: f64) -> bool {
    (-180.0..=180.0).contains(&lon) && (-90.0..=90.0).contains(&lat)
}

fn line(value: &Value) -> bool {
    let Some(items) = value.as_array() else {
        return false;
    };
    let points: Vec<_> = items.iter().map_while(position).collect();
    // (PostGIS can't tell which way an edge between antipodes goes)
    let antipodes = |w: &[(f64, f64)]| (w[0].0 - w[1].0).abs() == 180.0 && w[0].1 == -w[1].1;
    points.len() == items.len() && points.len() >= 2 && !points.windows(2).any(antipodes)
}

fn polygon(value: &Value) -> bool {
    list(value, |ring| {
        let closed = ring
            .as_array()
            .is_some_and(|r| r.len() >= 4 && position(&r[0]) == position(&r[r.len() - 1]));
        closed && line(ring)
    })
}

/// The GeoJSON of a geography as PostgreSQL writes it to JSON, which the change triggers
/// record: hexadecimal EWKB. Coordinates are written as `ST_AsGeoJSON(…, 9)` writes them.
pub fn from_ewkb(hex: &str) -> Option<Value> {
    parse_ewkb(hex, true)
}

/// [`from_ewkb`] with the coordinates as stored, for what is compared with stored values.
pub fn from_ewkb_exact(hex: &str) -> Option<Value> {
    parse_ewkb(hex, false)
}

/// The GeoJSON the change trigger records, with every digit of the coordinates, with them
/// written as [`from_ewkb`] writes them.
pub fn round(value: &mut Value) {
    fn each(value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(each),
            Value::Number(n) if n.is_f64() => {
                let n = n.as_f64().unwrap_or_default();
                *value = number(rounded(n));
            }
            _ => {}
        }
    }
    if let Some(coordinates) = value.get_mut("coordinates") {
        each(coordinates);
    }
}

fn parse_ewkb(hex: &str, round: bool) -> Option<Value> {
    if !hex.is_ascii() || !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect();
    let bytes = bytes?;
    read(&mut bytes.as_slice(), round)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk::<N>()?;
    *bytes = rest;
    Some(*head)
}

// (whole numbers without a decimal point, as ST_AsGeoJSON writes them)
fn number(n: f64) -> Value {
    if n.fract() == 0.0 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// A coordinate as `ST_AsGeoJSON` writes it with 9 decimals: in exponent notation (9 decimals
/// to the mantissa) up to 1e-8, else rounded to 9 decimals.
fn rounded(n: f64) -> f64 {
    let text = if n.abs() <= 1e-8 {
        format!("{n:.9e}")
    } else {
        format!("{n:.9}")
    };
    text.parse().unwrap_or(n)
}

fn read(bytes: &mut &[u8], round: bool) -> Option<Value> {
    let little = take::<1>(bytes)?[0] == 1;
    let int = |bytes: &mut &[u8]| {
        let raw = take::<4>(bytes)?;
        Some(if little {
            u32::from_le_bytes(raw)
        } else {
            u32::from_be_bytes(raw)
        })
    };
    let float = |bytes: &mut &[u8]| {
        let raw = take::<8>(bytes)?;
        let n = if little {
            f64::from_le_bytes(raw)
        } else {
            f64::from_be_bytes(raw)
        };
        Some(number(if round { rounded(n) } else { n }))
    };
    let position = |bytes: &mut &[u8]| Some(json!([float(bytes)?, float(bytes)?]));
    let positions = |bytes: &mut &[u8]| {
        let count = int(bytes)?;
        (0..count)
            .map(|_| position(bytes))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array)
    };
    let mut kind = int(bytes)?;
    // the flag that says an SRID follows
    if kind & 0x2000_0000 != 0 {
        int(bytes)?;
        kind &= !0x2000_0000;
    }
    let coordinates = match kind {
        1 => position(bytes)?,
        2 => positions(bytes)?,
        3 => {
            let rings = int(bytes)?;
            Value::Array(
                (0..rings)
                    .map(|_| positions(bytes))
                    .collect::<Option<_>>()?,
            )
        }
        // the multi shapes hold whole geometries
        4..=6 => {
            let count = int(bytes)?;
            Value::Array(
                (0..count)
                    .map(|_| read(bytes, round).map(|part| part["coordinates"].clone()))
                    .collect::<Option<_>>()?,
            )
        }
        _ => return None,
    };
    // (the type codes follow the order of SHAPES)
    let name = SHAPES.get((kind as usize).checked_sub(1)?)?;
    Some(json!({ "type": name, "coordinates": coordinates }))
}

/// The SQL of the great-circle distance in kilometers between two places given in degrees:
/// NULL when a coordinate is.
pub fn distance_sql(lon1: &str, lat1: &str, lon2: &str, lat2: &str) -> String {
    // (least() passes over a NULL, which would make a missing place 20015 km away)
    format!(
        "(CASE WHEN num_nulls({lon1}, {lat1}, {lon2}, {lat2}) = 0 THEN \
         2 * {EARTH_KM} * asin(least(1, sqrt(power(sin(radians({lat2} - {lat1}) / 2), 2) + \
         cos(radians({lat1})) * cos(radians({lat2})) * power(sin(radians({lon2} - {lon1}) / 2), 2)))) END)"
    )
}

/// The SQL of the longitude and the latitude of a `geoPoint` column, as numbers.
pub fn lon_lat_sql(column: &str) -> (String, String) {
    (
        format!("_slonbase.to_num({column} ->> 'lon')"),
        format!("_slonbase.to_num({column} ->> 'lat')"),
    )
}

/// The SQL of the point of a `geoPoint` column, as its GiST index and the filters that use it
/// both write it.
pub fn point_sql(column: &str) -> String {
    let (lon, lat) = lon_lat_sql(column);
    format!("point({lon}, {lat})")
}

/// A box of degrees holding every place within `km` of a place, as
/// `[west, south, east, north]`. `None` when the arguments aren't a place and a distance.
pub fn around(lon: f64, lat: f64, km: f64) -> Option<[f64; 4]> {
    if !is_place(lon, lat) || !(0.0..).contains(&km) {
        return None;
    }
    // (a little wider than asked, for the rounding of the distance)
    let angle = km / EARTH_KM * 1.000_001 + 1e-9;
    let (south, north) = (lat - angle.to_degrees(), lat + angle.to_degrees());
    let everywhere = (-180.0, 180.0);
    let (west, east) = if south <= -90.0 || north >= 90.0 {
        everywhere
    } else {
        let width = angle.sin() / lat.to_radians().cos();
        let width = width.min(1.0).asin().to_degrees();
        // (across the antimeridian the longitudes don't narrow anything down)
        if width >= 90.0 || lon - width < -180.0 || lon + width > 180.0 {
            everywhere
        } else {
            (lon - width, lon + width)
        }
    };
    Some([west, south, east, north])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometries_are_checked() {
        let ring = json!([[0, 0], [1, 0], [1, 1], [0, 0]]);
        for (kind, coordinates) in [
            ("Point", json!([1.5, -2])),
            ("LineString", json!([[0, 0], [1, 1]])),
            ("Polygon", json!([ring])),
            ("MultiPoint", json!([[0, 0]])),
            ("MultiLineString", json!([[[0, 0], [1, 1]]])),
            ("MultiPolygon", json!([[ring]])),
        ] {
            let value = json!({ "type": kind, "coordinates": coordinates, "bbox": [] });
            let kept = geometry(&value, kind).unwrap();
            assert_eq!(kept, json!({ "type": kind, "coordinates": coordinates }));
        }
        for bad in [
            json!("Point"),
            json!({ "type": "GeometryCollection", "geometries": [] }),
            json!({ "type": "Point", "coordinates": [181, 0] }),
            json!({ "type": "Point", "coordinates": [1, 2, 3] }),
            json!({ "type": "LineString", "coordinates": [[0, 0]] }),
            json!({ "type": "LineString", "coordinates": [[0, 0], [180, 0]] }),
            json!({ "type": "Polygon", "coordinates": [[[0, 0], [1, 0], [1, 1]]] }),
            json!({ "type": "Polygon", "coordinates": [[[0, 0], [1, 0], [1, 1], [0, 1]]] }),
        ] {
            assert!(geometry(&bad, "").is_err(), "{bad}");
        }
        let point = json!({ "type": "Point", "coordinates": [0, 0] });
        assert!(geometry(&point, "Polygon").is_err());
    }

    #[test]
    fn what_postgresql_records_is_read() {
        let point = "0101000020E6100000000000000000F03F0000000000000040";
        assert_eq!(
            from_ewkb(point),
            Some(json!({ "type": "Point", "coordinates": [1, 2] }))
        );
        // coordinates as ST_AsGeoJSON(…, 9) writes them, and as stored
        let small = "0101000020E6100000BBBDD7D9DF7CFB3D4006C9FFFFFFEF3F";
        assert_eq!(
            from_ewkb(small),
            Some(json!({ "type": "Point", "coordinates": [4e-10, 1] }))
        );
        assert_eq!(
            from_ewkb_exact(small),
            Some(json!({ "type": "Point", "coordinates": [4e-10, 0.9999999996] }))
        );
        // and as the realtime trigger records them
        let mut recorded = json!({ "type": "Point", "coordinates": [4e-10, 0.9999999996] });
        round(&mut recorded);
        assert_eq!(recorded, from_ewkb(small).unwrap());
        let mut line =
            json!({ "type": "LineString", "coordinates": [[1, 2.5], [3.0000000001, 4]] });
        round(&mut line);
        assert_eq!(line["coordinates"], json!([[1, 2.5], [3, 4]]));
        assert_eq!(rounded(1.234567891234e-9), 1.234567891e-9);
        assert_eq!(rounded(1.5e-8), 0.000000015);
        assert_eq!(rounded(123.4567890125), 123.456789012);
        assert_eq!(from_ewkb("01010000"), None);
        assert_eq!(from_ewkb("zz"), None);
    }

    #[test]
    fn the_box_holds_the_circle() {
        let [west, south, east, north] = around(10.0, 60.0, 100.0).unwrap();
        assert!(south < 59.2 && north > 60.8 && west < 8.3 && east > 11.7);
        assert!(around(10.0, 60.0, 100.0).unwrap()[0] > 7.0);
        // around a pole and across the antimeridian, every longitude
        assert_eq!(around(0.0, 89.9, 100.0).unwrap()[0], -180.0);
        assert_eq!(around(179.9, 0.0, 100.0).unwrap()[2], 180.0);
        assert_eq!(around(0.0, 0.0, -1.0), None);
        assert_eq!(around(200.0, 0.0, 1.0), None);
    }
}
