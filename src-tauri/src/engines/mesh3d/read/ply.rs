//! Stanford PLY reader: ASCII, binary little endian and binary big endian.
//!
//! The header is parsed element by element; every element and property is
//! consumed (vertex colors, normals, texture coordinates, extra elements) so the
//! face list is located correctly regardless of layout. Vertex `x`/`y`/`z` are
//! taken by property name (any scalar type); faces are read from the
//! `vertex_indices` / `vertex_index` list (or the first list property) and
//! fan-triangulated.

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};

const MAX_VERTICES: usize = 10_000_000;
const MAX_LIST_LEN: usize = 10_000_000;
const MAX_HEADER_LINES: usize = 20_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScalarType {
    Char,
    UChar,
    Short,
    UShort,
    Int,
    UInt,
    Float,
    Double,
}

impl ScalarType {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "char" | "int8" => Some(Self::Char),
            "uchar" | "uint8" => Some(Self::UChar),
            "short" | "int16" => Some(Self::Short),
            "ushort" | "uint16" => Some(Self::UShort),
            "int" | "int32" => Some(Self::Int),
            "uint" | "uint32" => Some(Self::UInt),
            "float" | "float32" => Some(Self::Float),
            "double" | "float64" => Some(Self::Double),
            _ => None,
        }
    }

    fn size(self) -> usize {
        match self {
            Self::Char | Self::UChar => 1,
            Self::Short | Self::UShort => 2,
            Self::Int | Self::UInt | Self::Float => 4,
            Self::Double => 8,
        }
    }

    fn is_integer(self) -> bool {
        !matches!(self, Self::Float | Self::Double)
    }
}

#[derive(Clone, Copy)]
enum PropKind {
    Scalar(ScalarType),
    List(ScalarType, ScalarType),
}

struct Prop {
    name: String,
    kind: PropKind,
}

struct Element {
    name: String,
    count: usize,
    props: Vec<Prop>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Ascii,
    BinaryLe,
    BinaryBe,
}

struct Header {
    format: Format,
    elements: Vec<Element>,
    data_offset: usize,
}

fn parse_header(bytes: &[u8]) -> Result<Header, String> {
    let mut pos = 0usize;
    let mut saw_magic = false;
    let mut format: Option<Format> = None;
    let mut elements: Vec<Element> = Vec::new();
    let mut line_count = 0usize;

    loop {
        if pos >= bytes.len() {
            return Err("PLY: 'end_header' not found".to_string());
        }
        line_count += 1;
        if line_count > MAX_HEADER_LINES {
            return Err("PLY: header is too large".to_string());
        }
        let end = bytes[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| pos + i)
            .unwrap_or(bytes.len());
        let raw = &bytes[pos..end];
        pos = if end < bytes.len() { end + 1 } else { end };
        let line = std::str::from_utf8(raw)
            .map_err(|_| "PLY: header is not valid ASCII/UTF-8".to_string())?
            .trim();
        let mut toks = line.split_whitespace();
        let Some(kw) = toks.next() else { continue };

        if !saw_magic {
            if kw != "ply" {
                return Err("PLY: missing 'ply' magic line".to_string());
            }
            saw_magic = true;
            continue;
        }

        match kw {
            "format" => {
                if format.is_some() {
                    return Err("PLY: duplicate format line".to_string());
                }
                let f = toks
                    .next()
                    .ok_or_else(|| "PLY: malformed format line".to_string())?;
                let parsed = match f {
                    "ascii" => Format::Ascii,
                    "binary_little_endian" => Format::BinaryLe,
                    "binary_big_endian" => Format::BinaryBe,
                    other => return Err(format!("PLY: unsupported format '{other}'")),
                };
                if let Some(ver) = toks.next() {
                    if ver != "1.0" {
                        return Err(format!("PLY: unsupported PLY version '{ver}'"));
                    }
                }
                format = Some(parsed);
            }
            "comment" | "obj_info" => {}
            "element" => {
                let name = toks
                    .next()
                    .ok_or_else(|| "PLY: element without a name".to_string())?
                    .to_string();
                let count_tok = toks
                    .next()
                    .ok_or_else(|| format!("PLY: element '{name}' without a count"))?;
                let count: usize = count_tok
                    .parse()
                    .map_err(|_| format!("PLY: invalid element count '{count_tok}'"))?;
                elements.push(Element {
                    name,
                    count,
                    props: Vec::new(),
                });
            }
            "property" => {
                let el = elements
                    .last_mut()
                    .ok_or_else(|| "PLY: 'property' before any 'element'".to_string())?;
                let first = toks
                    .next()
                    .ok_or_else(|| "PLY: malformed property line".to_string())?;
                let (kind, name) = if first == "list" {
                    let ct = toks
                        .next()
                        .ok_or_else(|| "PLY: malformed list property".to_string())?;
                    let it = toks
                        .next()
                        .ok_or_else(|| "PLY: malformed list property".to_string())?;
                    let nm = toks
                        .next()
                        .ok_or_else(|| "PLY: list property without a name".to_string())?;
                    let ct = ScalarType::parse(ct)
                        .ok_or_else(|| format!("PLY: unsupported property type '{ct}'"))?;
                    let it = ScalarType::parse(it)
                        .ok_or_else(|| format!("PLY: unsupported property type '{it}'"))?;
                    (PropKind::List(ct, it), nm)
                } else {
                    let ty = ScalarType::parse(first)
                        .ok_or_else(|| format!("PLY: unsupported property type '{first}'"))?;
                    let nm = toks
                        .next()
                        .ok_or_else(|| "PLY: property without a name".to_string())?;
                    (PropKind::Scalar(ty), nm)
                };
                el.props.push(Prop {
                    name: name.to_string(),
                    kind,
                });
            }
            "end_header" => break,
            other => return Err(format!("PLY: unknown header keyword '{other}'")),
        }
    }

    let format = format.ok_or_else(|| "PLY: missing format line".to_string())?;
    Ok(Header {
        format,
        elements,
        data_offset: pos,
    })
}

/// Sequential access to element/property values, independent of encoding.
trait ValueReader {
    /// Any scalar property value as `f64`.
    fn scalar(&mut self, ty: ScalarType) -> Result<f64, String>;
    /// A list length (must be a non-negative integer type).
    fn count(&mut self, ty: ScalarType) -> Result<usize, String>;
    /// A vertex index (must be a non-negative integer that fits `u32`).
    fn index(&mut self, ty: ScalarType) -> Result<u32, String>;
}

struct BinReader<'a> {
    data: &'a [u8],
    pos: usize,
    big_endian: bool,
}

impl<'a> BinReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "PLY: offset overflow".to_string())?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| "PLY: truncated binary data".to_string())?;
        self.pos = end;
        Ok(slice)
    }

    fn raw_scalar(&mut self, ty: ScalarType) -> Result<f64, String> {
        let b = self.take(ty.size())?;
        let be = self.big_endian;
        let val = match ty {
            ScalarType::Char => b[0] as i8 as f64,
            ScalarType::UChar => b[0] as f64,
            ScalarType::Short => {
                let a = [b[0], b[1]];
                let v = if be { i16::from_be_bytes(a) } else { i16::from_le_bytes(a) };
                v as f64
            }
            ScalarType::UShort => {
                let a = [b[0], b[1]];
                let v = if be { u16::from_be_bytes(a) } else { u16::from_le_bytes(a) };
                v as f64
            }
            ScalarType::Int => {
                let a = [b[0], b[1], b[2], b[3]];
                let v = if be { i32::from_be_bytes(a) } else { i32::from_le_bytes(a) };
                v as f64
            }
            ScalarType::UInt => {
                let a = [b[0], b[1], b[2], b[3]];
                let v = if be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) };
                v as f64
            }
            ScalarType::Float => {
                let a = [b[0], b[1], b[2], b[3]];
                let v = if be { f32::from_be_bytes(a) } else { f32::from_le_bytes(a) };
                v as f64
            }
            ScalarType::Double => {
                let mut a = [0u8; 8];
                a.copy_from_slice(b);
                if be { f64::from_be_bytes(a) } else { f64::from_le_bytes(a) }
            }
        };
        Ok(val)
    }

    fn raw_int(&mut self, ty: ScalarType) -> Result<i64, String> {
        let b = self.take(ty.size())?;
        let be = self.big_endian;
        let val = match ty {
            ScalarType::Char => b[0] as i8 as i64,
            ScalarType::UChar => b[0] as i64,
            ScalarType::Short => {
                let a = [b[0], b[1]];
                let v = if be { i16::from_be_bytes(a) } else { i16::from_le_bytes(a) };
                v as i64
            }
            ScalarType::UShort => {
                let a = [b[0], b[1]];
                let v = if be { u16::from_be_bytes(a) } else { u16::from_le_bytes(a) };
                v as i64
            }
            ScalarType::Int => {
                let a = [b[0], b[1], b[2], b[3]];
                let v = if be { i32::from_be_bytes(a) } else { i32::from_le_bytes(a) };
                v as i64
            }
            ScalarType::UInt => {
                let a = [b[0], b[1], b[2], b[3]];
                let v = if be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) };
                v as i64
            }
            ScalarType::Float | ScalarType::Double => {
                return Err("PLY: expected an integer property, found a float".to_string())
            }
        };
        Ok(val)
    }
}

impl ValueReader for BinReader<'_> {
    fn scalar(&mut self, ty: ScalarType) -> Result<f64, String> {
        self.raw_scalar(ty)
    }

    fn count(&mut self, ty: ScalarType) -> Result<usize, String> {
        if !ty.is_integer() {
            return Err("PLY: list length property must be an integer type".to_string());
        }
        let v = self.raw_int(ty)?;
        if v < 0 {
            return Err(format!("PLY: negative list length ({v})"));
        }
        if v as u64 > MAX_LIST_LEN as u64 {
            return Err(format!("PLY: list length {v} over the {MAX_LIST_LEN} limit"));
        }
        Ok(v as usize)
    }

    fn index(&mut self, ty: ScalarType) -> Result<u32, String> {
        if !ty.is_integer() {
            return Err("PLY: face index list must hold integers".to_string());
        }
        let v = self.raw_int(ty)?;
        if !(0..=u32::MAX as i64).contains(&v) {
            return Err(format!("PLY: face index {v} out of range"));
        }
        Ok(v as u32)
    }
}

struct AsciiReader<'a> {
    toks: std::str::SplitAsciiWhitespace<'a>,
}

impl<'a> AsciiReader<'a> {
    fn next_tok(&mut self) -> Result<&'a str, String> {
        self.toks
            .next()
            .ok_or_else(|| "PLY: unexpected end of ASCII data".to_string())
    }
}

impl ValueReader for AsciiReader<'_> {
    fn scalar(&mut self, ty: ScalarType) -> Result<f64, String> {
        let t = self.next_tok()?;
        if ty.is_integer() {
            let v: i64 = t
                .parse()
                .map_err(|_| format!("PLY: invalid integer value '{t}'"))?;
            Ok(v as f64)
        } else {
            let v: f64 = t
                .parse()
                .map_err(|_| format!("PLY: invalid floating point value '{t}'"))?;
            Ok(v)
        }
    }

    fn count(&mut self, ty: ScalarType) -> Result<usize, String> {
        if !ty.is_integer() {
            return Err("PLY: list length property must be an integer type".to_string());
        }
        let t = self.next_tok()?;
        let v: i64 = t
            .parse()
            .map_err(|_| format!("PLY: invalid list length '{t}'"))?;
        if v < 0 {
            return Err(format!("PLY: negative list length ({v})"));
        }
        if v as u64 > MAX_LIST_LEN as u64 {
            return Err(format!("PLY: list length {v} over the {MAX_LIST_LEN} limit"));
        }
        Ok(v as usize)
    }

    fn index(&mut self, ty: ScalarType) -> Result<u32, String> {
        if !ty.is_integer() {
            return Err("PLY: face index list must hold integers".to_string());
        }
        let t = self.next_tok()?;
        let v: i64 = t
            .parse()
            .map_err(|_| format!("PLY: invalid face index '{t}'"))?;
        if !(0..=u32::MAX as i64).contains(&v) {
            return Err(format!("PLY: face index {v} out of range"));
        }
        Ok(v as u32)
    }
}

fn prop_index(el: &Element, name: &str) -> Option<usize> {
    el.props
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(name))
}

fn face_list_index(el: &Element) -> Result<usize, String> {
    let mut fallback = None;
    for (i, p) in el.props.iter().enumerate() {
        if matches!(p.kind, PropKind::List(_, _)) {
            if p.name.eq_ignore_ascii_case("vertex_indices")
                || p.name.eq_ignore_ascii_case("vertex_index")
            {
                return Ok(i);
            }
            if fallback.is_none() {
                fallback = Some(i);
            }
        }
    }
    fallback.ok_or_else(|| "PLY: face element has no vertex index list property".to_string())
}

fn skip_prop<R: ValueReader>(r: &mut R, kind: PropKind) -> Result<(), String> {
    match kind {
        PropKind::Scalar(ty) => {
            r.scalar(ty)?;
        }
        PropKind::List(ct, it) => {
            let n = r.count(ct)?;
            for _ in 0..n {
                r.scalar(it)?;
            }
        }
    }
    Ok(())
}

fn read_body<R: ValueReader>(header: &Header, r: &mut R) -> Result<Mesh, String> {
    let mut mesh = Mesh::default();
    let mut vertices: Option<Vec<[f32; 3]>> = None;
    let mut saw_face = false;

    for el in &header.elements {
        if el.name.eq_ignore_ascii_case("vertex") {
            if vertices.is_some() {
                return Err("PLY: more than one vertex element".to_string());
            }
            if el.count == 0 {
                return Err("PLY: vertex element declares zero vertices".to_string());
            }
            if el.count > MAX_VERTICES {
                return Err(format!(
                    "PLY: {} vertices, over the {MAX_VERTICES} limit",
                    el.count
                ));
            }
            let xi = prop_index(el, "x")
                .ok_or_else(|| "PLY: vertex element has no 'x' property".to_string())?;
            let yi = prop_index(el, "y")
                .ok_or_else(|| "PLY: vertex element has no 'y' property".to_string())?;
            let zi = prop_index(el, "z")
                .ok_or_else(|| "PLY: vertex element has no 'z' property".to_string())?;

            let mut verts: Vec<[f32; 3]> = Vec::with_capacity(el.count.min(1_000_000));
            for _ in 0..el.count {
                let mut v = [0f64; 3];
                for (pi, p) in el.props.iter().enumerate() {
                    match p.kind {
                        PropKind::Scalar(ty) => {
                            let val = r.scalar(ty)?;
                            if pi == xi {
                                v[0] = val;
                            } else if pi == yi {
                                v[1] = val;
                            } else if pi == zi {
                                v[2] = val;
                            }
                        }
                        PropKind::List(ct, it) => {
                            let n = r.count(ct)?;
                            for _ in 0..n {
                                r.scalar(it)?;
                            }
                        }
                    }
                }
                let p = [v[0] as f32, v[1] as f32, v[2] as f32];
                if !p.iter().all(|c| c.is_finite()) {
                    return Err("PLY: non-finite vertex coordinate".to_string());
                }
                verts.push(p);
            }
            vertices = Some(verts);
        } else if el.name.eq_ignore_ascii_case("face") {
            saw_face = true;
            let verts = vertices
                .as_ref()
                .ok_or_else(|| "PLY: face element appears before the vertex element".to_string())?;
            if el.count > MAX_TRIANGLES {
                return Err(format!(
                    "PLY: {} faces, over the {MAX_TRIANGLES} limit",
                    el.count
                ));
            }
            let list_idx = face_list_index(el)?;
            let (count_ty, item_ty) = match el.props[list_idx].kind {
                PropKind::List(ct, it) => (ct, it),
                PropKind::Scalar(_) => {
                    return Err("PLY: face index list property is not a list".to_string())
                }
            };
            if !item_ty.is_integer() {
                return Err("PLY: face index list must hold integers".to_string());
            }

            for _ in 0..el.count {
                let mut first = 0u32;
                let mut prev = 0u32;
                for (pi, p) in el.props.iter().enumerate() {
                    if pi == list_idx {
                        let n = r.count(count_ty)?;
                        if n < 3 {
                            return Err(format!(
                                "PLY: face with {n} vertices (at least 3 required)"
                            ));
                        }
                        if mesh.triangles() + (n - 2) > MAX_TRIANGLES {
                            return Err(format!("PLY: more than {MAX_TRIANGLES} triangles"));
                        }
                        for j in 0..n {
                            let idx = r.index(item_ty)? as usize;
                            let Some(&pos) = verts.get(idx) else {
                                return Err(format!(
                                    "PLY: face index {idx} out of range ({} vertices)",
                                    verts.len()
                                ));
                            };
                            if j == 0 {
                                first = idx as u32;
                            } else if j >= 2 {
                                let a = verts[first as usize];
                                let b = verts[prev as usize];
                                mesh.push_triangle(a, b, pos);
                            }
                            prev = idx as u32;
                        }
                    } else {
                        skip_prop(r, p.kind)?;
                    }
                }
            }
        } else {
            // Unknown element: consume its data so later elements stay aligned.
            if el.props.is_empty() {
                continue;
            }
            for _ in 0..el.count {
                for p in &el.props {
                    skip_prop(r, p.kind)?;
                }
            }
        }
    }

    if vertices.is_none() {
        return Err("PLY: no vertex element in header".to_string());
    }
    if !saw_face || mesh.triangles() == 0 {
        return Err("PLY: no triangles found".to_string());
    }
    mesh.mesh_count = 1;
    Ok(mesh)
}

pub fn read(bytes: &[u8]) -> Result<Mesh, String> {
    let header = parse_header(bytes)?;
    let body = bytes.get(header.data_offset..).unwrap_or(&[]);
    match header.format {
        Format::Ascii => {
            let text = String::from_utf8_lossy(body);
            let mut r = AsciiReader {
                toks: text.split_ascii_whitespace(),
            };
            read_body(&header, &mut r)
        }
        Format::BinaryLe => {
            let mut r = BinReader {
                data: body,
                pos: 0,
                big_endian: false,
            };
            read_body(&header, &mut r)
        }
        Format::BinaryBe => {
            let mut r = BinReader {
                data: body,
                pos: 0,
                big_endian: true,
            };
            read_body(&header, &mut r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad_mesh() -> Mesh {
        let mut m = Mesh::default();
        // Two triangles forming a quad in z = 0.
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]);
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]);
        m.mesh_count = 1;
        m
    }

    const ASCII_PLY: &str = "ply\n\
        format ascii 1.0\n\
        comment made by hand\n\
        obj_info extra line\n\
        element vertex 4\n\
        property float x\n\
        property float y\n\
        property float z\n\
        property uchar red\n\
        property uchar green\n\
        property uchar blue\n\
        element face 1\n\
        property list uchar int vertex_indices\n\
        end_header\n\
        0 0 0 255 0 0\n\
        1 0 0 0 255 0\n\
        1 1 0 0 0 255\n\
        0 1 0 255 255 0\n\
        4 0 1 2 3\n";

    #[test]
    fn parses_ascii_with_colors_and_quad() {
        let mesh = read(ASCII_PLY.as_bytes()).expect("ascii ply");
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.mesh_count, 1);
        assert_eq!(mesh.positions[0], [0.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[1], [1.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[2], [1.0, 1.0, 0.0]);
        assert_eq!(mesh.positions[3], [0.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[5], [0.0, 1.0, 0.0]);
    }

    fn binary_ply(big_endian: bool) -> Vec<u8> {
        let header = format!(
            "ply\nformat {} 1.0\nelement vertex 4\nproperty float x\nproperty float y\nproperty float z\nproperty uchar red\nelement face 2\nproperty list uchar int vertex_index\nend_header\n",
            if big_endian { "binary_big_endian" } else { "binary_little_endian" }
        );
        let mut out = header.into_bytes();
        let verts: [[f32; 3]; 4] = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ];
        for v in verts {
            for c in v {
                out.extend_from_slice(&if big_endian {
                    c.to_be_bytes()
                } else {
                    c.to_le_bytes()
                });
            }
            out.push(200); // red
        }
        for face in [[0i32, 1, 2], [0, 2, 3]] {
            out.push(3); // list count
            for i in face {
                out.extend_from_slice(&if big_endian {
                    i.to_be_bytes()
                } else {
                    i.to_le_bytes()
                });
            }
        }
        out
    }

    #[test]
    fn parses_binary_little_endian() {
        let mesh = read(&binary_ply(false)).expect("ply le");
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.positions[0], [0.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[4], [1.0, 1.0, 0.0]);
        assert_eq!(mesh.positions[5], [0.0, 1.0, 0.0]);
    }

    #[test]
    fn parses_binary_big_endian() {
        let mesh = read(&binary_ply(true)).expect("ply be");
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.positions[1], [1.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[5], [0.0, 1.0, 0.0]);
    }

    #[test]
    fn skips_unknown_element_in_binary_and_ascii() {
        let ascii = "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement edge 2\nproperty int a\nproperty int b\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n0 0 0\n1 0 0\n0 1 0\n0 1\n1 2\n3 0 1 2\n";
        let mesh = read(ascii.as_bytes()).expect("ascii ply with edge element");
        assert_eq!(mesh.triangles(), 1);

        let mut bin = Vec::new();
        bin.extend_from_slice(b"ply\nformat binary_little_endian 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement edge 2\nproperty short a\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n");
        for v in [[0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for c in v {
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        bin.extend_from_slice(&1i16.to_le_bytes());
        bin.extend_from_slice(&(-2i16).to_le_bytes());
        bin.push(3);
        for i in [0u32, 1, 2] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        let mesh = read(&bin).expect("binary ply with edge element");
        assert_eq!(mesh.triangles(), 1);
        assert_eq!(mesh.mesh_count, 1);
    }

    #[test]
    fn accepts_double_coords_and_various_list_types() {
        let ply = "ply\nformat ascii 1.0\nelement vertex 3\nproperty double x\nproperty double y\nproperty double z\nelement face 1\nproperty list ushort uint vertex_index\nend_header\n0 0 0\n2 0 0\n0 2 0\n3 0 1 2\n";
        let mesh = read(ply.as_bytes()).expect("ply double");
        assert_eq!(mesh.triangles(), 1);
        assert_eq!(mesh.positions[1], [2.0, 0.0, 0.0]);
    }

    #[test]
    fn roundtrip_through_writer() {
        let mesh = quad_mesh();
        let bytes = crate::engines::mesh3d::write::ply::write(&mesh).expect("write ply");
        let parsed = read(&bytes).expect("read back");
        assert_eq!(parsed.triangles(), mesh.triangles());
        for (a, b) in parsed.positions.iter().zip(mesh.positions.iter()) {
            for k in 0..3 {
                assert!((a[k] - b[k]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn errors() {
        // Garbage, missing end_header, bad header keywords, truncated bodies.
        assert!(read(b"not a ply at all").is_err());
        assert!(read(b"ply\nformat ascii 1.0\nelement vertex 3\n").is_err());
        assert!(read(b"ply\nformat binary_middle_endian 1.0\nend_header\n").is_err());
        assert!(read(b"ply\nbogus_keyword x\nend_header\n").is_err());
        assert!(read(b"ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n0 0 0\n1 0\n").is_err());
        let mut trunc = binary_ply(false);
        trunc.truncate(trunc.len() - 3);
        assert!(read(&trunc).is_err());
        // Out-of-range face index.
        let bad = "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n0 0 0\n1 0 0\n0 1 0\n3 0 1 7\n";
        assert!(read(bad.as_bytes()).is_err());
        // Non-finite coordinate.
        let nan = "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n0 0 0\nnan 0 0\n0 1 0\n3 0 1 2\n";
        assert!(read(nan.as_bytes()).is_err());
        // No faces.
        let no_faces = "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nend_header\n0 0 0\n1 0 0\n0 1 0\n";
        assert!(read(no_faces.as_bytes()).is_err());
    }
}
