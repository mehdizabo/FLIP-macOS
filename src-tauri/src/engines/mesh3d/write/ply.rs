//! PLY writer: ASCII PLY with deduplicated `float` vertex positions and one
//! triangle face per line (`property list uchar int vertex_indices`).

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};
use std::collections::HashMap;
use std::fmt::Write as _;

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
        return Err("PLY: mesh vertex count is not a multiple of 3".to_string());
    }
    let triangles = mesh.triangles();
    if triangles == 0 {
        return Err("PLY: mesh is empty".to_string());
    }
    if triangles > MAX_TRIANGLES {
        return Err(format!(
            "PLY: {triangles} triangles, over the {MAX_TRIANGLES} limit"
        ));
    }
    let mut verts: Vec<[f32; 3]> = Vec::new();
    let mut map: HashMap<[u32; 3], u32> = HashMap::new();
    let mut faces: Vec<[u32; 3]> = Vec::with_capacity(triangles);

    for tri in mesh.positions.as_chunks::<3>().0 {
        let mut face = [0u32; 3];
        for (slot, p) in tri.iter().enumerate() {
            if !p.iter().all(|c| c.is_finite()) {
                return Err("PLY: mesh contains a non-finite coordinate".to_string());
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

pub fn write(mesh: &Mesh) -> Result<Vec<u8>, String> {
    let (verts, faces) = indexed(mesh)?;
    let mut out = String::with_capacity(256 + verts.len() * 28 + faces.len() * 16);
    out.push_str("ply\n");
    out.push_str("format ascii 1.0\n");
    let _ = writeln!(out, "element vertex {}", verts.len());
    out.push_str("property float x\n");
    out.push_str("property float y\n");
    out.push_str("property float z\n");
    let _ = writeln!(out, "element face {}", faces.len());
    out.push_str("property list uchar int vertex_indices\n");
    out.push_str("end_header\n");
    for v in &verts {
        let _ = writeln!(out, "{} {} {}", v[0], v[1], v[2]);
    }
    for f in &faces {
        let _ = writeln!(out, "3 {} {} {}", f[0], f[1], f[2]);
    }
    Ok(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::mesh3d::read::ply as ply_read;

    fn quad_mesh() -> Mesh {
        let mut m = Mesh::default();
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]);
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]);
        m
    }

    #[test]
    fn roundtrip() {
        let mesh = quad_mesh();
        let bytes = write(&mesh).expect("write ply");
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.starts_with("ply\nformat ascii 1.0\n"));
        assert!(text.contains("element vertex 4\n"));
        assert!(text.contains("element face 2\n"));
        assert!(text.contains("property list uchar int vertex_indices\n"));
        assert!(text.contains("3 0 1 2\n"));
        assert!(text.contains("3 0 2 3\n"));

        let parsed = ply_read::read(&bytes).expect("read ply");
        assert_eq!(parsed.triangles(), mesh.triangles());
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
    fn roundtrip_negative_coords() {
        let mut m = Mesh::default();
        m.push_triangle([-1.5, -2.0, -3.25], [0.0, 2.5, -0.125], [7.0, -0.5, 1.0]);
        let bytes = write(&m).expect("write");
        let parsed = ply_read::read(&bytes).expect("read");
        assert_eq!(parsed.triangles(), 1);
        assert_eq!(parsed.positions, m.positions);
    }

    #[test]
    fn rejects_invalid_meshes() {
        assert!(write(&Mesh::default()).is_err());
        let mut bad = quad_mesh();
        bad.positions.pop();
        assert!(write(&bad).is_err());
        let mut nan = quad_mesh();
        nan.positions[0] = [f32::NAN, 0.0, 0.0];
        assert!(write(&nan).is_err());
    }
}
