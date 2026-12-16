//! STL writer: binary STL (80-byte header, u32 LE count, 50-byte records with
//! a computed unit normal, three vertices and a zero attribute word).

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};

const HEADER_TEXT: &[u8] = b"FLIP 3D Engine binary STL";

pub fn write(mesh: &Mesh) -> Result<Vec<u8>, String> {
    if !mesh.positions.len().is_multiple_of(3) {
        return Err("STL: mesh vertex count is not a multiple of 3".to_string());
    }
    let triangles = mesh.triangles();
    if triangles == 0 {
        return Err("STL: mesh is empty".to_string());
    }
    if triangles > MAX_TRIANGLES {
        return Err(format!(
            "STL: {triangles} triangles, over the {MAX_TRIANGLES} limit"
        ));
    }
    if triangles > (u32::MAX as usize - 84) / 50 {
        return Err("STL: mesh is too large for the binary format".to_string());
    }

    let mut out = Vec::with_capacity(84 + triangles * 50);
    let mut header = [0u8; 80];
    header[..HEADER_TEXT.len()].copy_from_slice(HEADER_TEXT);
    out.extend_from_slice(&header);
    out.extend_from_slice(&(triangles as u32).to_le_bytes());

    for tri in mesh.positions.as_chunks::<3>().0 {
        for p in tri {
            if !p.iter().all(|c| c.is_finite()) {
                return Err("STL: mesh contains a non-finite coordinate".to_string());
            }
        }
        let n = normal(tri[0], tri[1], tri[2]);
        for c in n {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for p in tri {
            for c in p {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    Ok(out)
}

/// Unit normal of a triangle (zero vector when degenerate), computed in f64 to
/// avoid overflow on extreme coordinates.
fn normal(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> [f32; 3] {
    let u = [
        b[0] as f64 - a[0] as f64,
        b[1] as f64 - a[1] as f64,
        b[2] as f64 - a[2] as f64,
    ];
    let v = [
        c[0] as f64 - a[0] as f64,
        c[1] as f64 - a[1] as f64,
        c[2] as f64 - a[2] as f64,
    ];
    let nx = u[1] * v[2] - u[2] * v[1];
    let ny = u[2] * v[0] - u[0] * v[2];
    let nz = u[0] * v[1] - u[1] * v[0];
    let len = (nx * nx + ny * ny + nz * nz).sqrt();
    if len > 1e-12 {
        [(nx / len) as f32, (ny / len) as f32, (nz / len) as f32]
    } else {
        [0.0, 0.0, 0.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::mesh3d::read::stl as stl_read;

    fn sample_mesh() -> Mesh {
        let mut m = Mesh::default();
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        m.push_triangle([0.0, 0.0, 0.5], [0.0, 1.0, 0.5], [1.0, 0.0, 0.5]);
        m
    }

    #[test]
    fn roundtrip() {
        let mesh = sample_mesh();
        let bytes = write(&mesh).expect("write stl");
        assert_eq!(bytes.len(), 84 + 2 * 50);
        assert_eq!(&bytes[..4], b"FLIP");
        assert_eq!(
            u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]),
            2
        );
        let parsed = stl_read::read(&bytes).expect("read stl");
        assert_eq!(parsed.triangles(), mesh.triangles());
        assert_eq!(parsed.positions, mesh.positions);
    }

    #[test]
    fn writes_unit_normals() {
        let mesh = sample_mesh();
        let bytes = write(&mesh).expect("write stl");
        // First record normal: z = +1 for CCW triangle in the xy plane.
        let n = [
            f32::from_le_bytes(bytes[84..88].try_into().unwrap()),
            f32::from_le_bytes(bytes[88..92].try_into().unwrap()),
            f32::from_le_bytes(bytes[92..96].try_into().unwrap()),
        ];
        assert!((n[0]).abs() < 1e-6);
        assert!((n[1]).abs() < 1e-6);
        assert!((n[2] - 1.0).abs() < 1e-6);
        // Second record: reversed winding -> z = -1.
        let n2 = f32::from_le_bytes(bytes[134 + 8..134 + 12].try_into().unwrap());
        assert!((n2 + 1.0).abs() < 1e-6);
        // Attribute word is zero.
        for rec in 0..2 {
            let base = 84 + rec * 50;
            assert_eq!(&bytes[base + 48..base + 50], &[0, 0]);
        }
    }

    #[test]
    fn degenerate_triangle_gets_zero_normal() {
        let mut m = Mesh::default();
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]);
        let bytes = write(&m).expect("write");
        let n = [
            f32::from_le_bytes(bytes[84..88].try_into().unwrap()),
            f32::from_le_bytes(bytes[88..92].try_into().unwrap()),
            f32::from_le_bytes(bytes[92..96].try_into().unwrap()),
        ];
        assert_eq!(n, [0.0, 0.0, 0.0]);
    }

    #[test]
    fn rejects_invalid_meshes() {
        assert!(write(&Mesh::default()).is_err());
        let mut bad = sample_mesh();
        bad.positions.pop();
        assert!(write(&bad).is_err());
        let mut nan = sample_mesh();
        nan.positions[0] = [f32::NAN, 0.0, 0.0];
        assert!(write(&nan).is_err());
    }
}
