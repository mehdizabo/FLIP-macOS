//! Vector engine: SVG ↔ DXF, DXF → raster/PDF and the projection writers shared
//! with the 3D mesh engine (mesh → SVG/DXF).
//!
//! Ported from the Windows engine (`Mesh3DVectorGeoEngine.cs`): `ConvertSvgToDxf`,
//! `LoadDxfProjection`, `MeshToVector`, `WriteDxfHeader/Line/Footer`. The SVG parser
//! is a superset of the Windows one: it also flattens curves/arcs, applies affine
//! transforms and honours the root viewBox/width/height.

use crate::core::naming::format_extension;
use crate::core::preferences::AppPreferences;
use crate::engines::EngineError;
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const MAX_TEXT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_XML_ELEMENTS: usize = 1_000_000;
const MAX_ENTITIES: usize = 1_000_000;
const MAX_PATH_POINTS: usize = 1_000_000;
const MAX_DXF_PAIRS: usize = 5_000_000;
const MAX_CURVE_SEGMENTS: usize = 4096;
const MAX_CUBIC_DEPTH: u32 = 12;
/// Flattening tolerance for SVG curves/arcs, in user units.
const FLATTEN_TOLERANCE: f64 = 0.5;
const TAU: f64 = std::f64::consts::TAU;
/// Largest width/height attribute written on the generated SVG (keeps raster
/// encoders from allocating huge bitmaps when DXF coordinates span a big range).
const MAX_SVG_ATTR_SIDE: f64 = 2048.0;

// ── Public entry points ──────────────────────────────────────────────────────

/// Converts an SVG document to an ASCII DXF R12-style file.
pub fn svg_to_dxf(input: &Path, output: &Path) -> Result<(), EngineError> {
    let text = read_text_file(input)?;
    let shapes = parse_svg_shapes(&text)?;

    let mut out = String::new();
    write_dxf_header(&mut out);
    let mut written = 0usize;
    for shape in &shapes {
        if write_dxf_shape(&mut out, shape) {
            written += 1;
        }
    }
    // Windows emits a placeholder line when the SVG carried no drawable shape.
    if written == 0 {
        dxf_write_line(&mut out, 0.0, 0.0, 100.0, 100.0);
    }
    write_dxf_footer(&mut out);

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(output, out.as_bytes())?;
    Ok(())
}

/// Converts a DXF document to SVG, PNG, JPG/JPEG, WEBP, BMP or PDF.
pub fn dxf_convert(
    input: &Path,
    format: &str,
    staging_dir: &Path,
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<PathBuf, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    let fmt = format.trim().trim_start_matches('.').to_ascii_uppercase();
    if !matches!(
        fmt.as_str(),
        "SVG" | "PNG" | "JPG" | "JPEG" | "WEBP" | "BMP" | "PDF"
    ) {
        return Err(EngineError::Unsupported(format!(
            "DXF → {format} is not supported."
        )));
    }

    let text = read_text_file(input)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    unit_progress(25);

    let svg = dxf_to_svg(&text)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    if fmt == "SVG" {
        unit_progress(60);
        let out = staging_dir.join("output.svg");
        std::fs::write(&out, svg.as_bytes())?;
        crate::engines::validate_output(&out, "SVG")?;
        unit_progress(90);
        return Ok(out);
    }

    unit_progress(60);
    let tmp_svg = staging_dir.join("dxf-render.svg");
    std::fs::write(&tmp_svg, svg.as_bytes())?;
    let out = staging_dir.join(format!("output.{}", format_extension(&fmt)));
    let render = crate::engines::image::convert(
        &tmp_svg,
        &fmt,
        &out,
        staging_dir,
        crate::engines::image::ImageEncodeOptions {
            quality_pct: prefs.image_quality,
            preserve_exif: false,
            strip_gps_exif: false,
        },
        cancel,
    );
    let _ = std::fs::remove_file(&tmp_svg);
    render?;

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    unit_progress(90);
    Ok(out)
}

/// SVG document for an 800×800 isometric triangle projection (screen coordinates).
pub fn triangles_to_svg(triangles: &[[[f32; 2]; 3]]) -> String {
    let mut svg = String::new();
    svg.push_str(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"800\" height=\"800\" viewBox=\"0 0 800 800\">\n",
    );
    svg.push_str("<rect width=\"800\" height=\"800\" fill=\"#1a1a2e\"/>\n");
    svg.push_str(
        "<g stroke=\"#4cc9f0\" stroke-width=\"0.5\" fill=\"none\" opacity=\"0.8\">\n",
    );
    for t in triangles {
        let _ = writeln!(
            svg,
            "<polygon points=\"{},{} {},{} {},{}\"/>",
            fmt2(t[0][0]),
            fmt2(t[0][1]),
            fmt2(t[1][0]),
            fmt2(t[1][1]),
            fmt2(t[2][0]),
            fmt2(t[2][1])
        );
    }
    svg.push_str("</g>\n</svg>\n");
    svg
}

/// DXF document with one LINE per triangle edge; `triangles` are in screen
/// coordinates (y down), flipped back to model space with `canvas_height`.
pub fn triangles_to_dxf(triangles: &[[[f32; 2]; 3]], canvas_height: f32) -> String {
    let mut out = String::new();
    write_dxf_header(&mut out);
    let height = f64::from(canvas_height);
    if height.is_finite() {
        for t in triangles {
            let finite = t
                .iter()
                .all(|p| p[0].is_finite() && p[1].is_finite());
            if !finite {
                continue;
            }
            let ax = f64::from(t[0][0]);
            let ay = height - f64::from(t[0][1]);
            let bx = f64::from(t[1][0]);
            let by = height - f64::from(t[1][1]);
            let cx = f64::from(t[2][0]);
            let cy = height - f64::from(t[2][1]);
            dxf_write_line(&mut out, ax, ay, bx, by);
            dxf_write_line(&mut out, bx, by, cx, cy);
            dxf_write_line(&mut out, cx, cy, ax, ay);
        }
    }
    write_dxf_footer(&mut out);
    out
}

// ── Shared helpers ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

/// 2D affine transform `[a c e; b d f; 0 0 1]` (SVG order: `matrix(a b c d e f)`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Affine {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Affine {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn apply(&self, p: Point) -> Point {
        Point {
            x: self.a * p.x + self.c * p.y + self.e,
            y: self.b * p.x + self.d * p.y + self.f,
        }
    }

    /// Matrix product `self * other`: `other` applies first, then `self`.
    fn mul(&self, other: &Affine) -> Affine {
        Affine {
            a: self.a * other.a + self.c * other.b,
            b: self.b * other.a + self.d * other.b,
            c: self.a * other.c + self.c * other.d,
            d: self.b * other.c + self.d * other.d,
            e: self.a * other.e + self.c * other.f + self.e,
            f: self.b * other.e + self.d * other.f + self.f,
        }
    }

    fn translate(tx: f64, ty: f64) -> Self {
        Self {
            e: tx,
            f: ty,
            ..Self::IDENTITY
        }
    }

    fn scale(sx: f64, sy: f64) -> Self {
        Self {
            a: sx,
            d: sy,
            ..Self::IDENTITY
        }
    }

    fn rotate_deg(deg: f64) -> Self {
        let (sin, cos) = deg.to_radians().sin_cos();
        Self {
            a: cos,
            b: sin,
            c: -sin,
            d: cos,
            e: 0.0,
            f: 0.0,
        }
    }
}

fn read_text_file(input: &Path) -> Result<String, EngineError> {
    let meta = std::fs::metadata(input)?;
    if !meta.is_file() {
        return Err(EngineError::ConversionFailed(format!(
            "Not a regular file: {}",
            input.display()
        )));
    }
    if meta.len() > MAX_TEXT_BYTES {
        return Err(EngineError::ConversionFailed(format!(
            "Input exceeds {} MiB safety limit",
            MAX_TEXT_BYTES / (1024 * 1024)
        )));
    }
    let bytes = std::fs::read(input)?;
    String::from_utf8(bytes).map_err(|_| {
        EngineError::ConversionFailed(format!("Input is not valid UTF-8: {}", input.display()))
    })
}

fn fmt2(v: f32) -> String {
    if !v.is_finite() || v == 0.0 {
        "0.00".to_string()
    } else {
        format!("{v:.2}")
    }
}

fn fmt6(v: f64) -> String {
    if !v.is_finite() || v == 0.0 {
        return "0.000000".to_string();
    }
    let s = format!("{v:.6}");
    if s == "-0.000000" {
        "0.000000".to_string()
    } else {
        s
    }
}

/// Shortest round-trip number formatting for SVG output (`"-0"` normalised).
fn fmt_r(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

/// Scans an SVG/DXF-style floating point number starting at byte `start`.
/// Returns the value and the byte index just past the number.
fn scan_number(s: &str, start: usize) -> Option<(f64, usize)> {
    let b = s.as_bytes();
    let mut i = start;
    if i >= b.len() {
        return None;
    }
    if b[i] == b'+' || b[i] == b'-' {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i - int_start;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        digits += i - frac_start;
    }
    if digits == 0 {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            i = j;
        }
    }
    let value: f64 = s[start..i].parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some((value, i))
}

// ── DXF writer helpers ───────────────────────────────────────────────────────

fn write_dxf_header(out: &mut String) {
    out.push_str(concat!(
        "0\nSECTION\n2\nHEADER\n",
        "9\n$ACADVER\n1\nAC1009\n",
        "9\n$INSBASE\n10\n0.0\n20\n0.0\n30\n0.0\n",
        "0\nENDSEC\n",
        "0\nSECTION\n2\nTABLES\n",
        "0\nTABLE\n2\nLTYPE\n70\n1\n",
        "0\nLTYPE\n2\nCONTINUOUS\n70\n0\n3\nSolid line\n72\n65\n73\n0\n40\n0.0\n",
        "0\nENDTAB\n",
        "0\nTABLE\n2\nLAYER\n70\n1\n",
        "0\nLAYER\n2\n0\n70\n0\n62\n7\n6\nCONTINUOUS\n",
        "0\nENDTAB\n",
        "0\nENDSEC\n",
        "0\nSECTION\n2\nENTITIES\n",
    ));
}

fn write_dxf_footer(out: &mut String) {
    out.push_str("0\nENDSEC\n0\nEOF\n");
}

fn dxf_write_line(out: &mut String, x1: f64, y1: f64, x2: f64, y2: f64) {
    let _ = write!(
        out,
        "0\nLINE\n8\n0\n10\n{}\n20\n{}\n30\n0.0\n11\n{}\n21\n{}\n31\n0.0\n",
        fmt6(x1),
        fmt6(y1),
        fmt6(x2),
        fmt6(y2)
    );
}

fn dxf_write_circle(out: &mut String, cx: f64, cy: f64, radius: f64) {
    let _ = write!(
        out,
        "0\nCIRCLE\n8\n0\n10\n{}\n20\n{}\n30\n0.0\n40\n{}\n",
        fmt6(cx),
        fmt6(cy),
        fmt6(radius)
    );
}

fn dxf_write_ellipse(out: &mut String, cx: f64, cy: f64, mx: f64, my: f64, ratio: f64) {
    let _ = write!(
        out,
        "0\nELLIPSE\n8\n0\n10\n{}\n20\n{}\n30\n0.0\n11\n{}\n21\n{}\n31\n0.0\n40\n{}\n41\n0.0\n42\n6.283185307179586\n",
        fmt6(cx),
        fmt6(cy),
        fmt6(mx),
        fmt6(my),
        fmt6(ratio)
    );
}

fn dxf_write_lwpolyline(out: &mut String, points: &[Point], closed: bool) {
    let _ = write!(
        out,
        "0\nLWPOLYLINE\n8\n0\n90\n{}\n70\n{}\n",
        points.len(),
        if closed { 1 } else { 0 }
    );
    for p in points {
        let _ = write!(out, "10\n{}\n20\n{}\n", fmt6(p.x), fmt6(p.y));
    }
}

// ── SVG → DXF parsing ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum DxfShape {
    Line {
        a: Point,
        b: Point,
    },
    Circle {
        center: Point,
        radius: f64,
    },
    Ellipse {
        center: Point,
        rx: f64,
        ry: f64,
        rotation_deg: f64,
    },
    Polyline {
        points: Vec<Point>,
        closed: bool,
    },
}

fn svg_err(msg: impl Into<String>) -> EngineError {
    EngineError::ConversionFailed(format!("SVG non valido: {}", msg.into()))
}

fn local_name_bytes(raw: &[u8]) -> &[u8] {
    match raw.iter().rposition(|&b| b == b':') {
        Some(i) => &raw[i + 1..],
        None => raw,
    }
}

fn local_name_string(raw: &[u8]) -> String {
    String::from_utf8_lossy(local_name_bytes(raw)).into_owned()
}

fn read_xml_attrs(e: &BytesStart<'_>) -> Result<HashMap<String, String>, EngineError> {
    let mut map = HashMap::new();
    for attr in e.attributes() {
        let attr = attr.map_err(|err| svg_err(format!("attributo malformato: {err}")))?;
        let key = local_name_string(attr.key.as_ref());
        let value = attr
            .unescape_value()
            .map_err(|err| svg_err(format!("valore attributo malformato: {err}")))?;
        map.insert(key, value.trim().to_string());
    }
    Ok(map)
}

/// Strict list of numbers (whitespace/comma separated), like the C# `SvgNumbers`.
fn parse_svg_numbers(raw: &str) -> Result<Vec<f64>, EngineError> {
    let s = raw.trim();
    let b = s.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();
    loop {
        while pos < b.len() && (b[pos].is_ascii_whitespace() || b[pos] == b',') {
            pos += 1;
        }
        if pos >= b.len() {
            break;
        }
        let Some((v, end)) = scan_number(s, pos) else {
            return Err(svg_err(format!("elenco di numeri non valido: {raw}")));
        };
        out.push(v);
        pos = end;
        if out.len() > MAX_ENTITIES {
            return Err(svg_err("troppi numeri in un attributo SVG"));
        }
    }
    Ok(out)
}

fn svg_length(raw: &str, reference: f64) -> Result<f64, EngineError> {
    let value = raw.trim();
    let Some((num, end)) = scan_number(value, 0) else {
        return Err(svg_err(format!("misura non valida: {value}")));
    };
    let unit = value[end..].trim();
    let factor = match unit {
        "" | "px" => 1.0,
        "%" => reference / 100.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "pt" => 96.0 / 72.0,
        "pc" => 16.0,
        _ => {
            return Err(EngineError::Unsupported(format!(
                "Unità SVG non supportata: {value}."
            )))
        }
    };
    Ok(num * factor)
}

/// Lenient attribute number: first number found anywhere in the value, else 0
/// (mirrors the C# `ParseSvgAttr` used by `ConvertSvgToDxf`).
fn svg_attr_number(attrs: &HashMap<String, String>, name: &str) -> f64 {
    let Some(raw) = attrs.get(name) else {
        return 0.0;
    };
    let trimmed = raw.trim();
    let mut i = 0usize;
    while i < trimmed.len() {
        if let Some((v, _)) = scan_number(trimmed, i) {
            return v;
        }
        i += trimmed[i..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
    }
    0.0
}

fn transform_matrix(name: &str, args: &[f64]) -> Option<Affine> {
    match (name, args.len()) {
        ("matrix", 6) => Some(Affine {
            a: args[0],
            b: args[1],
            c: args[2],
            d: args[3],
            e: args[4],
            f: args[5],
        }),
        ("translate", 1) => Some(Affine::translate(args[0], 0.0)),
        ("translate", 2) => Some(Affine::translate(args[0], args[1])),
        ("scale", 1) => Some(Affine::scale(args[0], args[0])),
        ("scale", 2) => Some(Affine::scale(args[0], args[1])),
        ("rotate", 1) => Some(Affine::rotate_deg(args[0])),
        ("rotate", 3) => {
            let cx = args[1];
            let cy = args[2];
            Some(
                Affine::translate(cx, cy)
                    .mul(&Affine::rotate_deg(args[0]))
                    .mul(&Affine::translate(-cx, -cy)),
            )
        }
        ("skewX", 1) => Some(Affine {
            c: args[0].to_radians().tan(),
            ..Affine::IDENTITY
        }),
        ("skewY", 1) => Some(Affine {
            b: args[0].to_radians().tan(),
            ..Affine::IDENTITY
        }),
        _ => None,
    }
}

fn parse_transform(raw: &str) -> Result<Affine, EngineError> {
    let mut total = Affine::IDENTITY;
    let b = raw.as_bytes();
    let mut pos = 0usize;
    loop {
        while pos < b.len() && (b[pos].is_ascii_whitespace() || b[pos] == b',') {
            pos += 1;
        }
        if pos >= b.len() {
            break;
        }
        let name_start = pos;
        while pos < b.len() && b[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        if pos == name_start {
            return Err(svg_err(format!("trasformazione non valida: {raw}")));
        }
        let name = &raw[name_start..pos];
        while pos < b.len() && b[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= b.len() || b[pos] != b'(' {
            return Err(svg_err(format!("trasformazione non valida: {raw}")));
        }
        pos += 1;
        let args_start = pos;
        while pos < b.len() && b[pos] != b')' {
            pos += 1;
        }
        if pos >= b.len() {
            return Err(svg_err(format!("trasformazione non valida: {raw}")));
        }
        let args_raw = &raw[args_start..pos];
        pos += 1;
        let args = parse_svg_numbers(args_raw)?;
        let matrix = transform_matrix(name, &args).ok_or_else(|| {
            EngineError::Unsupported(format!("Trasformazione SVG non supportata: {name}."))
        })?;
        total = total.mul(&matrix);
    }
    Ok(total)
}

fn parse_transform_attr(attrs: &HashMap<String, String>) -> Result<Affine, EngineError> {
    match attrs.get("transform") {
        Some(raw) => parse_transform(raw),
        None => Ok(Affine::IDENTITY),
    }
}

/// Root viewBox/width/height mapping, following the C# `LoadViewport` rules
/// (uniform `xMidYMid meet` fit).
fn root_viewport_transform(attrs: &HashMap<String, String>) -> Result<Affine, EngineError> {
    let raw_box = attrs.get("viewBox").map(|s| s.trim()).unwrap_or("");
    if raw_box.is_empty() {
        return Ok(Affine::IDENTITY);
    }
    let numbers = parse_svg_numbers(raw_box)?;
    if numbers.len() != 4 || numbers[2] <= 0.0 || numbers[3] <= 0.0 {
        return Err(svg_err("viewBox non valido o vuoto"));
    }
    let (vx, vy, vw, vh) = (numbers[0], numbers[1], numbers[2], numbers[3]);
    let width_attr = attrs.get("width").map(String::as_str);
    let height_attr = attrs.get("height").map(String::as_str);
    let mut width = match width_attr {
        Some(w) => svg_length(w, vw)?,
        None => vw,
    };
    let mut height = match height_attr {
        Some(h) => svg_length(h, vh)?,
        None => vh,
    };
    if width_attr.is_none() && height_attr.is_some() {
        width *= height / vh;
    }
    if height_attr.is_none() && width_attr.is_some() {
        height *= width / vw;
    }
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(svg_err("dimensioni non valide"));
    }
    let scale = (width / vw).min(height / vh);
    let tx = (width - vw * scale) / 2.0;
    let ty = (height - vh * scale) / 2.0;
    Ok(Affine {
        a: scale,
        b: 0.0,
        c: 0.0,
        d: scale,
        e: tx - vx * scale,
        f: ty - vy * scale,
    })
}

fn is_skipped_element(name: &str) -> bool {
    matches!(
        name,
        "defs"
            | "title"
            | "desc"
            | "metadata"
            | "style"
            | "script"
            | "clipPath"
            | "clippath"
            | "mask"
            | "symbol"
            | "marker"
            | "pattern"
            | "linearGradient"
            | "radialGradient"
            | "filter"
    )
}

fn is_shape_element(name: &str) -> bool {
    matches!(
        name,
        "line" | "rect" | "circle" | "ellipse" | "polyline" | "polygon" | "path"
    )
}

struct Frame {
    name: String,
    matrix: Affine,
    skip: bool,
}

fn clean_points(points: &mut Vec<Point>) {
    let mut dedup: Vec<Point> = Vec::with_capacity(points.len());
    for &p in points.iter() {
        if !p.is_finite() {
            continue;
        }
        if dedup.last() == Some(&p) {
            continue;
        }
        dedup.push(p);
    }
    *points = dedup;
}

fn push_shape(shapes: &mut Vec<DxfShape>, shape: DxfShape) -> Result<(), EngineError> {
    if shapes.len() >= MAX_ENTITIES {
        return Err(svg_err("troppe entità vettoriali"));
    }
    shapes.push(shape);
    Ok(())
}

fn process_shape(
    name: &str,
    attrs: &HashMap<String, String>,
    m: &Affine,
    shapes: &mut Vec<DxfShape>,
) -> Result<(), EngineError> {
    match name {
        "line" => {
            let x1 = svg_attr_number(attrs, "x1");
            let y1 = svg_attr_number(attrs, "y1");
            let x2 = svg_attr_number(attrs, "x2");
            let y2 = svg_attr_number(attrs, "y2");
            let a = m.apply(Point { x: x1, y: y1 });
            let b = m.apply(Point { x: x2, y: y2 });
            if a.is_finite() && b.is_finite() {
                push_shape(shapes, DxfShape::Line { a, b })?;
            }
        }
        "rect" => {
            let x = svg_attr_number(attrs, "x");
            let y = svg_attr_number(attrs, "y");
            let w = svg_attr_number(attrs, "width");
            let h = svg_attr_number(attrs, "height");
            if w > 0.0 && h > 0.0 {
                let corners = [
                    Point { x, y },
                    Point { x: x + w, y },
                    Point { x: x + w, y: y + h },
                    Point { x, y: y + h },
                ];
                let pts: Vec<Point> = corners.iter().map(|&p| m.apply(p)).collect();
                if pts.iter().all(|p| p.is_finite()) {
                    for i in 0..4 {
                        push_shape(
                            shapes,
                            DxfShape::Line {
                                a: pts[i],
                                b: pts[(i + 1) % 4],
                            },
                        )?;
                    }
                }
            }
        }
        "circle" => {
            let cx = svg_attr_number(attrs, "cx");
            let cy = svg_attr_number(attrs, "cy");
            let r = svg_attr_number(attrs, "r");
            if r > 0.0 {
                emit_ellipse_like(shapes, Point { x: cx, y: cy }, r, m, None)?;
            }
        }
        "ellipse" => {
            let cx = svg_attr_number(attrs, "cx");
            let cy = svg_attr_number(attrs, "cy");
            let rx = svg_attr_number(attrs, "rx");
            let ry = svg_attr_number(attrs, "ry");
            if rx > 0.0 && ry > 0.0 {
                emit_ellipse_like(shapes, Point { x: cx, y: cy }, rx, m, Some(ry))?;
            }
        }
        "polyline" | "polygon" => {
            let closed = name == "polygon";
            let raw = attrs.get("points").map(String::as_str).unwrap_or("");
            let numbers = parse_svg_numbers(raw)?;
            if numbers.len() % 2 != 0 {
                return Err(svg_err("coordinate non complete"));
            }
            if numbers.is_empty() {
                return Ok(());
            }
            let mut pts: Vec<Point> = numbers
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| m.apply(Point { x: c[0], y: c[1] }))
                .collect();
            clean_points(&mut pts);
            if closed && pts.len() >= 2 && pts.first() == pts.last() {
                pts.pop();
            }
            if pts.len() >= 2 {
                push_shape(shapes, DxfShape::Polyline { points: pts, closed })?;
            }
        }
        "path" => {
            let raw = attrs.get("d").map(String::as_str).unwrap_or("");
            if raw.trim().is_empty() {
                return Ok(());
            }
            let subpaths = parse_path_data(raw)?;
            for sub in subpaths {
                let mut pts: Vec<Point> = sub.points.iter().map(|&p| m.apply(p)).collect();
                clean_points(&mut pts);
                if sub.closed && pts.len() >= 2 && pts.first() == pts.last() {
                    pts.pop();
                }
                if pts.len() >= 2 {
                    push_shape(
                        shapes,
                        DxfShape::Polyline {
                            points: pts,
                            closed: sub.closed,
                        },
                    )?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn emit_ellipse_like(
    shapes: &mut Vec<DxfShape>,
    center: Point,
    rx_user: f64,
    m: &Affine,
    ry_user: Option<f64>,
) -> Result<(), EngineError> {
    let ry_user = ry_user.unwrap_or(rx_user);
    let center_t = m.apply(center);
    let sx = (m.a * m.a + m.b * m.b).sqrt();
    let sy = (m.c * m.c + m.d * m.d).sqrt();
    let rx = rx_user * sx;
    let ry = ry_user * sy;
    if !center_t.is_finite()
        || !rx.is_finite()
        || !ry.is_finite()
        || rx <= 0.0
        || ry <= 0.0
    {
        return Ok(());
    }
    let rotation_deg = if m.b == 0.0 && m.a == 0.0 {
        0.0
    } else {
        m.b.atan2(m.a).to_degrees()
    };
    if (rx - ry).abs() <= 1e-6 * rx.max(ry) {
        push_shape(
            shapes,
            DxfShape::Circle {
                center: center_t,
                radius: rx.max(ry),
            },
        )
    } else {
        push_shape(
            shapes,
            DxfShape::Ellipse {
                center: center_t,
                rx,
                ry,
                rotation_deg,
            },
        )
    }
}

fn handle_svg_element(
    name: &str,
    attrs: &HashMap<String, String>,
    is_empty: bool,
    stack: &mut Vec<Frame>,
    shapes: &mut Vec<DxfShape>,
    seen_root: &mut bool,
) -> Result<(), EngineError> {
    if stack.is_empty() {
        if *seen_root {
            return Err(svg_err("più elementi radice"));
        }
        *seen_root = true;
        if name != "svg" {
            return Err(EngineError::ConversionFailed(
                "Elemento radice SVG assente.".to_string(),
            ));
        }
        let own = parse_transform_attr(attrs)?;
        let viewport = root_viewport_transform(attrs)?;
        let matrix = own.mul(&viewport);
        if !is_empty {
            stack.push(Frame {
                name: name.to_string(),
                matrix,
                skip: false,
            });
        }
        return Ok(());
    }

    let parent = stack.last().expect("stack checked non-empty");
    let parent_matrix = parent.matrix;
    let parent_skip = parent.skip;

    if parent_skip || is_skipped_element(name) {
        if !is_empty {
            stack.push(Frame {
                name: name.to_string(),
                matrix: parent_matrix,
                skip: true,
            });
        }
        return Ok(());
    }

    let own = parse_transform_attr(attrs)?;
    let matrix = parent_matrix.mul(&own);
    if name == "g" || name == "a" || name == "svg" {
        if !is_empty {
            stack.push(Frame {
                name: name.to_string(),
                matrix,
                skip: false,
            });
        }
    } else if is_shape_element(name) {
        process_shape(name, attrs, &matrix, shapes)?;
        if !is_empty {
            stack.push(Frame {
                name: name.to_string(),
                matrix,
                skip: true,
            });
        }
    } else if !is_empty {
        stack.push(Frame {
            name: name.to_string(),
            matrix: parent_matrix,
            skip: true,
        });
    }
    Ok(())
}

fn parse_svg_shapes(text: &str) -> Result<Vec<DxfShape>, EngineError> {
    let mut reader = quick_xml::Reader::from_str(text);
    let mut buf: Vec<u8> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut shapes: Vec<DxfShape> = Vec::new();
    let mut seen_root = false;
    let mut elements = 0usize;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                elements += 1;
                if elements > MAX_XML_ELEMENTS {
                    return Err(svg_err("troppi elementi XML"));
                }
                let name = local_name_string(e.name().as_ref());
                let attrs = read_xml_attrs(&e)?;
                handle_svg_element(&name, &attrs, false, &mut stack, &mut shapes, &mut seen_root)?;
            }
            Ok(Event::Empty(e)) => {
                elements += 1;
                if elements > MAX_XML_ELEMENTS {
                    return Err(svg_err("troppi elementi XML"));
                }
                let name = local_name_string(e.name().as_ref());
                let attrs = read_xml_attrs(&e)?;
                handle_svg_element(&name, &attrs, true, &mut stack, &mut shapes, &mut seen_root)?;
            }
            Ok(Event::End(e)) => {
                let name = local_name_string(e.name().as_ref());
                match stack.pop() {
                    Some(frame) if frame.name == name => {}
                    Some(_) => return Err(svg_err("tag di chiusura non corrispondente")),
                    None => return Err(svg_err("tag di chiusura inatteso")),
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(svg_err(format!("XML malformato: {err}"))),
        }
        buf.clear();
    }

    if !seen_root {
        return Err(EngineError::ConversionFailed(
            "Elemento radice SVG assente.".to_string(),
        ));
    }
    if !stack.is_empty() {
        return Err(svg_err("documento XML troncato o elemento non chiuso"));
    }
    Ok(shapes)
}

// ── SVG path flattening ──────────────────────────────────────────────────────

struct PathSubpath {
    points: Vec<Point>,
    closed: bool,
}

fn path_err(msg: &str) -> EngineError {
    EngineError::ConversionFailed(format!("Path SVG non valido: {msg}."))
}

fn midpoint(a: Point, b: Point) -> Point {
    Point {
        x: (a.x + b.x) / 2.0,
        y: (a.y + b.y) / 2.0,
    }
}

fn point_line_distance(p: Point, a: Point, b: Point) -> f64 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-18 {
        return ((p.x - a.x).powi(2) + (p.y - a.y).powi(2)).sqrt();
    }
    ((p.x - a.x) * dy - (p.y - a.y) * dx).abs() / len2.sqrt()
}

fn flatten_cubic(
    out: &mut Vec<Point>,
    p0: Point,
    p1: Point,
    p2: Point,
    p3: Point,
    tol: f64,
    depth: u32,
) {
    if depth >= MAX_CUBIC_DEPTH
        || (point_line_distance(p1, p0, p3) <= tol && point_line_distance(p2, p0, p3) <= tol)
    {
        out.push(p3);
        return;
    }
    let p01 = midpoint(p0, p1);
    let p12 = midpoint(p1, p2);
    let p23 = midpoint(p2, p3);
    let p012 = midpoint(p01, p12);
    let p123 = midpoint(p12, p23);
    let p0123 = midpoint(p012, p123);
    flatten_cubic(out, p0, p01, p012, p0123, tol, depth + 1);
    flatten_cubic(out, p0123, p123, p23, p3, tol, depth + 1);
}

fn flatten_quad(out: &mut Vec<Point>, p0: Point, q: Point, p2: Point, tol: f64) {
    let c1 = Point {
        x: p0.x + 2.0 / 3.0 * (q.x - p0.x),
        y: p0.y + 2.0 / 3.0 * (q.y - p0.y),
    };
    let c2 = Point {
        x: p2.x + 2.0 / 3.0 * (q.x - p2.x),
        y: p2.y + 2.0 / 3.0 * (q.y - p2.y),
    };
    flatten_cubic(out, p0, c1, c2, p2, tol, 0);
}

/// SVG endpoint-parameterised arc → points (excluding the start, ending at `to`).
fn flatten_arc(
    from: Point,
    to: Point,
    rx_in: f64,
    ry_in: f64,
    x_rot_deg: f64,
    large_arc: bool,
    sweep: bool,
) -> Vec<Point> {
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if rx == 0.0 || ry == 0.0 || (from.x == to.x && from.y == to.y) {
        return vec![to];
    }
    let phi = x_rot_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx2 = (from.x - to.x) / 2.0;
    let dy2 = (from.y - to.y) / 2.0;
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = rx2 * y1p2 + ry2 * x1p2;
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = if den <= 0.0 {
        0.0
    } else {
        (num / den).sqrt() * sign
    };
    let cxp = coef * (rx * y1p / ry);
    let cyp = -coef * (ry * x1p / rx);
    let cx = cos_phi * cxp - sin_phi * cyp + (from.x + to.x) / 2.0;
    let cy = sin_phi * cxp + cos_phi * cyp + (from.y + to.y) / 2.0;
    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;
    let theta1 = uy.atan2(ux);
    let mut delta = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    if !sweep && delta > 0.0 {
        delta -= TAU;
    }
    if sweep && delta < 0.0 {
        delta += TAU;
    }
    let rmax = rx.max(ry);
    let step = if rmax <= FLATTEN_TOLERANCE {
        std::f64::consts::FRAC_PI_4
    } else {
        let c = (1.0 - FLATTEN_TOLERANCE / rmax).clamp(-1.0, 1.0);
        (2.0 * c.acos()).max(0.01)
    };
    let n = ((delta.abs() / step).ceil() as usize).clamp(1, MAX_CURVE_SEGMENTS);
    let mut pts = Vec::with_capacity(n);
    for i in 1..=n {
        let t = theta1 + delta * (i as f64) / (n as f64);
        let (st, ct) = t.sin_cos();
        let x = cx + rx * ct * cos_phi - ry * st * sin_phi;
        let y = cy + rx * ct * sin_phi + ry * st * cos_phi;
        pts.push(Point { x, y });
    }
    if let Some(last) = pts.last_mut() {
        *last = to;
    }
    pts
}

struct PathScanner<'a> {
    s: &'a str,
    b: &'a [u8],
    pos: usize,
    total_points: usize,
}

impl<'a> PathScanner<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s,
            b: s.as_bytes(),
            pos: 0,
            total_points: 0,
        }
    }

    fn skip_sep(&mut self) {
        while self.pos < self.b.len() {
            let c = self.b[self.pos];
            if c.is_ascii_whitespace() || c == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn read_number(&mut self) -> Result<f64, EngineError> {
        self.skip_sep();
        if self.pos >= self.b.len() {
            return Err(path_err("numero mancante"));
        }
        match scan_number(self.s, self.pos) {
            Some((v, end)) => {
                self.pos = end;
                Ok(v)
            }
            None => Err(path_err("numero non valido")),
        }
    }

    fn read_flag(&mut self) -> Result<bool, EngineError> {
        self.skip_sep();
        match self.b.get(self.pos) {
            Some(b'0') => {
                self.pos += 1;
                Ok(false)
            }
            Some(b'1') => {
                self.pos += 1;
                Ok(true)
            }
            _ => Err(path_err("flag arco non valido")),
        }
    }
}

fn push_path_point(
    sc: &mut PathScanner<'_>,
    sub: &mut Vec<Point>,
    p: Point,
) -> Result<(), EngineError> {
    if !p.is_finite() {
        return Err(path_err("coordinate non finite"));
    }
    sc.total_points += 1;
    if sc.total_points > MAX_PATH_POINTS {
        return Err(path_err("path troppo complesso"));
    }
    sub.push(p);
    Ok(())
}

fn ensure_subpath(sub: &mut Vec<Point>, cur: Point) {
    if sub.is_empty() {
        sub.push(cur);
    }
}

fn flush_subpath(out: &mut Vec<PathSubpath>, sub: &mut Vec<Point>, closed: bool) {
    if sub.is_empty() {
        return;
    }
    let mut pts = std::mem::take(sub);
    clean_points(&mut pts);
    if closed && pts.len() >= 2 && pts.first() == pts.last() {
        pts.pop();
    }
    if pts.len() >= 2 {
        out.push(PathSubpath { points: pts, closed });
    }
}

fn parse_path_data(d: &str) -> Result<Vec<PathSubpath>, EngineError> {
    let mut sc = PathScanner::new(d);
    let mut out: Vec<PathSubpath> = Vec::new();
    let mut sub: Vec<Point> = Vec::new();
    let mut cur = Point { x: 0.0, y: 0.0 };
    let mut start = cur;
    let mut cmd: Option<char> = None;
    let mut last_cmd = ' ';
    let mut cubic_ctrl: Option<Point> = None;
    let mut quad_ctrl: Option<Point> = None;
    let mut first_command = true;

    loop {
        sc.skip_sep();
        if sc.pos >= sc.b.len() {
            break;
        }
        let byte = sc.b[sc.pos];
        if byte.is_ascii_alphabetic() {
            cmd = Some(byte as char);
            sc.pos += 1;
            if first_command && !matches!(byte, b'M' | b'm') {
                return Err(path_err("deve iniziare con M"));
            }
            first_command = false;
        } else if cmd.is_none() {
            return Err(path_err("comando mancante"));
        }
        let c = cmd.ok_or_else(|| path_err("comando mancante"))?;
        let rel = c.is_ascii_lowercase();
        let upper = c.to_ascii_uppercase();

        match upper {
            'Z' => {
                flush_subpath(&mut out, &mut sub, true);
                cur = start;
                last_cmd = 'Z';
                cubic_ctrl = None;
                quad_ctrl = None;
                cmd = None;
            }
            'M' => {
                let x = sc.read_number()?;
                let y = sc.read_number()?;
                let p = if rel {
                    Point {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                } else {
                    Point { x, y }
                };
                flush_subpath(&mut out, &mut sub, false);
                sub.push(p);
                cur = p;
                start = p;
                last_cmd = upper;
                cubic_ctrl = None;
                quad_ctrl = None;
                cmd = Some(if rel { 'l' } else { 'L' });
            }
            'L' | 'H' | 'V' => {
                ensure_subpath(&mut sub, cur);
                let p = match upper {
                    'L' => {
                        let x = sc.read_number()?;
                        let y = sc.read_number()?;
                        if rel {
                            Point {
                                x: cur.x + x,
                                y: cur.y + y,
                            }
                        } else {
                            Point { x, y }
                        }
                    }
                    'H' => {
                        let x = sc.read_number()?;
                        Point {
                            x: if rel { cur.x + x } else { x },
                            y: cur.y,
                        }
                    }
                    _ => {
                        let y = sc.read_number()?;
                        Point {
                            x: cur.x,
                            y: if rel { cur.y + y } else { y },
                        }
                    }
                };
                push_path_point(&mut sc, &mut sub, p)?;
                cur = p;
                last_cmd = upper;
                cubic_ctrl = None;
                quad_ctrl = None;
            }
            'C' => {
                let x1 = sc.read_number()?;
                let y1 = sc.read_number()?;
                let x2 = sc.read_number()?;
                let y2 = sc.read_number()?;
                let x = sc.read_number()?;
                let y = sc.read_number()?;
                let (c1, c2, p) = if rel {
                    (
                        Point {
                            x: cur.x + x1,
                            y: cur.y + y1,
                        },
                        Point {
                            x: cur.x + x2,
                            y: cur.y + y2,
                        },
                        Point {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                } else {
                    (
                        Point { x: x1, y: y1 },
                        Point { x: x2, y: y2 },
                        Point { x, y },
                    )
                };
                ensure_subpath(&mut sub, cur);
                let mut pts = Vec::new();
                flatten_cubic(&mut pts, cur, c1, c2, p, FLATTEN_TOLERANCE, 0);
                for pt in pts {
                    push_path_point(&mut sc, &mut sub, pt)?;
                }
                cur = p;
                last_cmd = upper;
                cubic_ctrl = Some(c2);
                quad_ctrl = None;
            }
            'S' => {
                let x2 = sc.read_number()?;
                let y2 = sc.read_number()?;
                let x = sc.read_number()?;
                let y = sc.read_number()?;
                let (c2, p) = if rel {
                    (
                        Point {
                            x: cur.x + x2,
                            y: cur.y + y2,
                        },
                        Point {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                } else {
                    (Point { x: x2, y: y2 }, Point { x, y })
                };
                let c1 = if matches!(last_cmd, 'C' | 'S') {
                    match cubic_ctrl {
                        Some(prev) => Point {
                            x: 2.0 * cur.x - prev.x,
                            y: 2.0 * cur.y - prev.y,
                        },
                        None => cur,
                    }
                } else {
                    cur
                };
                ensure_subpath(&mut sub, cur);
                let mut pts = Vec::new();
                flatten_cubic(&mut pts, cur, c1, c2, p, FLATTEN_TOLERANCE, 0);
                for pt in pts {
                    push_path_point(&mut sc, &mut sub, pt)?;
                }
                cur = p;
                last_cmd = upper;
                cubic_ctrl = Some(c2);
                quad_ctrl = None;
            }
            'Q' => {
                let x1 = sc.read_number()?;
                let y1 = sc.read_number()?;
                let x = sc.read_number()?;
                let y = sc.read_number()?;
                let (q, p) = if rel {
                    (
                        Point {
                            x: cur.x + x1,
                            y: cur.y + y1,
                        },
                        Point {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                } else {
                    (Point { x: x1, y: y1 }, Point { x, y })
                };
                ensure_subpath(&mut sub, cur);
                let mut pts = Vec::new();
                flatten_quad(&mut pts, cur, q, p, FLATTEN_TOLERANCE);
                for pt in pts {
                    push_path_point(&mut sc, &mut sub, pt)?;
                }
                cur = p;
                last_cmd = upper;
                quad_ctrl = Some(q);
                cubic_ctrl = None;
            }
            'T' => {
                let x = sc.read_number()?;
                let y = sc.read_number()?;
                let p = if rel {
                    Point {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                } else {
                    Point { x, y }
                };
                let q = if matches!(last_cmd, 'Q' | 'T') {
                    match quad_ctrl {
                        Some(prev) => Point {
                            x: 2.0 * cur.x - prev.x,
                            y: 2.0 * cur.y - prev.y,
                        },
                        None => cur,
                    }
                } else {
                    cur
                };
                ensure_subpath(&mut sub, cur);
                let mut pts = Vec::new();
                flatten_quad(&mut pts, cur, q, p, FLATTEN_TOLERANCE);
                for pt in pts {
                    push_path_point(&mut sc, &mut sub, pt)?;
                }
                cur = p;
                last_cmd = upper;
                quad_ctrl = Some(q);
                cubic_ctrl = None;
            }
            'A' => {
                let rx = sc.read_number()?;
                let ry = sc.read_number()?;
                let x_rot = sc.read_number()?;
                let large_arc = sc.read_flag()?;
                let sweep = sc.read_flag()?;
                let x = sc.read_number()?;
                let y = sc.read_number()?;
                let p = if rel {
                    Point {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                } else {
                    Point { x, y }
                };
                ensure_subpath(&mut sub, cur);
                if cur != p {
                    let pts = if rx == 0.0 || ry == 0.0 {
                        vec![p]
                    } else {
                        flatten_arc(cur, p, rx, ry, x_rot, large_arc, sweep)
                    };
                    for pt in pts {
                        push_path_point(&mut sc, &mut sub, pt)?;
                    }
                }
                cur = p;
                last_cmd = upper;
                cubic_ctrl = None;
                quad_ctrl = None;
            }
            _ => return Err(path_err("comando non supportato")),
        }
    }

    flush_subpath(&mut out, &mut sub, false);
    Ok(out)
}

fn write_dxf_shape(out: &mut String, shape: &DxfShape) -> bool {
    match shape {
        DxfShape::Line { a, b } => {
            if !a.is_finite() || !b.is_finite() {
                return false;
            }
            dxf_write_line(out, a.x, -a.y, b.x, -b.y);
            true
        }
        DxfShape::Circle { center, radius } => {
            if !center.is_finite() || !radius.is_finite() || *radius <= 0.0 {
                return false;
            }
            dxf_write_circle(out, center.x, -center.y, *radius);
            true
        }
        DxfShape::Ellipse {
            center,
            rx,
            ry,
            rotation_deg,
        } => {
            if !center.is_finite()
                || !rx.is_finite()
                || !ry.is_finite()
                || *rx <= 0.0
                || *ry <= 0.0
            {
                return false;
            }
            // Model space mirrors Y, so the axis rotation changes sign.
            let rot = -rotation_deg.to_radians();
            let (mx, my, ratio) = if rx >= ry {
                (rx * rot.cos(), rx * rot.sin(), ry / rx)
            } else {
                (-ry * rot.sin(), ry * rot.cos(), rx / ry)
            };
            if !mx.is_finite() || !my.is_finite() || !ratio.is_finite() || ratio <= 0.0 {
                return false;
            }
            dxf_write_ellipse(out, center.x, -center.y, mx, my, ratio);
            true
        }
        DxfShape::Polyline { points, closed } => {
            let pts: Vec<Point> = points
                .iter()
                .filter(|p| p.is_finite())
                .map(|p| Point { x: p.x, y: -p.y })
                .collect();
            if pts.len() < 2 {
                return false;
            }
            dxf_write_lwpolyline(out, &pts, *closed);
            true
        }
    }
}

// ── DXF → SVG ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct DxfPair {
    code: i32,
    value: String,
}

fn parse_dxf_pairs(text: &str) -> Result<Vec<DxfPair>, EngineError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    while matches!(lines.last(), Some(l) if l.trim().is_empty()) {
        lines.pop();
    }
    let mut first = 0usize;
    while first < lines.len() && lines[first].trim().is_empty() {
        first += 1;
    }
    let lines = &lines[first..];
    if lines.is_empty() {
        return Err(EngineError::ConversionFailed(
            "File DXF vuoto.".to_string(),
        ));
    }
    if !lines.len().is_multiple_of(2) {
        return Err(EngineError::ConversionFailed(
            "DXF non valido: coppia codice/valore incompleta.".to_string(),
        ));
    }
    let count = lines.len() / 2;
    if count > MAX_DXF_PAIRS {
        return Err(EngineError::ConversionFailed(
            "DXF troppo grande: superato il limite di sicurezza.".to_string(),
        ));
    }
    let mut pairs = Vec::with_capacity(count);
    for i in 0..count {
        let code: i32 = lines[i * 2].trim().parse().map_err(|_| {
            EngineError::ConversionFailed(
                "DXF ASCII non valido o formato binario non supportato.".to_string(),
            )
        })?;
        pairs.push(DxfPair {
            code,
            value: lines[i * 2 + 1].trim().to_string(),
        });
    }
    Ok(pairs)
}

fn parse_dxf_number(value: &str) -> Result<f64, EngineError> {
    let trimmed = value.trim();
    let parsed: f64 = trimmed.parse().map_err(|_| {
        EngineError::ConversionFailed(format!("Valore numerico non valido: {value}."))
    })?;
    if !parsed.is_finite() {
        return Err(EngineError::ConversionFailed(format!(
            "Valore numerico non valido: {value}."
        )));
    }
    Ok(parsed)
}

fn find_field(fields: &[DxfPair], code: i32) -> Option<&str> {
    fields
        .iter()
        .find(|p| p.code == code)
        .map(|p| p.value.as_str())
}

fn dxf_number(fields: &[DxfPair], code: i32, kind: &str) -> Result<f64, EngineError> {
    let raw = find_field(fields, code).ok_or_else(|| {
        EngineError::ConversionFailed(format!("DXF {kind}: manca il codice {code}."))
    })?;
    parse_dxf_number(raw)
}

fn dxf_number_or(fields: &[DxfPair], code: i32, fallback: f64) -> Result<f64, EngineError> {
    match find_field(fields, code) {
        Some(raw) => parse_dxf_number(raw),
        None => Ok(fallback),
    }
}

fn take_dxf_entity<'a>(
    pairs: &'a [DxfPair],
    index: &mut usize,
    end: usize,
) -> Result<(String, &'a [DxfPair]), EngineError> {
    if *index >= end || pairs[*index].code != 0 {
        return Err(EngineError::ConversionFailed(
            "Entità DXF non valida.".to_string(),
        ));
    }
    let kind = pairs[*index].value.trim().to_ascii_uppercase();
    *index += 1;
    let first = *index;
    while *index < end && pairs[*index].code != 0 {
        *index += 1;
    }
    Ok((kind, &pairs[first..*index]))
}

#[derive(Debug, Clone)]
enum SvgEntity {
    Line {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    Circle {
        cx: f64,
        cy: f64,
        r: f64,
    },
    Path {
        d: String,
    },
    Polyline {
        points: Vec<Point>,
        closed: bool,
    },
}

struct SvgScene {
    entities: Vec<SvgEntity>,
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl SvgScene {
    fn new() -> Self {
        Self {
            entities: Vec::new(),
            min_x: f64::INFINITY,
            min_y: f64::INFINITY,
            max_x: f64::NEG_INFINITY,
            max_y: f64::NEG_INFINITY,
        }
    }

    fn include(&mut self, x: f64, y: f64) {
        if x < self.min_x {
            self.min_x = x;
        }
        if y < self.min_y {
            self.min_y = y;
        }
        if x > self.max_x {
            self.max_x = x;
        }
        if y > self.max_y {
            self.max_y = y;
        }
    }

    fn push(&mut self, entity: SvgEntity) -> Result<(), EngineError> {
        if self.entities.len() >= MAX_ENTITIES {
            return Err(EngineError::ConversionFailed(
                "DXF troppo complesso: troppe entità.".to_string(),
            ));
        }
        self.entities.push(entity);
        Ok(())
    }
}

fn positive_angle(angle_deg: f64) -> f64 {
    let r = angle_deg % 360.0;
    if r < 0.0 {
        r + 360.0
    } else {
        r
    }
}

fn collect_dxf_point_pairs(
    fields: &[DxfPair],
    x_code: i32,
    y_code: i32,
    kind: &str,
) -> Result<Vec<Point>, EngineError> {
    let mut pts = Vec::new();
    let mut j = 0usize;
    while j < fields.len() {
        if fields[j].code == x_code {
            if j + 1 >= fields.len() || fields[j + 1].code != y_code {
                return Err(EngineError::ConversionFailed(format!(
                    "DXF {kind}: coordinata Y mancante."
                )));
            }
            let x = parse_dxf_number(&fields[j].value)?;
            let y = parse_dxf_number(&fields[j + 1].value)?;
            pts.push(Point { x, y });
            if pts.len() > MAX_ENTITIES {
                return Err(EngineError::ConversionFailed(
                    "DXF troppo complesso: troppi vertici.".to_string(),
                ));
            }
            j += 2;
        } else {
            j += 1;
        }
    }
    Ok(pts)
}

fn dxf_to_svg(text: &str) -> Result<String, EngineError> {
    let pairs = parse_dxf_pairs(text)?;

    // Locate the ENTITIES section; other sections are ignored.
    let mut start: Option<usize> = None;
    for i in 0..pairs.len() {
        if pairs[i].code == 0
            && pairs[i].value == "SECTION"
            && i + 1 < pairs.len()
            && pairs[i + 1].code == 2
            && pairs[i + 1].value.eq_ignore_ascii_case("ENTITIES")
        {
            start = Some(i);
            break;
        }
    }
    let start = start.ok_or_else(|| {
        EngineError::ConversionFailed("DXF senza sezione ENTITIES.".to_string())
    })?;
    let end = ((start + 2)..pairs.len())
        .find(|&i| pairs[i].code == 0 && pairs[i].value == "ENDSEC")
        .ok_or_else(|| {
            EngineError::ConversionFailed("Sezione ENTITIES incompleta.".to_string())
        })?;

    let mut scene = SvgScene::new();
    let mut i = start + 2;
    while i < end {
        let (kind, fields) = take_dxf_entity(&pairs, &mut i, end)?;

        // Paper-space entities are skipped; off-plane extrusion/thickness rejected.
        if dxf_number_or(fields, 67, 0.0)? == 1.0 {
            continue;
        }
        if dxf_number_or(fields, 210, 0.0)? != 0.0
            || dxf_number_or(fields, 220, 0.0)? != 0.0
            || dxf_number_or(fields, 230, 1.0)? != 1.0
            || dxf_number_or(fields, 39, 0.0)? != 0.0
        {
            return Err(EngineError::Unsupported(format!(
                "DXF {kind}: estrusione o spessore fuori dal piano XY."
            )));
        }

        match kind.as_str() {
            "LINE" => {
                let x1 = dxf_number(fields, 10, &kind)?;
                let y1 = dxf_number(fields, 20, &kind)?;
                let x2 = dxf_number(fields, 11, &kind)?;
                let y2 = dxf_number(fields, 21, &kind)?;
                scene.include(x1, y1);
                scene.include(x2, y2);
                scene.push(SvgEntity::Line { x1, y1, x2, y2 })?;
            }
            "CIRCLE" => {
                let cx = dxf_number(fields, 10, &kind)?;
                let cy = dxf_number(fields, 20, &kind)?;
                let r = dxf_number(fields, 40, &kind)?;
                if r <= 0.0 {
                    return Err(EngineError::ConversionFailed(format!(
                        "DXF {kind}: raggio non valido."
                    )));
                }
                scene.include(cx - r, cy - r);
                scene.include(cx + r, cy + r);
                scene.push(SvgEntity::Circle { cx, cy, r })?;
            }
            "ARC" => {
                let cx = dxf_number(fields, 10, &kind)?;
                let cy = dxf_number(fields, 20, &kind)?;
                let r = dxf_number(fields, 40, &kind)?;
                if r <= 0.0 {
                    return Err(EngineError::ConversionFailed(format!(
                        "DXF {kind}: raggio non valido."
                    )));
                }
                let start_angle = positive_angle(dxf_number(fields, 50, &kind)?);
                let end_angle = positive_angle(dxf_number(fields, 51, &kind)?);
                let sweep = positive_angle(end_angle - start_angle);
                if sweep == 0.0 {
                    return Err(EngineError::ConversionFailed(
                        "DXF ARC: angoli coincidenti.".to_string(),
                    ));
                }
                let point_at = |degrees: f64| -> Point {
                    let rad = degrees.to_radians();
                    Point {
                        x: cx + r * rad.cos(),
                        y: cy + r * rad.sin(),
                    }
                };
                let from = point_at(start_angle);
                let to = point_at(end_angle);
                scene.include(from.x, from.y);
                scene.include(to.x, to.y);
                for cardinal in [0.0, 90.0, 180.0, 270.0] {
                    if positive_angle(cardinal - start_angle) >= sweep {
                        continue;
                    }
                    let p = point_at(cardinal);
                    scene.include(p.x, p.y);
                }
                let d = format!(
                    "M {} {} A {} {} 0 {} 1 {} {}",
                    fmt_r(from.x),
                    fmt_r(from.y),
                    fmt_r(r),
                    fmt_r(r),
                    if sweep > 180.0 { 1 } else { 0 },
                    fmt_r(to.x),
                    fmt_r(to.y)
                );
                scene.push(SvgEntity::Path { d })?;
            }
            "LWPOLYLINE" => {
                for f in fields {
                    if (40..=43).contains(&f.code) && parse_dxf_number(&f.value)? != 0.0 {
                        return Err(EngineError::Unsupported(
                            "DXF LWPOLYLINE: larghezza o archi non supportati.".to_string(),
                        ));
                    }
                }
                let flags = dxf_number_or(fields, 70, 0.0)?;
                let closed = ((flags.trunc() as i64) & 1) != 0;
                let declared = dxf_number(fields, 90, &kind)?;

                let mut points = Vec::new();
                let mut j = 0usize;
                while j < fields.len() {
                    if fields[j].code == 10 {
                        let x = parse_dxf_number(&fields[j].value)?;
                        if j + 1 >= fields.len() || fields[j + 1].code != 20 {
                            return Err(EngineError::ConversionFailed(
                                "DXF LWPOLYLINE: coordinata Y mancante.".to_string(),
                            ));
                        }
                        let y = parse_dxf_number(&fields[j + 1].value)?;
                        scene.include(x, y);
                        points.push(Point { x, y });
                        if points.len() > MAX_ENTITIES {
                            return Err(EngineError::ConversionFailed(
                                "DXF troppo complesso: troppi vertici.".to_string(),
                            ));
                        }
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                if points.len() < 2 || declared != points.len() as f64 {
                    return Err(EngineError::ConversionFailed(
                        "DXF LWPOLYLINE: numero di vertici non valido.".to_string(),
                    ));
                }
                scene.push(SvgEntity::Polyline { points, closed })?;
            }
            "POLYLINE" => {
                let flags = dxf_number_or(fields, 70, 0.0)?;
                let closed = ((flags.trunc() as i64) & 1) != 0;
                let mut points = Vec::new();
                let mut saw_seqend = false;
                while i < end {
                    if pairs[i].code == 0
                        && pairs[i].value.trim().eq_ignore_ascii_case("VERTEX")
                    {
                        let (_, vf) = take_dxf_entity(&pairs, &mut i, end)?;
                        let x = dxf_number(vf, 10, "VERTEX")?;
                        let y = dxf_number(vf, 20, "VERTEX")?;
                        scene.include(x, y);
                        points.push(Point { x, y });
                        if points.len() > MAX_ENTITIES {
                            return Err(EngineError::ConversionFailed(
                                "DXF troppo complesso: troppi vertici.".to_string(),
                            ));
                        }
                    } else if pairs[i].code == 0
                        && pairs[i].value.trim().eq_ignore_ascii_case("SEQEND")
                    {
                        let _ = take_dxf_entity(&pairs, &mut i, end)?;
                        saw_seqend = true;
                        break;
                    } else {
                        break;
                    }
                }
                if !saw_seqend {
                    return Err(EngineError::ConversionFailed(
                        "DXF POLYLINE: SEQEND mancante.".to_string(),
                    ));
                }
                if points.len() < 2 {
                    return Err(EngineError::ConversionFailed(
                        "DXF POLYLINE: numero di vertici non valido.".to_string(),
                    ));
                }
                scene.push(SvgEntity::Polyline { points, closed })?;
            }
            "ELLIPSE" => {
                let cx = dxf_number(fields, 10, &kind)?;
                let cy = dxf_number(fields, 20, &kind)?;
                let mx = dxf_number(fields, 11, &kind)?;
                let my = dxf_number(fields, 21, &kind)?;
                let ratio = dxf_number(fields, 40, &kind)?;
                if ratio <= 0.0 {
                    return Err(EngineError::ConversionFailed(
                        "DXF ELLIPSE: rapporto assi non valido.".to_string(),
                    ));
                }
                let major_len = (mx * mx + my * my).sqrt();
                if major_len <= 0.0 {
                    return Err(EngineError::ConversionFailed(
                        "DXF ELLIPSE: asse maggiore non valido.".to_string(),
                    ));
                }
                let start = dxf_number_or(fields, 41, 0.0)?;
                let mut end = dxf_number_or(fields, 42, TAU)?;
                if end <= start + 1e-12 {
                    end += TAU;
                }
                let nx = -my * ratio;
                let ny = mx * ratio;
                let rmax = major_len.max(major_len * ratio.abs());
                let step = if rmax <= FLATTEN_TOLERANCE {
                    std::f64::consts::FRAC_PI_4
                } else {
                    let c = (1.0 - FLATTEN_TOLERANCE / rmax).clamp(-1.0, 1.0);
                    (2.0 * c.acos()).max(0.01)
                };
                let segments = (((end - start).abs() / step).ceil() as usize)
                    .clamp(4, MAX_CURVE_SEGMENTS);
                let full = (end - start) >= TAU - 1e-6;
                let mut points = Vec::new();
                for k in 0..=segments {
                    if full && k == segments {
                        break;
                    }
                    let t = start + (end - start) * (k as f64) / (segments as f64);
                    let (st, ct) = t.sin_cos();
                    let p = Point {
                        x: cx + mx * ct + nx * st,
                        y: cy + my * ct + ny * st,
                    };
                    scene.include(p.x, p.y);
                    points.push(p);
                }
                if points.len() >= 2 {
                    scene.push(SvgEntity::Polyline {
                        points,
                        closed: full,
                    })?;
                }
            }
            "SPLINE" => {
                let mut points =
                    collect_dxf_point_pairs(fields, 11, 21, "SPLINE")?;
                if points.len() < 2 {
                    points = collect_dxf_point_pairs(fields, 10, 20, "SPLINE")?;
                }
                if points.len() < 2 {
                    return Err(EngineError::ConversionFailed(
                        "DXF SPLINE: punti insufficienti.".to_string(),
                    ));
                }
                for p in &points {
                    scene.include(p.x, p.y);
                }
                scene.push(SvgEntity::Polyline {
                    points,
                    closed: false,
                })?;
            }
            _ => {
                // Unsupported or auxiliary entities (TEXT, HATCH, VERTEX orphans…)
                // are skipped so real-world DXF drawings still render their vectors.
            }
        }
    }

    if scene.entities.is_empty() {
        return Err(EngineError::ConversionFailed(
            "DXF senza geometria 2D in spazio modello.".to_string(),
        ));
    }
    build_dxf_svg(&scene)
}

fn build_dxf_svg(scene: &SvgScene) -> Result<String, EngineError> {
    let span_x = scene.max_x - scene.min_x;
    let span_y = scene.max_y - scene.min_y;
    let span = span_x.max(span_y);
    if !span.is_finite() || span <= 0.0 {
        return Err(EngineError::ConversionFailed(
            "Limiti DXF non validi.".to_string(),
        ));
    }
    let pad = span * 0.04;
    let width = span_x + 2.0 * pad;
    let height = span_y + 2.0 * pad;
    let stroke_width = span / 400.0;
    let attr_scale = (MAX_SVG_ATTR_SIDE / width.max(height)).min(1.0);
    let attr_w = width * attr_scale;
    let attr_h = height * attr_scale;

    let mut svg = String::new();
    let _ = writeln!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{}\" height=\"{}\" viewBox=\"{} {} {} {}\">",
        fmt_r(attr_w),
        fmt_r(attr_h),
        fmt_r(scene.min_x - pad),
        fmt_r(-scene.max_y - pad),
        fmt_r(width),
        fmt_r(height)
    );
    let _ = writeln!(
        svg,
        "<g transform=\"scale(1 -1)\" fill=\"none\" stroke=\"#4cc9f0\" stroke-width=\"{}\">",
        fmt_r(stroke_width)
    );
    for entity in &scene.entities {
        match entity {
            SvgEntity::Line { x1, y1, x2, y2 } => {
                let _ = writeln!(
                    svg,
                    "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/>",
                    fmt_r(*x1),
                    fmt_r(*y1),
                    fmt_r(*x2),
                    fmt_r(*y2)
                );
            }
            SvgEntity::Circle { cx, cy, r } => {
                let _ = writeln!(
                    svg,
                    "<circle cx=\"{}\" cy=\"{}\" r=\"{}\"/>",
                    fmt_r(*cx),
                    fmt_r(*cy),
                    fmt_r(*r)
                );
            }
            SvgEntity::Path { d } => {
                let _ = writeln!(svg, "<path d=\"{d}\"/>");
            }
            SvgEntity::Polyline { points, closed } => {
                let tag = if *closed { "polygon" } else { "polyline" };
                let mut pts = String::new();
                for (idx, p) in points.iter().enumerate() {
                    if idx > 0 {
                        pts.push(' ');
                    }
                    let _ = write!(pts, "{},{}", fmt_r(p.x), fmt_r(p.y));
                }
                let _ = writeln!(svg, "<{tag} points=\"{pts}\"/>");
            }
        }
    }
    svg.push_str("</g>\n</svg>\n");
    Ok(svg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    const SAMPLE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100">
  <rect x="10" y="20" width="30" height="40"/>
  <circle cx="100" cy="50" r="15"/>
  <ellipse cx="150" cy="50" rx="20" ry="10"/>
  <line x1="0" y1="0" x2="5" y2="7"/>
  <polygon points="10,10 20,10 20,20"/>
  <path d="M 10 80 L 30 80 C 40 80 45 60 50 80 Q 60 95 70 80 A 10 10 0 0 1 90 80 Z"/>
</svg>"##;

    const SAMPLE_DXF: &str = "0\nSECTION\n2\nHEADER\n9\n$ACADVER\n1\nAC1009\n0\nENDSEC\n\
0\nSECTION\n2\nENTITIES\n\
0\nLINE\n8\n0\n10\n0.0\n20\n0.0\n11\n100.0\n21\n50.0\n\
0\nLWPOLYLINE\n8\n0\n90\n3\n70\n1\n10\n10.0\n20\n10.0\n10\n30.0\n20\n10.0\n10\n20.0\n20\n30.0\n\
0\nCIRCLE\n8\n0\n10\n50.0\n20\n50.0\n40\n20.0\n\
0\nARC\n8\n0\n10\n0.0\n20\n0.0\n40\n10.0\n50\n0.0\n51\n90.0\n\
0\nPOLYLINE\n8\n0\n70\n0\n\
0\nVERTEX\n8\n0\n10\n5.0\n20\n5.0\n\
0\nVERTEX\n8\n0\n10\n6.0\n20\n8.0\n\
0\nSEQEND\n8\n0\n\
0\nENDSEC\n0\nEOF\n";

    fn progress_noop(_: u8) {}

    fn sample_triangles() -> Vec<[[f32; 2]; 3]> {
        vec![
            [[10.0, 20.0], [110.0, 20.0], [60.0, 90.0]],
            [[200.5, 300.25], [250.0, 310.75], [225.0, 350.0]],
        ]
    }

    #[test]
    fn svg_to_dxf_writes_entities_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.svg");
        let output = dir.path().join("out.dxf");
        std::fs::write(&input, SAMPLE_SVG).unwrap();

        svg_to_dxf(&input, &output).unwrap();
        crate::engines::validate_output(&output, "DXF").unwrap();

        let dxf = std::fs::read_to_string(&output).unwrap();
        assert!(dxf.contains("SECTION"));
        assert!(dxf.contains("ENTITIES"));
        assert!(dxf.contains("$ACADVER"));
        assert!(dxf.contains("AC1009"));
        assert!(dxf.contains("ENDSEC"));
        assert!(dxf.ends_with("EOF\n"));
        assert_eq!(dxf.matches("\nLINE\n").count(), 5);
        assert_eq!(dxf.matches("\nCIRCLE\n").count(), 1);
        assert_eq!(dxf.matches("\nELLIPSE\n").count(), 1);
        assert!(dxf.matches("\nLWPOLYLINE\n").count() >= 2);
        // Rect top edge y=20 inverted to -20 in model space.
        assert!(dxf.contains("10\n10.000000\n20\n-20.000000"));
        // The flattened cubic/arc/quad path has many vertices.
        let poly_counts: Vec<usize> = dxf
            .match_indices("0\nLWPOLYLINE")
            .filter_map(|(idx, _)| {
                dxf[idx..]
                    .find("90\n")
                    .and_then(|off| {
                        let rest = &dxf[idx + off + 3..];
                        rest.split('\n').next().and_then(|n| n.trim().parse().ok())
                    })
            })
            .collect();
        assert!(poly_counts.iter().any(|&c| c > 10), "poly_counts={poly_counts:?}");
    }

    #[test]
    fn svg_to_dxf_handles_transforms_and_viewbox() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("t.svg");
        let output = dir.path().join("t.dxf");
        std::fs::write(
            &input,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width="200" height="200"><g transform="translate(10 0) scale(2)"><line x1="1" y1="2" x2="3" y2="4"/></g></svg>"#,
        )
        .unwrap();
        svg_to_dxf(&input, &output).unwrap();
        let dxf = std::fs::read_to_string(&output).unwrap();
        // line (1,2)-(3,4) -> scale(2) -> (2,4)-(6,8) -> translate(10,0) -> (12,4)-(16,8)
        // -> root viewBox 100→200 scale 2 -> (24,8)-(32,16) -> y negated in model space
        assert!(dxf.contains("10\n24.000000\n20\n-8.000000\n30\n0.0\n11\n32.000000\n21\n-16.000000"));
    }

    #[test]
    fn svg_to_dxf_without_shapes_emits_placeholder_line() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("empty.svg");
        let output = dir.path().join("empty.dxf");
        std::fs::write(&input, "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
        svg_to_dxf(&input, &output).unwrap();
        let dxf = std::fs::read_to_string(&output).unwrap();
        assert_eq!(dxf.matches("\nLINE\n").count(), 1);
        assert!(dxf.contains("100.000000"));
    }

    #[test]
    fn svg_malformed_inputs_error() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.dxf");

        let cases = [
            "<svg><rect width=\"10\" height=\"10\"",
            "<html></html>",
            "<svg><g></svg>",
            "<svg><polygon points=\"0,0 1\"/></svg>",
            "not xml at all",
            "",
        ];
        for (idx, body) in cases.iter().enumerate() {
            let input = dir.path().join(format!("bad{idx}.svg"));
            std::fs::write(&input, body).unwrap();
            let res = svg_to_dxf(&input, &output);
            assert!(res.is_err(), "case {idx} should fail: {body:?}");
        }

        let missing = dir.path().join("missing.svg");
        assert!(svg_to_dxf(&missing, &output).is_err());
    }

    #[test]
    fn svg_path_supports_relative_and_smooth_commands() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("p.svg");
        let output = dir.path().join("p.dxf");
        std::fs::write(
            &input,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="m 0 0 l 10 0 0 10 h 5 v -5 c 1 1 2 1 3 0 s 2 -1 3 0 q 1 1 2 0 t 2 0 z"/></svg>"#,
        )
        .unwrap();
        svg_to_dxf(&input, &output).unwrap();
        let dxf = std::fs::read_to_string(&output).unwrap();
        assert!(dxf.contains("LWPOLYLINE"));
        assert!(dxf.contains("70\n1\n"));
    }

    #[test]
    fn dxf_convert_to_svg_emits_expected_markup() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.dxf");
        std::fs::write(&input, SAMPLE_DXF).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let prefs = AppPreferences::default();

        let out = dxf_convert(&input, "SVG", dir.path(), &prefs, &cancel, &progress_noop).unwrap();
        assert_eq!(out, dir.path().join("output.svg"));
        crate::engines::validate_output(&out, "SVG").unwrap();

        let svg = std::fs::read_to_string(&out).unwrap();
        assert!(svg.contains("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(svg.contains("viewBox=\""));
        assert!(svg.contains("<g transform=\"scale(1 -1)\" fill=\"none\" stroke=\"#4cc9f0\""));
        assert!(svg.contains("<line x1=\"0\" y1=\"0\" x2=\"100\" y2=\"50\"/>"));
        assert!(svg.contains("<circle cx=\"50\" cy=\"50\" r=\"20\"/>"));
        assert!(svg.contains("<path d=\"M 10 0 A 10 10 0 0 1 "));
        assert!(svg.contains("<polygon points=\"10,10 30,10 20,30\"/>"));
        assert!(svg.contains("<polyline points=\"5,5 6,8\"/>"));
        assert!(svg.ends_with("</svg>\n"));
    }

    #[test]
    fn dxf_convert_reports_progress_and_respects_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.dxf");
        std::fs::write(&input, SAMPLE_DXF).unwrap();
        let prefs = AppPreferences::default();

        let seen = std::sync::Mutex::new(Vec::new());
        let cancel = Arc::new(AtomicBool::new(false));
        dxf_convert(
            &input,
            "SVG",
            dir.path(),
            &prefs,
            &cancel,
            &|pct| seen.lock().unwrap().push(pct),
        )
        .unwrap();
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen, vec![25, 60, 90]);

        let cancelled = Arc::new(AtomicBool::new(true));
        let res = dxf_convert(&input, "SVG", dir.path(), &prefs, &cancelled, &progress_noop);
        assert!(matches!(res, Err(EngineError::Cancelled)));

        let unsupported = dxf_convert(&input, "GIF", dir.path(), &prefs, &cancel, &progress_noop);
        assert!(matches!(unsupported, Err(EngineError::Unsupported(_))));
    }

    #[test]
    fn dxf_malformed_inputs_error() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let prefs = AppPreferences::default();

        let cases = [
            "not a dxf",
            "0\nSECTION\n2\nENTITIES\n",
            "0\nSECTION\n2\n",
            "foo\nbar\n",
            "0\nSECTION\n2\nHEADER\n0\nENDSEC\n0\nEOF\n",
            "0\nSECTION\n2\nENTITIES\n0\nLINE\n10\n1.0\n20\n2.0\n0\nENDSEC\n0\nEOF\n",
            "0\nSECTION\n2\nENTITIES\n0\nCIRCLE\n10\n0\n20\n0\n40\n-5\n0\nENDSEC\n0\nEOF\n",
            "0\nSECTION\n2\nENTITIES\n0\nLWPOLYLINE\n90\n2\n70\n0\n10\n0\n20\n0\n0\nENDSEC\n0\nEOF\n",
            "0\nSECTION\n2\nENTITIES\n0\nENDSEC\n0\nEOF\n",
        ];
        for (idx, body) in cases.iter().enumerate() {
            let input = dir.path().join(format!("bad{idx}.dxf"));
            std::fs::write(&input, body).unwrap();
            let res = dxf_convert(&input, "SVG", dir.path(), &prefs, &cancel, &progress_noop);
            assert!(res.is_err(), "case {idx} should fail: {body:?}");
        }
    }

    #[test]
    fn dxf_offscreen_extrusion_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("ext.dxf");
        let cancel = Arc::new(AtomicBool::new(false));
        let prefs = AppPreferences::default();
        std::fs::write(
            &input,
            "0\nSECTION\n2\nENTITIES\n0\nCIRCLE\n10\n0\n20\n0\n40\n5\n230\n-1\n0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        let res = dxf_convert(&input, "SVG", dir.path(), &prefs, &cancel, &progress_noop);
        assert!(matches!(res, Err(EngineError::Unsupported(_))));
    }

    #[test]
    fn dxf_ellipse_and_spline_are_supported() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("curves.dxf");
        let cancel = Arc::new(AtomicBool::new(false));
        let prefs = AppPreferences::default();
        let dxf = "0\nSECTION\n2\nENTITIES\n\
0\nELLIPSE\n10\n0\n20\n0\n11\n10\n21\n0\n40\n0.5\n41\n0\n42\n6.283185307179586\n\
0\nSPLINE\n10\n0\n20\n0\n10\n5\n20\n5\n10\n10\n20\n0\n\
0\nENDSEC\n0\nEOF\n";
        std::fs::write(&input, dxf).unwrap();
        let out = dxf_convert(&input, "SVG", dir.path(), &prefs, &cancel, &progress_noop).unwrap();
        let svg = std::fs::read_to_string(&out).unwrap();
        assert_eq!(svg.matches("<polygon ").count(), 1);
        assert_eq!(svg.matches("<polyline ").count(), 1);
    }

    #[test]
    fn triangles_to_svg_shape_matches_windows_layout() {
        let tris = sample_triangles();
        let svg = triangles_to_svg(&tris);
        assert!(svg.starts_with(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"800\" height=\"800\" viewBox=\"0 0 800 800\">\n"
        ));
        assert!(svg.contains("<rect width=\"800\" height=\"800\" fill=\"#1a1a2e\"/>\n"));
        assert!(svg.contains(
            "<g stroke=\"#4cc9f0\" stroke-width=\"0.5\" fill=\"none\" opacity=\"0.8\">\n"
        ));
        assert!(svg.ends_with("</g>\n</svg>\n"));
        assert_eq!(svg.matches("<polygon points=\"").count(), tris.len());
        assert!(svg.contains("<polygon points=\"10.00,20.00 110.00,20.00 60.00,90.00\"/>"));
        // 2 decimals with `.` separator, rounded to two digits.
        assert!(svg.contains("200.50,300.25"));
        assert!(svg.contains("310.75"));
    }

    #[test]
    fn triangles_to_svg_empty_has_no_polygons() {
        let svg = triangles_to_svg(&[]);
        assert_eq!(svg.matches("<polygon ").count(), 0);
        assert!(svg.contains("</g>"));
    }

    #[test]
    fn triangles_to_dxf_flips_y_and_roundtrips_to_svg() {
        let tris = vec![[[0.0, 200.0], [100.0, 200.0], [50.0, 100.0]]];
        let dxf = triangles_to_dxf(&tris, 800.0);
        assert!(dxf.contains("SECTION"));
        assert!(dxf.contains("ENTITIES"));
        assert_eq!(dxf.matches("\nLINE\n").count(), 3);
        // Screen y=200 -> model y=600; y=100 -> 700.
        assert!(dxf.contains("10\n0.000000\n20\n600.000000"));
        assert!(dxf.contains("10\n100.000000\n20\n600.000000"));
        assert!(dxf.contains("10\n50.000000\n20\n700.000000"));

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("tris.dxf");
        std::fs::write(&input, &dxf).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let prefs = AppPreferences::default();
        let out = dxf_convert(&input, "SVG", dir.path(), &prefs, &cancel, &progress_noop).unwrap();
        let svg = std::fs::read_to_string(&out).unwrap();
        assert!(svg.contains("<line "));
        assert_eq!(svg.matches("<line ").count(), 3);
        assert!(svg.contains("x1=\"0\" y1=\"600\" x2=\"100\" y2=\"600\""));
        assert!(svg.contains("viewBox=\""));
    }

    #[test]
    fn svg_dxf_svg_roundtrip_preserves_circle_and_rect() {
        let dir = tempfile::tempdir().unwrap();
        let input_svg = dir.path().join("in.svg");
        let mid_dxf = dir.path().join("mid.dxf");
        let cancel = Arc::new(AtomicBool::new(false));
        let prefs = AppPreferences::default();
        std::fs::write(
            &input_svg,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><circle cx="50" cy="25" r="10"/><rect x="0" y="0" width="20" height="10"/></svg>"#,
        )
        .unwrap();
        svg_to_dxf(&input_svg, &mid_dxf).unwrap();
        let out = dxf_convert(&mid_dxf, "SVG", dir.path(), &prefs, &cancel, &progress_noop).unwrap();
        let svg = std::fs::read_to_string(&out).unwrap();
        assert!(svg.contains("<circle cx=\"50\" cy=\"-25\" r=\"10\"/>"));
        assert_eq!(svg.matches("<line ").count(), 4);
    }

    #[test]
    fn dxf_to_raster_and_pdf_when_bridge_available() {
        if crate::engines::bridge::resolve_bridge_binary().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.dxf");
        std::fs::write(&input, SAMPLE_DXF).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let prefs = AppPreferences::default();

        let png = dxf_convert(&input, "PNG", dir.path(), &prefs, &cancel, &progress_noop).unwrap();
        assert_eq!(png, dir.path().join("output.png"));
        crate::engines::validate_output(&png, "PNG").unwrap();
        assert!(!dir.path().join("dxf-render.svg").exists());

        let pdf = dxf_convert(&input, "PDF", dir.path(), &prefs, &cancel, &progress_noop).unwrap();
        assert_eq!(pdf, dir.path().join("output.pdf"));
        crate::engines::validate_output(&pdf, "PDF").unwrap();
        assert!(!dir.path().join("dxf-render.svg").exists());
    }
}
