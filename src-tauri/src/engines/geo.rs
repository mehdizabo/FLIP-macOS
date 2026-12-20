//! Point-only conversions between GPX, KML and GeoJSON.
//!
//! The shared representation is a list of named points. GPX input reads
//! `<wpt lat=".." lon="..">` elements and their `<name>` child, KML input
//! reads `<Placemark>` elements with a `<name>` and a `<Point><coordinates>`
//! (longitude, latitude[, altitude]), and GeoJSON input reads a
//! FeatureCollection of Point features (`geometry.coordinates` is
//! `[longitude, latitude]` and the name comes from `properties.name`).

use crate::core::policy::ext_lower;
use crate::engines::EngineError;
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use serde_json::{json, Value};
use std::fs;
use std::io::Cursor;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
struct GeoPoint {
    name: Option<String>,
    lat: f64,
    lon: f64,
    ele: Option<f64>,
}

fn conversion_failed(message: String) -> EngineError {
    EngineError::ConversionFailed(message)
}

fn xml_error(context: &str, err: quick_xml::Error) -> EngineError {
    conversion_failed(format!("Invalid {context}: {err}"))
}

fn attr_value(start: &BytesStart<'_>, local: &str) -> Option<String> {
    start
        .attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == local.as_bytes())
        .and_then(|a| a.unescape_value().ok())
        .map(|v| v.into_owned())
}

trait LocalName {
    fn local_name_string(&self) -> String;
}

impl LocalName for BytesStart<'_> {
    fn local_name_string(&self) -> String {
        String::from_utf8_lossy(self.local_name().as_ref()).into_owned()
    }
}

impl LocalName for BytesEnd<'_> {
    fn local_name_string(&self) -> String {
        String::from_utf8_lossy(self.local_name().as_ref()).into_owned()
    }
}

fn parse_attribute_coord(
    start: &BytesStart<'_>,
    attribute: &str,
    kind: &str,
) -> Result<f64, EngineError> {
    let raw = attr_value(start, attribute).ok_or_else(|| {
        conversion_failed(format!(
            "GPX waypoint is missing its `{attribute}` attribute"
        ))
    })?;
    raw.trim().parse::<f64>().map_err(|_| {
        conversion_failed(format!(
            "GPX waypoint has an invalid {kind} coordinate: `{raw}`"
        ))
    })
}

fn parse_gpx(raw: &str) -> Result<Vec<GeoPoint>, EngineError> {
    let mut reader = Reader::from_str(raw);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut points = Vec::new();
    let mut current: Option<(f64, f64, Option<String>)> = None;
    let mut in_name = false;
    let mut name_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name_string().as_str() {
                "wpt" => {
                    let lat = parse_attribute_coord(&e, "lat", "latitude")?;
                    let lon = parse_attribute_coord(&e, "lon", "longitude")?;
                    current = Some((lat, lon, None));
                }
                "name" if current.is_some() => {
                    in_name = true;
                    name_buf.clear();
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if e.local_name_string() == "wpt" {
                    let lat = parse_attribute_coord(&e, "lat", "latitude")?;
                    let lon = parse_attribute_coord(&e, "lon", "longitude")?;
                    points.push(GeoPoint {
                        name: None,
                        lat,
                        lon,
                        ele: None,
                    });
                }
            }
            Ok(Event::Text(t)) => {
                if in_name {
                    if let Ok(text) = t.unescape() {
                        name_buf.push_str(&text);
                    }
                }
            }
            Ok(Event::End(e)) => match e.local_name_string().as_str() {
                "name" if in_name => {
                    in_name = false;
                    let name = name_buf.trim().to_string();
                    if let Some(cur) = current.as_mut() {
                        cur.2 = (!name.is_empty()).then_some(name);
                    }
                }
                "wpt" => {
                    if let Some((lat, lon, name)) = current.take() {
                        points.push(GeoPoint {
                            name,
                            lat,
                            lon,
                            ele: None,
                        });
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => return Err(xml_error("GPX document", e)),
        }
        buf.clear();
    }
    Ok(points)
}

fn parse_kml_coordinates(text: &str) -> Result<(f64, f64, Option<f64>), EngineError> {
    let token = text
        .split_whitespace()
        .next()
        .ok_or_else(|| conversion_failed("KML Placemark has empty coordinates".to_string()))?;
    let fields: Vec<&str> = token.split(',').collect();
    if fields.len() < 2 {
        return Err(conversion_failed(format!(
            "Invalid KML coordinates: `{token}`"
        )));
    }
    let parse = |raw: &str| {
        raw.trim()
            .parse::<f64>()
            .map_err(|_| conversion_failed(format!("Invalid KML coordinates: `{token}`")))
    };
    let lon = parse(fields[0])?;
    let lat = parse(fields[1])?;
    let ele = if fields.len() > 2 && !fields[2].trim().is_empty() {
        Some(parse(fields[2])?)
    } else {
        None
    };
    Ok((lat, lon, ele))
}

fn parse_kml(raw: &str) -> Result<Vec<GeoPoint>, EngineError> {
    let mut reader = Reader::from_str(raw);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut points = Vec::new();
    let mut in_placemark = false;
    let mut in_point = false;
    let mut seen_point = false;
    let mut name: Option<String> = None;
    let mut coordinates: Option<(f64, f64, Option<f64>)> = None;
    let mut in_name = false;
    let mut in_coordinates = false;
    let mut text_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name_string().as_str() {
                "Placemark" => {
                    in_placemark = true;
                    in_point = false;
                    seen_point = false;
                    name = None;
                    coordinates = None;
                }
                "Point" if in_placemark => {
                    in_point = true;
                    seen_point = true;
                }
                "name" if in_placemark => {
                    in_name = true;
                    text_buf.clear();
                }
                "coordinates" if in_placemark && in_point => {
                    in_coordinates = true;
                    text_buf.clear();
                }
                _ => {}
            },
            Ok(Event::Text(t)) => {
                if in_name || in_coordinates {
                    if let Ok(text) = t.unescape() {
                        text_buf.push_str(&text);
                    }
                }
            }
            Ok(Event::End(e)) => match e.local_name_string().as_str() {
                "name" if in_name => {
                    in_name = false;
                    let value = text_buf.trim().to_string();
                    name = (!value.is_empty()).then_some(value);
                }
                "coordinates" if in_coordinates => {
                    in_coordinates = false;
                    coordinates = Some(parse_kml_coordinates(&text_buf)?);
                }
                "Point" => {
                    in_point = false;
                }
                "Placemark" if in_placemark => {
                    in_placemark = false;
                    if seen_point {
                        if let Some((lat, lon, ele)) = coordinates.take() {
                            points.push(GeoPoint {
                                name: name.take(),
                                lat,
                                lon,
                                ele,
                            });
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => return Err(xml_error("KML document", e)),
        }
        buf.clear();
    }
    Ok(points)
}

fn geojson_name(feature: &Value) -> Option<String> {
    feature
        .get("properties")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn geojson_point(feature: &Value) -> Option<GeoPoint> {
    let geometry = feature.get("geometry")?;
    if geometry.get("type").and_then(Value::as_str) != Some("Point") {
        return None;
    }
    let coordinates = geometry.get("coordinates")?.as_array()?;
    let lon = coordinates.first()?.as_f64()?;
    let lat = coordinates.get(1)?.as_f64()?;
    let ele = coordinates.get(2).and_then(Value::as_f64);
    Some(GeoPoint {
        name: geojson_name(feature),
        lat,
        lon,
        ele,
    })
}

fn parse_geojson(raw: &str) -> Result<Vec<GeoPoint>, EngineError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|e| conversion_failed(format!("Invalid GeoJSON document: {e}")))?;
    let feature_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let features: Vec<Value> = match feature_type {
        "FeatureCollection" => value
            .get("features")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                conversion_failed("GeoJSON FeatureCollection has no `features` array".to_string())
            })?,
        "Feature" => vec![value],
        "Point" => vec![json!({ "type": "Feature", "geometry": value, "properties": {} })],
        other => {
            return Err(conversion_failed(format!(
                "Unsupported GeoJSON document type: `{other}`"
            )))
        }
    };
    Ok(features.iter().filter_map(geojson_point).collect())
}

fn fmt_num(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e15 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

fn coordinate_text(point: &GeoPoint) -> String {
    match point.ele {
        Some(ele) => format!(
            "{},{},{}",
            fmt_num(point.lon),
            fmt_num(point.lat),
            fmt_num(ele)
        ),
        None => format!("{},{}", fmt_num(point.lon), fmt_num(point.lat)),
    }
}

fn write_text_element(
    writer: &mut Writer<Cursor<Vec<u8>>>,
    tag: &str,
    text: &str,
) -> Result<(), EngineError> {
    writer
        .write_event(Event::Start(BytesStart::new(tag)))
        .map_err(|e| conversion_failed(e.to_string()))?;
    writer
        .write_event(Event::Text(BytesText::new(text)))
        .map_err(|e| conversion_failed(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new(tag)))
        .map_err(|e| conversion_failed(e.to_string()))
}

fn finish_document(writer: Writer<Cursor<Vec<u8>>>) -> Result<String, EngineError> {
    let bytes = writer.into_inner().into_inner();
    String::from_utf8(bytes).map_err(|e| conversion_failed(e.to_string()))
}

fn to_gpx(points: &[GeoPoint]) -> Result<String, EngineError> {
    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), b' ', 2);
    writer
        .write_event(Event::Decl(BytesDecl::new(
            "1.0",
            Some("UTF-8"),
            Some("yes"),
        )))
        .map_err(|e| conversion_failed(e.to_string()))?;

    let mut root = BytesStart::new("gpx");
    root.push_attribute(("version", "1.1"));
    root.push_attribute(("creator", "FLIP"));
    root.push_attribute(("xmlns", "http://www.topografix.com/GPX/1/1"));
    writer
        .write_event(Event::Start(root))
        .map_err(|e| conversion_failed(e.to_string()))?;

    for point in points {
        let mut wpt = BytesStart::new("wpt");
        let lat = fmt_num(point.lat);
        let lon = fmt_num(point.lon);
        wpt.push_attribute(("lat", lat.as_str()));
        wpt.push_attribute(("lon", lon.as_str()));
        writer
            .write_event(Event::Start(wpt))
            .map_err(|e| conversion_failed(e.to_string()))?;
        if let Some(ele) = point.ele {
            write_text_element(&mut writer, "ele", &fmt_num(ele))?;
        }
        if let Some(name) = &point.name {
            write_text_element(&mut writer, "name", name)?;
        }
        writer
            .write_event(Event::End(BytesEnd::new("wpt")))
            .map_err(|e| conversion_failed(e.to_string()))?;
    }

    writer
        .write_event(Event::End(BytesEnd::new("gpx")))
        .map_err(|e| conversion_failed(e.to_string()))?;
    finish_document(writer)
}

fn to_kml(points: &[GeoPoint]) -> Result<String, EngineError> {
    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), b' ', 2);
    writer
        .write_event(Event::Decl(BytesDecl::new(
            "1.0",
            Some("UTF-8"),
            Some("yes"),
        )))
        .map_err(|e| conversion_failed(e.to_string()))?;

    let mut root = BytesStart::new("kml");
    root.push_attribute(("xmlns", "http://www.opengis.net/kml/2.2"));
    writer
        .write_event(Event::Start(root))
        .map_err(|e| conversion_failed(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("Document")))
        .map_err(|e| conversion_failed(e.to_string()))?;

    for point in points {
        writer
            .write_event(Event::Start(BytesStart::new("Placemark")))
            .map_err(|e| conversion_failed(e.to_string()))?;
        if let Some(name) = &point.name {
            write_text_element(&mut writer, "name", name)?;
        }
        writer
            .write_event(Event::Start(BytesStart::new("Point")))
            .map_err(|e| conversion_failed(e.to_string()))?;
        write_text_element(&mut writer, "coordinates", &coordinate_text(point))?;
        writer
            .write_event(Event::End(BytesEnd::new("Point")))
            .map_err(|e| conversion_failed(e.to_string()))?;
        writer
            .write_event(Event::End(BytesEnd::new("Placemark")))
            .map_err(|e| conversion_failed(e.to_string()))?;
    }

    writer
        .write_event(Event::End(BytesEnd::new("Document")))
        .map_err(|e| conversion_failed(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("kml")))
        .map_err(|e| conversion_failed(e.to_string()))?;
    finish_document(writer)
}

fn to_geojson(points: &[GeoPoint]) -> Result<String, EngineError> {
    let features: Vec<Value> = points
        .iter()
        .map(|point| {
            let mut coordinates = vec![json!(point.lon), json!(point.lat)];
            if let Some(ele) = point.ele {
                coordinates.push(json!(ele));
            }
            let properties = match &point.name {
                Some(name) => json!({ "name": name }),
                None => json!({}),
            };
            json!({
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": coordinates },
                "properties": properties,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({
        "type": "FeatureCollection",
        "features": features,
    }))
    .map_err(|e| conversion_failed(e.to_string()))
}

fn validate_points(points: &[GeoPoint]) -> Result<(), EngineError> {
    for point in points {
        let values = [point.lat, point.lon]
            .into_iter()
            .chain(point.ele)
            .collect::<Vec<_>>();
        if values.iter().any(|v| !v.is_finite())
            || !(-90.0..=90.0).contains(&point.lat)
            || !(-180.0..=180.0).contains(&point.lon)
        {
            return Err(conversion_failed(format!(
                "Point coordinates are out of range: lat={}, lon={}",
                point.lat, point.lon
            )));
        }
    }
    Ok(())
}

pub fn convert(source: &Path, format: &str, output: &Path) -> Result<(), EngineError> {
    let target = format.trim().trim_start_matches('.').to_ascii_uppercase();
    if !matches!(target.as_str(), "GPX" | "KML" | "GEOJSON") {
        return Err(EngineError::Unsupported(format!(
            "GeoJSON/GPX/KML conversion does not support output `{format}`"
        )));
    }

    let ext = ext_lower(source);
    let raw = fs::read_to_string(source).map_err(|e| {
        conversion_failed(format!(
            "Cannot read `{}` as UTF-8 text: {e}",
            source.display()
        ))
    })?;
    let points = match ext.as_str() {
        "gpx" => parse_gpx(&raw)?,
        "kml" => parse_kml(&raw)?,
        "geojson" => parse_geojson(&raw)?,
        other => {
            return Err(EngineError::Unsupported(format!(
                "GeoJSON/GPX/KML conversion does not support input `.{other}`"
            )))
        }
    };
    validate_points(&points)?;

    let rendered = match target.as_str() {
        "GPX" => to_gpx(&points)?,
        "KML" => to_kml(&points)?,
        _ => to_geojson(&points)?,
    };
    fs::write(output, rendered.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GPX_SOURCE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<gpx version="1.1" creator="test" xmlns="http://www.topografix.com/GPX/1/1">
  <wpt lat="45.4642" lon="9.19">
    <name>Café &amp; Bar</name>
  </wpt>
  <wpt lat="48.8566" lon="2.3522"></wpt>
</gpx>
"#;

    const KML_SOURCE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
  <Document>
    <Placemark>
      <name>Café &amp; Bar</name>
      <Point><coordinates>9.19,45.4642,122</coordinates></Point>
    </Placemark>
    <Placemark>
      <name>Second</name>
      <Point><coordinates>2.3522,48.8566</coordinates></Point>
    </Placemark>
  </Document>
</kml>
"#;

    const GEOJSON_SOURCE: &str = r#"{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "geometry": { "type": "Point", "coordinates": [9.19, 45.4642, 122] },
      "properties": { "name": "Café & Bar" }
    },
    {
      "type": "Feature",
      "geometry": { "type": "Point", "coordinates": [2.3522, 48.8566] },
      "properties": { "name": "Second" }
    }
  ]
}
"#;

    fn convert_and_reparse(
        dir: &Path,
        stem: &str,
        source_ext: &str,
        source_text: &str,
        target: &str,
    ) -> Vec<GeoPoint> {
        let source = dir.join(format!("{stem}.{source_ext}"));
        fs::write(&source, source_text).unwrap();
        let output = dir.join(format!("{stem}-out.{}", target.to_ascii_lowercase()));
        convert(&source, target, &output).unwrap();
        let rendered = fs::read_to_string(&output).unwrap();
        match target {
            "GPX" => parse_gpx(&rendered).unwrap(),
            "KML" => parse_kml(&rendered).unwrap(),
            _ => parse_geojson(&rendered).unwrap(),
        }
    }

    fn assert_first_point(points: &[GeoPoint], expect_ele: bool) {
        assert_eq!(points.len(), 2, "{points:?}");
        assert_eq!(points[0].name.as_deref(), Some("Café & Bar"));
        assert_eq!(points[0].lat, 45.4642);
        assert_eq!(points[0].lon, 9.19);
        if expect_ele {
            assert_eq!(points[0].ele, Some(122.0));
        }
        assert_eq!(points[1].lat, 48.8566);
        assert_eq!(points[1].lon, 2.3522);
    }

    #[test]
    fn gpx_converts_to_kml_and_geojson() {
        let dir = tempfile::tempdir().unwrap();
        let kml = convert_and_reparse(dir.path(), "route", "gpx", GPX_SOURCE, "KML");
        assert_first_point(&kml, false);
        assert_eq!(kml[1].name, None);

        let geojson = convert_and_reparse(dir.path(), "route", "gpx", GPX_SOURCE, "GEOJSON");
        assert_first_point(&geojson, false);
    }

    #[test]
    fn kml_converts_to_gpx_and_geojson() {
        let dir = tempfile::tempdir().unwrap();
        let gpx = convert_and_reparse(dir.path(), "route", "kml", KML_SOURCE, "GPX");
        assert_first_point(&gpx, false);
        assert_eq!(gpx[1].name.as_deref(), Some("Second"));

        let geojson = convert_and_reparse(dir.path(), "route", "kml", KML_SOURCE, "GEOJSON");
        assert_first_point(&geojson, true);
    }

    #[test]
    fn geojson_converts_to_gpx_and_kml() {
        let dir = tempfile::tempdir().unwrap();
        let gpx = convert_and_reparse(dir.path(), "route", "geojson", GEOJSON_SOURCE, "GPX");
        assert_first_point(&gpx, false);
        assert_eq!(gpx[1].name.as_deref(), Some("Second"));

        let kml = convert_and_reparse(dir.path(), "route", "geojson", GEOJSON_SOURCE, "KML");
        assert_first_point(&kml, true);
    }

    #[test]
    fn geo_output_escapes_names_as_xml() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("route.geojson");
        fs::write(&source, GEOJSON_SOURCE).unwrap();
        let output = dir.path().join("route.gpx");
        convert(&source, "GPX", &output).unwrap();
        let rendered = fs::read_to_string(&output).unwrap();
        assert!(rendered.contains("Café &amp; Bar"), "{rendered}");
        assert!(rendered.contains("lat=\"45.4642\""), "{rendered}");
        assert!(rendered.contains("lon=\"9.19\""), "{rendered}");
    }

    #[test]
    fn geo_rejects_unsupported_and_malformed_input() {
        let dir = tempfile::tempdir().unwrap();

        let text = dir.path().join("route.txt");
        fs::write(&text, "not geo").unwrap();
        let err = convert(&text, "GPX", &dir.path().join("route.gpx")).unwrap_err();
        assert!(matches!(err, EngineError::Unsupported(_)), "{err}");

        let bad = dir.path().join("route.geojson");
        fs::write(&bad, "{not json").unwrap();
        let err = convert(&bad, "GPX", &dir.path().join("bad.gpx")).unwrap_err();
        assert!(matches!(err, EngineError::ConversionFailed(_)), "{err}");

        let good = dir.path().join("good.gpx");
        fs::write(&good, GPX_SOURCE).unwrap();
        let err = convert(&good, "PNG", &dir.path().join("good.png")).unwrap_err();
        assert!(matches!(err, EngineError::Unsupported(_)), "{err}");
    }
}
