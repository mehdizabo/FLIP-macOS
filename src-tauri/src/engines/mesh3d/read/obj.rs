//! Wavefront OBJ reader: `v` positions and `f` faces (fan-triangulated).
//!
//! Face vertices accept every OBJ index form (`a`, `a/b`, `a//c`, `a/b/c`) and
//! negative (relative) indices. `vt`, `vn`, `usemtl`, `mtllib`, `s` and any
//! other directive are ignored. `o`/`g` directives are counted as sub-meshes.

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};

fn parse_f32(tok: &str, line_no: usize) -> Result<f32, String> {
    let v: f32 = tok
        .parse()
        .map_err(|_| format!("OBJ line {line_no}: invalid coordinate '{tok}'"))?;
    if !v.is_finite() {
        return Err(format!(
            "OBJ line {line_no}: non-finite coordinate '{tok}'"
        ));
    }
    Ok(v)
}

pub fn read(bytes: &[u8]) -> Result<Mesh, String> {
    let text = String::from_utf8_lossy(bytes);
    let mut vertices: Vec<[f32; 3]> = Vec::new();
    let mut mesh = Mesh::default();
    let mut groups = 0usize;
    let mut face_indices: Vec<usize> = Vec::new();

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut toks = line.split_whitespace();
        let Some(kw) = toks.next() else { continue };
        match kw {
            "v" => {
                let mut coords = [0f32; 3];
                for c in coords.iter_mut() {
                    let tok = toks.next().ok_or_else(|| {
                        format!("OBJ line {line_no}: 'v' needs at least 3 coordinates")
                    })?;
                    *c = parse_f32(tok, line_no)?;
                }
                // A 4th coordinate (w) or trailing vertex colors are accepted and ignored.
                vertices.push(coords);
            }
            "f" => {
                face_indices.clear();
                for tok in toks {
                    if tok.starts_with('#') {
                        break;
                    }
                    let vpart = tok.split('/').next().unwrap_or("");
                    if vpart.is_empty() {
                        return Err(format!(
                            "OBJ line {line_no}: malformed face vertex '{tok}'"
                        ));
                    }
                    let raw_idx: i64 = vpart.parse().map_err(|_| {
                        format!("OBJ line {line_no}: invalid face index '{tok}'")
                    })?;
                    let resolved = if raw_idx < 0 {
                        vertices.len() as i64 + raw_idx
                    } else {
                        raw_idx - 1
                    };
                    if resolved < 0 || resolved >= vertices.len() as i64 {
                        return Err(format!(
                            "OBJ line {line_no}: face index '{tok}' out of range ({} vertices so far)",
                            vertices.len()
                        ));
                    }
                    face_indices.push(resolved as usize);
                }
                if face_indices.len() < 3 {
                    return Err(format!(
                        "OBJ line {line_no}: face needs at least 3 vertices, found {}",
                        face_indices.len()
                    ));
                }
                let added = face_indices.len() - 2;
                if mesh.triangles() + added > MAX_TRIANGLES {
                    return Err(format!("OBJ: more than {MAX_TRIANGLES} triangles"));
                }
                // Fan triangulation.
                for i in 1..face_indices.len() - 1 {
                    mesh.push_triangle(
                        vertices[face_indices[0]],
                        vertices[face_indices[i]],
                        vertices[face_indices[i + 1]],
                    );
                }
            }
            "o" | "g" => groups += 1,
            _ => {}
        }
    }

    if mesh.triangles() == 0 {
        return Err("OBJ: no triangles found".to_string());
    }
    mesh.mesh_count = groups.max(1);
    Ok(mesh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quads_and_negative_indices() {
        let obj = "# comment\n\
             mtllib model.mtl\n\
             o quad\n\
             v 0 0 0\n\
             v 1 0 0\n\
             v 1 1 0\n\
             v 0 1 0\n\
             vt 0 0\n\
             vn 0 0 1\n\
             usemtl red\n\
             s off\n\
             g group1\n\
             f 1 2 3 4\n\
             f -4 -3 -2\n";
        let mesh = read(obj.as_bytes()).expect("obj");
        // Quad -> 2 triangles, last face 1 triangle.
        assert_eq!(mesh.triangles(), 3);
        assert_eq!(mesh.mesh_count, 2);
        assert_eq!(mesh.positions[0], [0.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[1], [1.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[2], [1.0, 1.0, 0.0]);
        // Second fan triangle of the quad.
        assert_eq!(mesh.positions[3], [0.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[4], [1.0, 1.0, 0.0]);
        assert_eq!(mesh.positions[5], [0.0, 1.0, 0.0]);
        // Negative indices resolve relative to 4 vertices: -4 -> 0, -3 -> 1, -2 -> 2.
        assert_eq!(mesh.positions[6], [0.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[7], [1.0, 0.0, 0.0]);
        assert_eq!(mesh.positions[8], [1.0, 1.0, 0.0]);
    }

    #[test]
    fn parses_face_index_forms() {
        let obj = "v 0 0 0\nv 1 0 0\nv 0 1 0\n\
                   vt 0 0\nvt 1 0\nvt 0 1\n\
                   vn 0 0 1\n\
                   f 1/1 2/2 3/3\n\
                   f 1//1 2//1 3//1\n\
                   f 1/1/1 2/2/1 3/3/1\n";
        let mesh = read(obj.as_bytes()).expect("obj");
        assert_eq!(mesh.triangles(), 3);
        assert_eq!(mesh.mesh_count, 1);
        assert_eq!(mesh.positions.len(), 9);
    }

    #[test]
    fn accepts_vertex_w_and_crlf() {
        let obj = "v 1 2 3 1.0\r\nv 4 5 6 1.0\r\nv 7 8 9 1.0\r\nv 1 2 3 0 0.5 0.5 0.5\r\nf 1 2 3\r\nf 1 2 4\r\n";
        let mesh = read(obj.as_bytes()).expect("obj");
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.positions[0], [1.0, 2.0, 3.0]);
    }

    #[test]
    fn rejects_bad_faces() {
        assert!(read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 9\n").is_err());
        assert!(read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2\n").is_err());
        assert!(read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 0 1 2\n").is_err());
        assert!(read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 x 3\n").is_err());
        assert!(read(b"v 0 0 0\nv 1 nan 0\nv 0 1 0\nf 1 2 3\n").is_err());
        assert!(read(b"v 0 0\n").is_err());
    }

    #[test]
    fn garbage_is_err() {
        assert!(read(b"").is_err());
        assert!(read(b"hello world\nthis is not obj\n").is_err());
        assert!(read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\n").is_err());
    }
}
