//! GLB / glTF 2.0 writer.
//!
//! Builds one mesh with a single TRIANGLES primitive: deduplicated FLOAT VEC3
//! positions (with required min/max) plus u32 indices, both in a single buffer.
//! `"glb"` emits the binary container (12-byte header, space-padded JSON chunk,
//! zero-padded BIN chunk); `"gltf"` emits one JSON document with the buffer
//! embedded as a base64 `data:` URI.

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};
use std::collections::HashMap;

fn canonical_bits(v: f32) -> u32 {
    if v == 0.0 {
        0
    } else {
        v.to_bits()
    }
}

type IndexedMesh = (Vec<[f32; 3]>, Vec<[u32; 3]>);

fn indexed(mesh: &Mesh) -> Result<IndexedMesh, String> {
    if !mesh.positions.len().is_multiple_of(3) {
        return Err("glTF: mesh vertex count is not a multiple of 3".to_string());
    }
    let triangles = mesh.triangles();
    if triangles == 0 {
        return Err("glTF: mesh is empty".to_string());
    }
    if triangles > MAX_TRIANGLES {
        return Err(format!(
            "glTF: {triangles} triangles, over the {MAX_TRIANGLES} limit"
        ));
    }
    let mut verts: Vec<[f32; 3]> = Vec::new();
    let mut map: HashMap<[u32; 3], u32> = HashMap::new();
    let mut faces: Vec<[u32; 3]> = Vec::with_capacity(triangles);

    for tri in mesh.positions.as_chunks::<3>().0 {
        let mut face = [0u32; 3];
        for (slot, p) in tri.iter().enumerate() {
            if !p.iter().all(|c| c.is_finite()) {
                return Err("glTF: mesh contains a non-finite coordinate".to_string());
            }
            let key = [
                canonical_bits(p[0]),
                canonical_bits(p[1]),
                canonical_bits(p[2]),
            ];
            let idx = *map.entry(key).or_insert_with(|| {
                verts.push(*p);
                (verts.len() - 1) as u32
            });
            face[slot] = idx;
        }
        faces.push(face);
    }
    Ok((verts, faces))
}

/// Minimal standard base64 encoder (RFC 4648 alphabet, `=` padding).
pub(crate) fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

struct Payload {
    bin: Vec<u8>,
    vertex_bytes: usize,
    index_bytes: usize,
    vertex_count: usize,
    index_count: usize,
    min: [f32; 3],
    max: [f32; 3],
}

fn build_payload(verts: &[[f32; 3]], faces: &[[u32; 3]]) -> Result<Payload, String> {
    let vertex_bytes = verts
        .len()
        .checked_mul(12)
        .ok_or_else(|| "glTF: mesh too large".to_string())?;
    let index_bytes = faces
        .len()
        .checked_mul(12)
        .ok_or_else(|| "glTF: mesh too large".to_string())?;
    let total = vertex_bytes
        .checked_add(index_bytes)
        .ok_or_else(|| "glTF: mesh too large".to_string())?;
    if total > i32::MAX as usize {
        return Err("glTF: mesh exceeds the 2 GiB buffer limit".to_string());
    }

    let mut bin = Vec::with_capacity(total);
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for v in verts {
        for k in 0..3 {
            min[k] = min[k].min(v[k]);
            max[k] = max[k].max(v[k]);
            bin.extend_from_slice(&v[k].to_le_bytes());
        }
    }
    for f in faces {
        for i in f {
            bin.extend_from_slice(&i.to_le_bytes());
        }
    }
    // Both blocks are multiples of 4, so the buffer is already 4-byte aligned.
    while bin.len() % 4 != 0 {
        bin.push(0);
    }

    Ok(Payload {
        bin,
        vertex_bytes,
        index_bytes,
        vertex_count: verts.len(),
        index_count: faces.len() * 3,
        min,
        max,
    })
}

fn json_document(payload: &Payload, buffer_entry: &str) -> String {
    let mut json = String::with_capacity(640);
    json.push_str("{\"asset\":{\"version\":\"2.0\",\"generator\":\"FLIP 3D Engine\"},");
    json.push_str("\"scene\":0,\"scenes\":[{\"nodes\":[0]}],\"nodes\":[{\"mesh\":0}],");
    json.push_str(
        "\"meshes\":[{\"primitives\":[{\"attributes\":{\"POSITION\":0},\"indices\":1,\"mode\":4}]}],",
    );
    json.push_str("\"buffers\":[");
    json.push_str(buffer_entry);
    json.push_str("],\"bufferViews\":[");
    json.push_str(&format!(
        "{{\"buffer\":0,\"byteOffset\":0,\"byteLength\":{},\"target\":34962}},",
        payload.vertex_bytes
    ));
    json.push_str(&format!(
        "{{\"buffer\":0,\"byteOffset\":{},\"byteLength\":{},\"target\":34963}}",
        payload.vertex_bytes, payload.index_bytes
    ));
    json.push_str("],\"accessors\":[");
    json.push_str(&format!(
        "{{\"bufferView\":0,\"componentType\":5126,\"count\":{},\"type\":\"VEC3\",\"min\":[{},{},{}],\"max\":[{},{},{}]}}",
        payload.vertex_count,
        payload.min[0],
        payload.min[1],
        payload.min[2],
        payload.max[0],
        payload.max[1],
        payload.max[2]
    ));
    json.push_str(&format!(
        ",{{\"bufferView\":1,\"componentType\":5125,\"count\":{},\"type\":\"SCALAR\"}}",
        payload.index_count
    ));
    json.push_str("]}");
    json
}

fn write_glb(json: &str, bin: &[u8]) -> Vec<u8> {
    let json_bytes = json.as_bytes();
    let json_pad = (4 - (json_bytes.len() % 4)) % 4;
    let json_chunk_len = json_bytes.len() + json_pad;
    let bin_pad = (4 - (bin.len() % 4)) % 4;
    let bin_chunk_len = bin.len() + bin_pad;
    let total = 12 + 8 + json_chunk_len + 8 + bin_chunk_len;

    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());

    out.extend_from_slice(&(json_chunk_len as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(json_bytes);
    let len = out.len();
    out.resize(len + json_pad, b' ');

    out.extend_from_slice(&(bin_chunk_len as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(bin);
    out.resize(out.len() + bin_pad, 0);
    out
}

pub fn write(ext: &str, mesh: &Mesh) -> Result<Vec<u8>, String> {
    let (verts, faces) = indexed(mesh)?;
    let payload = build_payload(&verts, &faces)?;

    match ext {
        "glb" => {
            let buffer_entry = format!("{{\"byteLength\":{}}}", payload.bin.len());
            let json = json_document(&payload, &buffer_entry);
            let total = 12 + 8 + json.len().div_ceil(4) * 4 + 8 + payload.bin.len();
            if total > u32::MAX as usize {
                return Err("glTF: mesh too large for GLB".to_string());
            }
            Ok(write_glb(&json, &payload.bin))
        }
        "gltf" => {
            let buffer_entry = format!(
                "{{\"byteLength\":{},\"uri\":\"data:application/octet-stream;base64,{}\"}}",
                payload.bin.len(),
                base64_encode(&payload.bin)
            );
            let json = json_document(&payload, &buffer_entry);
            Ok(json.into_bytes())
        }
        other => Err(format!("glTF: unsupported output extension '.{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::mesh3d::read::gltf as gltf_read;

    fn quad_mesh() -> Mesh {
        let mut m = Mesh::default();
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]);
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]);
        m
    }

    #[test]
    fn base64_matches_rfc_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn glb_layout_and_roundtrip() {
        let mesh = quad_mesh();
        let bytes = write("glb", &mesh).expect("write glb");
        // 12-byte header.
        assert_eq!(&bytes[..4], b"glTF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 2);
        assert_eq!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize,
            bytes.len()
        );
        // JSON chunk.
        let json_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        assert_eq!(&bytes[16..20], b"JSON");
        assert_eq!(json_len % 4, 0);
        let json = std::str::from_utf8(&bytes[20..20 + json_len]).unwrap();
        let v: serde_json::Value = serde_json::from_str(json.trim_end()).expect("valid json");
        assert_eq!(v["asset"]["version"], "2.0");
        assert_eq!(v["nodes"][0]["mesh"], 0);
        assert_eq!(v["meshes"][0]["primitives"][0]["attributes"]["POSITION"], 0);
        assert_eq!(v["meshes"][0]["primitives"][0]["mode"], 4);
        assert_eq!(v["accessors"][0]["componentType"], 5126);
        assert_eq!(v["accessors"][0]["count"], 4);
        let num = |x: &serde_json::Value| x.as_f64().unwrap();
        assert_eq!(num(&v["accessors"][0]["min"][0]), 0.0);
        assert_eq!(num(&v["accessors"][0]["min"][1]), 0.0);
        assert_eq!(num(&v["accessors"][0]["min"][2]), 0.0);
        assert_eq!(num(&v["accessors"][0]["max"][0]), 1.0);
        assert_eq!(num(&v["accessors"][0]["max"][1]), 1.0);
        assert_eq!(num(&v["accessors"][0]["max"][2]), 0.0);
        assert_eq!(v["accessors"][1]["componentType"], 5125);
        assert_eq!(v["accessors"][1]["count"], 6);
        // BIN chunk.
        let bin_off = 20 + json_len;
        let bin_len = u32::from_le_bytes(bytes[bin_off..bin_off + 4].try_into().unwrap()) as usize;
        assert_eq!(&bytes[bin_off + 4..bin_off + 8], b"BIN\0");
        assert_eq!(bin_len % 4, 0);
        assert_eq!(bin_off + 8 + bin_len, bytes.len());
        assert_eq!(bin_len, 4 * 12 + 6 * 4);

        let parsed = gltf_read::read(&bytes).expect("read glb");
        assert_eq!(parsed.triangles(), 2);
        assert_eq!(parsed.mesh_count, 1);
        let (min, max) = parsed.bounds().unwrap();
        assert_eq!(min, [0.0, 0.0, 0.0]);
        assert_eq!(max, [1.0, 1.0, 0.0]);
        for (a, b) in parsed.positions.iter().zip(mesh.positions.iter()) {
            for k in 0..3 {
                assert!((a[k] - b[k]).abs() < 1e-3);
            }
        }
    }

    #[test]
    fn gltf_data_uri_and_roundtrip() {
        let mesh = quad_mesh();
        let bytes = write("gltf", &mesh).expect("write gltf");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("valid json");
        let uri = v["buffers"][0]["uri"].as_str().expect("uri");
        assert!(uri.starts_with("data:application/octet-stream;base64,"));
        assert_eq!(v["buffers"][0]["byteLength"], 72);
        assert!(v["buffers"][0].get("uri").is_some());

        let parsed = gltf_read::read(&bytes).expect("read gltf");
        assert_eq!(parsed.triangles(), 2);
        assert_eq!(parsed.positions.len(), 6);
        let (min, max) = parsed.bounds().unwrap();
        assert_eq!(min, [0.0, 0.0, 0.0]);
        assert_eq!(max, [1.0, 1.0, 0.0]);
    }

    #[test]
    fn negative_and_fractional_coords_roundtrip() {
        let mut m = Mesh::default();
        m.push_triangle([-1.5, -2.0, -3.25], [0.0, 2.5, -0.125], [7.0, -0.5, 1.0]);
        for ext in ["glb", "gltf"] {
            let bytes = write(ext, &m).expect("write");
            let parsed = gltf_read::read(&bytes).expect("read");
            assert_eq!(parsed.triangles(), 1);
            for (a, b) in parsed.positions.iter().zip(m.positions.iter()) {
                for k in 0..3 {
                    assert!((a[k] - b[k]).abs() < 1e-5);
                }
            }
        }
    }

    #[test]
    fn rejects_invalid_input() {
        assert!(write("glb", &Mesh::default()).is_err());
        assert!(write("glb", &quad_mesh()).is_ok());
        assert!(write("obj", &quad_mesh()).is_err());
        let mut bad = quad_mesh();
        bad.positions.pop();
        assert!(write("glb", &bad).is_err());
        let mut nan = quad_mesh();
        nan.positions[1] = [1.0, f32::NAN, 0.0];
        assert!(write("gltf", &nan).is_err());
    }
}
