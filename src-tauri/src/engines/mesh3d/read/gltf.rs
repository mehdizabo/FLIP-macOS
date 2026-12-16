//! GLB / glTF 2.0 reader built on the `gltf` crate.
//!
//! `read` handles binary `.glb` and self-contained `.gltf` (embedded base64
//! buffers only). `read_with_base` additionally resolves external `.bin`
//! buffers under `base_dir`, rejecting absolute paths, URI schemes, `..`
//! components, symlink/real-path escapes and any buffer over 512 MiB.
//!
//! Geometry is collected by walking the default scene (or the first/all scenes,
//! or unreferenced root nodes as a fallback) and composing node transforms
//! exactly once per node instance (column-major 4x4 matrices per glTF spec).
//! Primitive modes TRIANGLES, TRIANGLE_STRIP and TRIANGLE_FAN are supported;
//! point/line primitives are skipped.

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};
use gltf::mesh::Mode;
use std::path::{Path, PathBuf};

/// Hard cap for any single buffer (embedded or external), in bytes.
const MAX_BUFFER_BYTES: u64 = 512 * 1024 * 1024;
const MAX_URI_LEN: usize = 4096;
const MAX_VERTICES: usize = 10_000_000;
const MAX_NODE_VISITS: usize = 200_000;
const MAX_NODE_DEPTH: usize = 64;

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

pub fn read(bytes: &[u8]) -> Result<Mesh, String> {
    read_with_base(bytes, None)
}

/// `base_dir` resolves external `.bin` buffers of a `.gltf` file; `None` accepts
/// only self-contained files (GLB or data URIs).
pub fn read_with_base(bytes: &[u8], base_dir: Option<&Path>) -> Result<Mesh, String> {
    if bytes.is_empty() {
        return Err("glTF: empty input".to_string());
    }
    let parsed =
        gltf::Gltf::from_slice(bytes).map_err(|e| format!("glTF: invalid document: {e}"))?;
    validate_buffers(&parsed.document, base_dir)?;
    let gltf::Gltf { document, blob } = parsed;
    let buffers = gltf::import_buffers(&document, base_dir, blob)
        .map_err(|e| format!("glTF: cannot load buffers: {e}"))?;

    let roots = root_nodes(&document);
    let mut mesh = Mesh::default();
    let mut mesh_count = 0usize;
    collect(roots, &buffers, &mut mesh, &mut mesh_count)?;
    if mesh.triangles() == 0 {
        return Err("glTF: no triangles found".to_string());
    }
    mesh.mesh_count = mesh_count.max(1);
    Ok(mesh)
}

// ── Buffer URI safety ───────────────────────────────────────────────────────

fn percent_decode(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("glTF: malformed percent-encoding in buffer URI".to_string());
            }
            let hi = hex_val(bytes[i + 1])
                .ok_or_else(|| "glTF: malformed percent-encoding in buffer URI".to_string())?;
            let lo = hex_val(bytes[i + 2])
                .ok_or_else(|| "glTF: malformed percent-encoding in buffer URI".to_string())?;
            let ch = (hi << 4) | lo;
            if ch == 0 {
                return Err("glTF: NUL byte in buffer URI".to_string());
            }
            out.push(ch);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "glTF: buffer URI is not valid UTF-8".to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Validate an external (relative) buffer URI and resolve it under `base_dir`.
fn resolve_external(base_dir: &Path, uri: &str) -> Result<PathBuf, String> {
    if uri.is_empty() || uri.len() > MAX_URI_LEN {
        return Err("glTF: empty or oversized buffer URI".to_string());
    }
    let decoded = percent_decode(uri)?;
    if decoded.is_empty() {
        return Err("glTF: empty buffer URI".to_string());
    }
    if decoded.contains(':') {
        return Err(
            "glTF: URI schemes and drive-qualified paths are not allowed in buffer URIs".to_string(),
        );
    }
    if decoded.starts_with('/') || decoded.starts_with('\\') {
        return Err("glTF: absolute buffer paths are not allowed".to_string());
    }
    if decoded.contains('\\') {
        return Err("glTF: backslashes are not allowed in buffer URIs".to_string());
    }
    if decoded.chars().any(|c| c.is_control()) {
        return Err("glTF: control characters in buffer URI".to_string());
    }

    let mut rel = PathBuf::new();
    let mut segments = 0usize;
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("glTF: path traversal ('..') is not allowed in buffer URIs".to_string());
        }
        rel.push(seg);
        segments += 1;
    }
    if segments == 0 {
        return Err("glTF: buffer URI has no path segments".to_string());
    }

    let joined = base_dir.join(&rel);
    let base_canon = std::fs::canonicalize(base_dir)
        .map_err(|e| format!("glTF: cannot resolve glTF directory: {e}"))?;
    let file_canon = std::fs::canonicalize(&joined)
        .map_err(|e| format!("glTF: external buffer '{}': {e}", joined.display()))?;
    if !file_canon.starts_with(&base_canon) {
        return Err("glTF: buffer path escapes the glTF directory".to_string());
    }
    Ok(joined)
}

fn is_data_uri(uri: &str) -> bool {
    uri.get(..5)
        .map(|p| p.eq_ignore_ascii_case("data:"))
        .unwrap_or(false)
}

/// Return the base64 payload of a `data:...;base64,` URI.
fn data_uri_payload(uri: &str) -> Result<&str, String> {
    let bytes = uri.as_bytes();
    let mut found = None;
    if bytes.len() >= 8 {
        for i in 0..=bytes.len() - 8 {
            if bytes[i..i + 8].eq_ignore_ascii_case(b";base64,") {
                found = Some(i + 8);
                break;
            }
        }
    }
    let start = found.ok_or_else(|| "glTF: data URI buffer is not base64-encoded".to_string())?;
    Ok(&uri[start..])
}

fn validate_buffers(doc: &gltf::Document, base_dir: Option<&Path>) -> Result<(), String> {
    for buffer in doc.buffers() {
        if buffer.length() as u64 > MAX_BUFFER_BYTES {
            return Err(format!(
                "glTF: buffer {} declares {} bytes, over the {MAX_BUFFER_BYTES} byte limit",
                buffer.index(),
                buffer.length()
            ));
        }
        match buffer.source() {
            gltf::buffer::Source::Bin => {}
            gltf::buffer::Source::Uri(uri) => {
                if is_data_uri(uri) {
                    let payload = data_uri_payload(uri)?;
                    let estimated = (payload.len() as u64) * 3 / 4;
                    if estimated > MAX_BUFFER_BYTES {
                        return Err(format!(
                            "glTF: embedded buffer {} is about {estimated} bytes, over the {MAX_BUFFER_BYTES} byte limit",
                            buffer.index()
                        ));
                    }
                } else {
                    let base = base_dir.ok_or_else(|| {
                        "glTF: external buffer references need a base directory".to_string()
                    })?;
                    let path = resolve_external(base, uri)?;
                    let meta = std::fs::metadata(&path).map_err(|e| {
                        format!("glTF: external buffer '{}': {e}", path.display())
                    })?;
                    if !meta.is_file() {
                        return Err(format!(
                            "glTF: external buffer '{}' is not a regular file",
                            path.display()
                        ));
                    }
                    if meta.len() > MAX_BUFFER_BYTES {
                        return Err(format!(
                            "glTF: external buffer '{}' is {} bytes, over the {MAX_BUFFER_BYTES} byte limit",
                            path.display(),
                            meta.len()
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

// ── Scene traversal ─────────────────────────────────────────────────────────

fn root_nodes(doc: &gltf::Document) -> Vec<gltf::Node<'_>> {
    if let Some(scene) = doc.default_scene() {
        return scene.nodes().collect();
    }
    let mut roots: Vec<gltf::Node<'_>> = Vec::new();
    let mut any_scene = false;
    for scene in doc.scenes() {
        any_scene = true;
        roots.extend(scene.nodes());
    }
    if any_scene {
        return roots;
    }
    // No scenes at all: every node that is not a child of another node.
    let mut is_child = vec![false; doc.nodes().len()];
    for node in doc.nodes() {
        for child in node.children() {
            if let Some(slot) = is_child.get_mut(child.index()) {
                *slot = true;
            }
        }
    }
    doc.nodes()
        .filter(|n| !is_child.get(n.index()).copied().unwrap_or(false))
        .collect()
}

/// Column-major matrix product `a * b`.
fn mul(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0f32; 4]; 4];
    for (col, col_out) in out.iter_mut().enumerate() {
        for (row, cell) in col_out.iter_mut().enumerate() {
            let mut sum = 0f32;
            for (k, a_col) in a.iter().enumerate() {
                sum += a_col[row] * b[col][k];
            }
            *cell = sum;
        }
    }
    out
}

/// Apply a column-major 4x4 matrix to a point (implicit w = 1).
fn apply(m: &[[f32; 4]; 4], p: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0],
        m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1],
        m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2],
    ]
}

fn collect<'a>(
    roots: Vec<gltf::Node<'a>>,
    buffers: &[gltf::buffer::Data],
    mesh: &mut Mesh,
    mesh_count: &mut usize,
) -> Result<(), String> {
    let mut stack: Vec<(gltf::Node<'a>, [[f32; 4]; 4], usize)> = Vec::new();
    for node in roots.into_iter().rev() {
        stack.push((node, IDENTITY, 0));
    }
    let mut visits = 0usize;

    while let Some((node, parent, depth)) = stack.pop() {
        visits += 1;
        if visits > MAX_NODE_VISITS {
            return Err("glTF: node graph too large or cyclic".to_string());
        }
        if depth > MAX_NODE_DEPTH {
            return Err("glTF: node hierarchy too deep".to_string());
        }
        let world = mul(&parent, &node.transform().matrix());
        if let Some(m) = node.mesh() {
            let before = mesh.triangles();
            for prim in m.primitives() {
                read_primitive(&prim, buffers, &world, mesh)?;
            }
            if mesh.triangles() > before {
                *mesh_count += 1;
            }
        }
        let children: Vec<gltf::Node<'a>> = node.children().collect();
        for child in children.into_iter().rev() {
            stack.push((child, world, depth + 1));
        }
    }
    Ok(())
}

fn emit(
    mesh: &mut Mesh,
    positions: &[[f32; 3]],
    a: u32,
    b: u32,
    c: u32,
) -> Result<(), String> {
    let get = |i: u32| -> Result<[f32; 3], String> {
        positions.get(i as usize).copied().ok_or_else(|| {
            format!(
                "glTF: vertex index {i} out of range ({} vertices)",
                positions.len()
            )
        })
    };
    if mesh.triangles() >= MAX_TRIANGLES {
        return Err(format!("glTF: more than {MAX_TRIANGLES} triangles"));
    }
    mesh.push_triangle(get(a)?, get(b)?, get(c)?);
    Ok(())
}

fn read_primitive(
    prim: &gltf::Primitive,
    buffers: &[gltf::buffer::Data],
    world: &[[f32; 4]; 4],
    mesh: &mut Mesh,
) -> Result<(), String> {
    let reader = prim.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));

    let mut positions: Vec<[f32; 3]> = Vec::new();
    {
        let iter = reader
            .read_positions()
            .ok_or_else(|| "glTF: primitive has no POSITION attribute".to_string())?;
        positions.reserve(iter.len().min(1_000_000));
        for p in iter {
            if positions.len() >= MAX_VERTICES {
                return Err(format!(
                    "glTF: primitive has more than {MAX_VERTICES} vertices"
                ));
            }
            let wp = apply(world, p);
            if !wp.iter().all(|c| c.is_finite()) {
                return Err("glTF: non-finite vertex position".to_string());
            }
            positions.push(wp);
        }
    }

    let indices: Vec<u32> = match prim.indices() {
        Some(acc) => {
            use gltf::accessor::DataType;
            if !matches!(
                acc.data_type(),
                DataType::U8 | DataType::U16 | DataType::U32
            ) {
                return Err("glTF: unsupported index component type".to_string());
            }
            let iter = reader
                .read_indices()
                .ok_or_else(|| "glTF: cannot read index accessor".to_string())?
                .into_u32();
            if iter.len() > MAX_TRIANGLES * 3 {
                return Err(format!(
                    "glTF: {} indices, over the {MAX_TRIANGLES} triangle limit",
                    iter.len()
                ));
            }
            iter.collect()
        }
        None => {
            if positions.len() > MAX_TRIANGLES * 3 {
                return Err(format!(
                    "glTF: {} vertices without indices, over the {MAX_TRIANGLES} triangle limit",
                    positions.len()
                ));
            }
            (0..positions.len() as u32).collect()
        }
    };

    match prim.mode() {
        Mode::Triangles => {
            for tri in indices.as_chunks::<3>().0 {
                emit(mesh, &positions, tri[0], tri[1], tri[2])?;
            }
        }
        Mode::TriangleStrip => {
            for i in 0..indices.len().saturating_sub(2) {
                if i % 2 == 0 {
                    emit(mesh, &positions, indices[i], indices[i + 1], indices[i + 2])?;
                } else {
                    emit(mesh, &positions, indices[i + 1], indices[i], indices[i + 2])?;
                }
            }
        }
        Mode::TriangleFan => {
            for i in 1..indices.len().saturating_sub(1) {
                emit(mesh, &positions, indices[0], indices[i], indices[i + 1])?;
            }
        }
        // Points and lines contain no triangles.
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::mesh3d::write::gltf::base64_encode;

    fn tri_mesh() -> Mesh {
        let mut m = Mesh::default();
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        m.push_triangle([0.0, 0.0, 0.5], [1.0, 0.0, 0.5], [0.0, 1.0, 0.5]);
        m.mesh_count = 1;
        m
    }

    /// Hand-built self-contained glTF with the given positions, u16 indices and mode.
    fn make_gltf(positions: &[[f32; 3]], indices: &[u16], mode: u32) -> String {
        let mut pos_bytes = Vec::new();
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        for p in positions {
            for k in 0..3 {
                min[k] = min[k].min(p[k]);
                max[k] = max[k].max(p[k]);
                pos_bytes.extend_from_slice(&p[k].to_le_bytes());
            }
        }
        let mut idx_bytes = Vec::new();
        for i in indices {
            idx_bytes.extend_from_slice(&i.to_le_bytes());
        }
        let idx_offset = pos_bytes.len();
        let mut bin = pos_bytes.clone();
        bin.extend_from_slice(&idx_bytes);
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let doc = serde_json::json!({
            "asset": {"version": "2.0"},
            "scene": 0,
            "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}],
            "meshes": [{"primitives": [{
                "attributes": {"POSITION": 0},
                "indices": 1,
                "mode": mode
            }]}],
            "buffers": [{
                "byteLength": bin.len(),
                "uri": format!("data:application/octet-stream;base64,{}", base64_encode(&bin))
            }],
            "bufferViews": [
                {"buffer": 0, "byteOffset": 0, "byteLength": pos_bytes.len()},
                {"buffer": 0, "byteOffset": idx_offset, "byteLength": idx_bytes.len()}
            ],
            "accessors": [
                {"bufferView": 0, "componentType": 5126, "count": positions.len(), "type": "VEC3", "min": min, "max": max},
                {"bufferView": 1, "componentType": 5123, "count": indices.len(), "type": "SCALAR"}
            ]
        });
        doc.to_string()
    }

    #[test]
    fn roundtrip_glb() {
        let mesh = tri_mesh();
        let bytes =
            crate::engines::mesh3d::write::gltf::write("glb", &mesh).expect("write glb");
        assert_eq!(&bytes[..4], b"glTF");
        let parsed = read(&bytes).expect("read glb");
        assert_eq!(parsed.triangles(), mesh.triangles());
        assert_eq!(parsed.mesh_count, 1);
        let (min, max) = parsed.bounds().unwrap();
        assert_eq!(min, [0.0, 0.0, 0.0]);
        assert!((max[0] - 1.0).abs() < 1e-6);
        assert!((max[1] - 1.0).abs() < 1e-6);
        assert!((max[2] - 0.5).abs() < 1e-6);
        for (a, b) in parsed.positions.iter().zip(mesh.positions.iter()) {
            for k in 0..3 {
                assert!((a[k] - b[k]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn roundtrip_gltf_data_uri() {
        let mesh = tri_mesh();
        let bytes =
            crate::engines::mesh3d::write::gltf::write("gltf", &mesh).expect("write gltf");
        let parsed = read_with_base(&bytes, None).expect("read gltf");
        assert_eq!(parsed.triangles(), 2);
        assert_eq!(parsed.positions[4], [1.0, 0.0, 0.5]);
    }

    fn edit_gltf(bytes: &[u8], edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
        let mut v: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        edit(&mut v);
        serde_json::to_vec(&v).unwrap()
    }

    #[test]
    fn applies_node_translation_and_matrix() {
        let mesh = tri_mesh();
        let base =
            crate::engines::mesh3d::write::gltf::write("gltf", &mesh).expect("write gltf");

        // Translation [10, 0, 0].
        let translated = edit_gltf(&base, |v| {
            v["nodes"][0]["translation"] = serde_json::json!([10.0, 0.0, 0.0]);
        });
        let parsed = read(&translated).expect("translated");
        assert_eq!(parsed.positions[0], [10.0, 0.0, 0.0]);
        assert_eq!(parsed.positions[1], [11.0, 0.0, 0.0]);
        assert_eq!(parsed.positions[2], [10.0, 1.0, 0.0]);

        // Column-major matrix: scale 2 then translate (1, 2, 3).
        let matrix = edit_gltf(&base, |v| {
            v["nodes"][0]["matrix"] = serde_json::json!([
                2.0, 0.0, 0.0, 0.0,
                0.0, 2.0, 0.0, 0.0,
                0.0, 0.0, 2.0, 0.0,
                1.0, 2.0, 3.0, 1.0
            ]);
        });
        let parsed = read(&matrix).expect("matrix");
        // Vertex (1, 0, 0) -> (2*1 + 1, 2*0 + 2, 2*0 + 3).
        assert_eq!(parsed.positions[1], [3.0, 2.0, 3.0]);
        // Vertex (0, 1, 0) -> (1, 4, 3).
        assert_eq!(parsed.positions[2], [1.0, 4.0, 3.0]);
    }

    #[test]
    fn applies_parent_child_transform_once() {
        let mesh = tri_mesh();
        let base =
            crate::engines::mesh3d::write::gltf::write("gltf", &mesh).expect("write gltf");
        // Parent: translation [10,0,0], no mesh; child: mesh + translation [0,5,0].
        let doc = edit_gltf(&base, |v| {
            v["nodes"] = serde_json::json!([
                {"children": [1], "translation": [10.0, 0.0, 0.0]},
                {"mesh": 0, "translation": [0.0, 5.0, 0.0]}
            ]);
        });
        let parsed = read(&doc).expect("hierarchy");
        assert_eq!(parsed.triangles(), 2);
        assert_eq!(parsed.mesh_count, 1);
        assert_eq!(parsed.positions[0], [10.0, 5.0, 0.0]);
        assert_eq!(parsed.positions[1], [11.0, 5.0, 0.0]);
        assert_eq!(parsed.positions[2], [10.0, 6.0, 0.0]);
    }

    #[test]
    fn reads_triangle_strip() {
        let pos = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 2.0, 0.0],
        ];
        let doc = make_gltf(&pos, &[0, 1, 2, 3, 4], 5);
        let mesh = read(doc.as_bytes()).expect("strip");
        assert_eq!(mesh.triangles(), 3);
        // Triangle 0: (v0, v1, v2).
        assert_eq!(mesh.positions[0..3], [pos[0], pos[1], pos[2]]);
        // Triangle 1 (odd): winding flipped -> (v2, v1, v3).
        assert_eq!(mesh.positions[3..6], [pos[2], pos[1], pos[3]]);
        // Triangle 2: (v2, v3, v4).
        assert_eq!(mesh.positions[6..9], [pos[2], pos[3], pos[4]]);
    }

    #[test]
    fn reads_triangle_fan() {
        let pos = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ];
        let doc = make_gltf(&pos, &[0, 1, 2, 3], 6);
        let mesh = read(doc.as_bytes()).expect("fan");
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.positions[0..3], [pos[0], pos[1], pos[2]]);
        assert_eq!(mesh.positions[3..6], [pos[0], pos[2], pos[3]]);
    }

    #[test]
    fn reads_unindexed_default_mode() {
        let pos: [[f32; 3]; 3] = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
        ];
        let mut bin = Vec::new();
        for p in &pos {
            for c in p {
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        let doc = serde_json::json!({
            "asset": {"version": "2.0"},
            "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
            "buffers": [{"byteLength": bin.len(), "uri": format!("data:application/octet-stream;base64,{}", base64_encode(&bin))}],
            "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": bin.len()}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]}]
        });
        let mesh = read(doc.to_string().as_bytes()).expect("unindexed");
        assert_eq!(mesh.triangles(), 1);
        assert_eq!(mesh.positions, pos.to_vec());
    }

    #[test]
    fn rejects_non_finite_position() {
        let pos = [[0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let doc = make_gltf(&pos, &[0, 1, 2], 4);
        assert!(read(doc.as_bytes()).is_err());
    }

    #[test]
    fn rejects_out_of_range_index() {
        let pos = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let doc = make_gltf(&pos, &[0, 1, 9], 4);
        assert!(read(doc.as_bytes()).is_err());
    }

    #[test]
    fn rejects_garbage_and_truncated_glb() {
        assert!(read(b"").is_err());
        assert!(read(b"not json and not glb").is_err());
        assert!(read(b"{}").is_err());
        let mesh = tri_mesh();
        let bytes = crate::engines::mesh3d::write::gltf::write("glb", &mesh).unwrap();
        assert!(read(&bytes[..bytes.len() - 4]).is_err());
        assert!(read(&bytes[..20]).is_err());
    }

    fn external_gltf(uri: &str) -> (Vec<u8>, Vec<u8>) {
        let mut bin = Vec::new();
        for p in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 1.0, 0.0],
                  [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]] {
            for c in p {
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        let doc = serde_json::json!({
            "asset": {"version": "2.0"},
            "scene": 0,
            "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
            "buffers": [{"byteLength": bin.len(), "uri": uri}],
            "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": bin.len()}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 6, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]}]
        });
        (serde_json::to_vec(&doc).unwrap(), bin)
    }

    #[test]
    fn external_buffer_requires_safe_relative_uri() {
        let dir = tempfile::tempdir().unwrap();
        let (doc, bin) = external_gltf("cube.bin");

        // Without a base directory external buffers are rejected.
        let msg = read(&doc).unwrap_err();
        assert!(msg.contains("base directory"), "unexpected error: {msg}");

        // Missing file is an error.
        let missing = external_gltf("missing.bin").0;
        assert!(read_with_base(&missing, Some(dir.path())).is_err());

        // Traversal and absolute paths are rejected even before touching the filesystem.
        for bad in ["../cube.bin", "/etc/passwd", "file:cube.bin", "sub/../../cube.bin"] {
            let bad_doc = external_gltf(bad).0;
            assert!(
                read_with_base(&bad_doc, Some(dir.path())).is_err(),
                "URI '{bad}' should be rejected"
            );
        }

        // Escaped traversal via percent-encoding is also rejected.
        let bad_doc = external_gltf("%2e%2e/cube.bin").0;
        assert!(read_with_base(&bad_doc, Some(dir.path())).is_err());

        // A valid sibling buffer resolves under base_dir.
        std::fs::write(dir.path().join("cube.bin"), &bin).unwrap();
        let mesh = read_with_base(&doc, Some(dir.path())).expect("external buffer");
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.positions[0], [0.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[2], [0.0, 1.0, 0.0]);
        assert_eq!(mesh.positions[5], [1.0, 1.0, 0.0]);
    }
}
