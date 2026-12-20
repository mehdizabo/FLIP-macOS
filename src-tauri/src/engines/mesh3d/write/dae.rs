//! DAE (COLLADA 1.4.1) writer.
//!
//! Port of FLIP 1.0.4 `WriteDae` (Mesh3DVectorGeoEngine.cs): one `flip-mesh` geometry
//! with a position `source`, `<vertices>` and a `<triangles>` primitive, instanced by a
//! single `FlipNode` in a `Scene` visual scene. Adds the standard `asset` metadata
//! (`contributor`, `created`, `unit`, `up_axis`) around the same structure.

use crate::engines::mesh3d::Mesh;
use std::collections::HashMap;
use std::fmt::Write as FmtWrite;

pub fn write(mesh: &Mesh) -> Result<Vec<u8>, String> {
    let (verts, faces) = indexed(mesh);

    let mut pos_list = String::new();
    for (i, v) in verts.iter().enumerate() {
        if i > 0 {
            pos_list.push(' ');
        }
        let _ = write!(
            pos_list,
            "{} {} {}",
            fmt_num(v[0]),
            fmt_num(v[1]),
            fmt_num(v[2])
        );
    }

    let mut idx_list = String::new();
    for (i, f) in faces.iter().enumerate() {
        if i > 0 {
            idx_list.push(' ');
        }
        let _ = write!(idx_list, "{} {} {}", f[0], f[1], f[2]);
    }

    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    let mut xml = String::with_capacity(1024 + pos_list.len() + idx_list.len());
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    xml.push_str(
        "<COLLADA xmlns=\"http://www.collada.org/2005/11/COLLADASchema\" version=\"1.4.1\">\n",
    );
    xml.push_str("  <asset>\n");
    xml.push_str("    <contributor>\n");
    xml.push_str("      <authoring_tool>FLIP for macOS</authoring_tool>\n");
    xml.push_str("    </contributor>\n");
    let _ = writeln!(xml, "    <created>{created}</created>");
    xml.push_str("    <unit name=\"meter\" meter=\"1\"/>\n");
    xml.push_str("    <up_axis>Y_UP</up_axis>\n");
    xml.push_str("  </asset>\n");
    xml.push_str("  <library_geometries>\n");
    xml.push_str("    <geometry id=\"flip-mesh\" name=\"FlipMesh\">\n");
    xml.push_str("      <mesh>\n");
    xml.push_str("        <source id=\"flip-positions\">\n");
    let _ = writeln!(
        xml,
        "          <float_array id=\"flip-positions-array\" count=\"{}\">{pos_list}</float_array>",
        verts.len() * 3
    );
    xml.push_str("          <technique_common>\n");
    let _ = writeln!(
        xml,
        "            <accessor source=\"#flip-positions-array\" count=\"{}\" stride=\"3\">",
        verts.len()
    );
    xml.push_str("              <param name=\"X\" type=\"float\"/>\n");
    xml.push_str("              <param name=\"Y\" type=\"float\"/>\n");
    xml.push_str("              <param name=\"Z\" type=\"float\"/>\n");
    xml.push_str("            </accessor>\n");
    xml.push_str("          </technique_common>\n");
    xml.push_str("        </source>\n");
    xml.push_str("        <vertices id=\"flip-vertices\">\n");
    xml.push_str("          <input semantic=\"POSITION\" source=\"#flip-positions\"/>\n");
    xml.push_str("        </vertices>\n");
    let _ = writeln!(xml, "        <triangles count=\"{}\">", faces.len());
    xml.push_str("          <input semantic=\"VERTEX\" source=\"#flip-vertices\" offset=\"0\"/>\n");
    let _ = writeln!(xml, "          <p>{idx_list}</p>");
    xml.push_str("        </triangles>\n");
    xml.push_str("      </mesh>\n");
    xml.push_str("    </geometry>\n");
    xml.push_str("  </library_geometries>\n");
    xml.push_str("  <library_visual_scenes>\n");
    xml.push_str("    <visual_scene id=\"Scene\" name=\"Scene\">\n");
    xml.push_str("      <node id=\"FlipNode\" name=\"FlipNode\" type=\"NODE\">\n");
    xml.push_str("        <instance_geometry url=\"#flip-mesh\"/>\n");
    xml.push_str("      </node>\n");
    xml.push_str("    </visual_scene>\n");
    xml.push_str("  </library_visual_scenes>\n");
    xml.push_str("  <scene>\n");
    xml.push_str("    <instance_visual_scene url=\"#Scene\"/>\n");
    xml.push_str("  </scene>\n");
    xml.push_str("</COLLADA>\n");
    Ok(xml.into_bytes())
}

/// Shortest representation that round-trips an `f32`; non-finite values become 0 so the
/// document stays schema-valid.
fn fmt_num(v: f32) -> String {
    if v.is_finite() {
        format!("{v}")
    } else {
        "0".to_string()
    }
}

/// Deduplicate corners into an indexed mesh (exact-bit keys, lossless).
fn indexed(mesh: &Mesh) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let mut lookup: HashMap<[u32; 3], u32> = HashMap::new();
    let mut verts: Vec<[f32; 3]> = Vec::new();
    let mut faces: Vec<[u32; 3]> = Vec::new();
    for tri in mesh.positions.as_chunks::<3>().0 {
        let mut idx = [0u32; 3];
        for (k, slot) in idx.iter_mut().enumerate() {
            let p = tri[k];
            let clean = [
                if p[0].is_finite() { p[0] } else { 0.0 },
                if p[1].is_finite() { p[1] } else { 0.0 },
                if p[2].is_finite() { p[2] } else { 0.0 },
            ];
            let key = [
                clean[0].to_bits(),
                clean[1].to_bits(),
                clean[2].to_bits(),
            ];
            let next = match lookup.get(&key) {
                Some(&i) => i,
                None => {
                    let i = verts.len() as u32;
                    verts.push(clean);
                    lookup.insert(key, i);
                    i
                }
            };
            *slot = next;
        }
        faces.push(idx);
    }
    (verts, faces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::mesh3d::read::dae as reader;

    fn triangle_soup() -> Mesh {
        let mut m = Mesh::default();
        m.push_triangle([0.1, -2.5, 3.75], [1.0, 0.0, 0.0], [0.0, 1.0 / 3.0, 0.0]);
        m.push_triangle([0.1, -2.5, 3.75], [0.0, 231.0, -0.125], [7.0, 8.0, 9.0]);
        m.mesh_count = 1;
        m
    }

    #[test]
    fn round_trip_preserves_triangles_and_bounds() {
        let mesh = triangle_soup();
        let bytes = write(&mesh).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        let back = reader::read(&bytes).unwrap();
        assert_eq!(back.triangles(), mesh.triangles());
        assert_eq!(back.positions.len(), mesh.positions.len());
        let (min_a, max_a) = mesh.bounds().unwrap();
        let (min_b, max_b) = back.bounds().unwrap();
        for k in 0..3 {
            assert!((min_a[k] - min_b[k]).abs() < 1e-3, "{min_a:?} vs {min_b:?}");
            assert!((max_a[k] - max_b[k]).abs() < 1e-3, "{max_a:?} vs {max_b:?}");
        }
        for (a, b) in mesh.positions.iter().zip(back.positions.iter()) {
            for k in 0..3 {
                assert!((a[k] - b[k]).abs() < 1e-3, "{a:?} vs {b:?}");
            }
        }
        assert_eq!(back.mesh_count, 1);
        // The written node carries no transform, so corners must be bit-for-bit nearby.
        assert!(text.contains("version=\"1.4.1\""));
    }

    #[test]
    fn document_structure_matches_collada_1_4_1_layout() {
        let bytes = write(&triangle_soup()).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"));
        assert!(text.contains("<COLLADA xmlns=\"http://www.collada.org/2005/11/COLLADASchema\" version=\"1.4.1\">"));
        assert!(text.contains("<contributor>"));
        assert!(text.contains("<authoring_tool>FLIP for macOS</authoring_tool>"));
        assert!(text.contains("<created>"));
        assert!(text.contains("<unit name=\"meter\" meter=\"1\"/>"));
        assert!(text.contains("<up_axis>Y_UP</up_axis>"));
        assert!(text.contains("<geometry id=\"flip-mesh\" name=\"FlipMesh\">"));
        assert!(text.contains("<float_array id=\"flip-positions-array\" count=\"15\">"));
        assert!(text.contains("<accessor source=\"#flip-positions-array\" count=\"5\" stride=\"3\">"));
        assert!(text.contains("<vertices id=\"flip-vertices\">"));
        assert!(text.contains("<input semantic=\"POSITION\" source=\"#flip-positions\"/>"));
        assert!(text.contains("<triangles count=\"2\">"));
        assert!(text.contains("<input semantic=\"VERTEX\" source=\"#flip-vertices\" offset=\"0\"/>"));
        assert!(text.contains("<p>0 1 2 0 3 4</p>"));
        assert!(text.contains("<visual_scene id=\"Scene\" name=\"Scene\">"));
        assert!(text.contains("<node id=\"FlipNode\" name=\"FlipNode\" type=\"NODE\">"));
        assert!(text.contains("<instance_geometry url=\"#flip-mesh\"/>"));
        assert!(text.contains("<instance_visual_scene url=\"#Scene\"/>"));
    }

    #[test]
    fn deduplicates_shared_vertices() {
        let mut mesh = Mesh::default();
        mesh.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        mesh.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        let text = String::from_utf8(write(&mesh).unwrap()).unwrap();
        assert!(text.contains("count=\"12\""), "4 unique verts * 3 = 12");
        assert!(text.contains("<p>0 1 2 0 1 3</p>"));
        let back = reader::read(text.as_bytes()).unwrap();
        assert_eq!(back.triangles(), 2);
    }

    #[test]
    fn empty_mesh_writes_wellformed_document_without_triangles() {
        let bytes = write(&Mesh::default()).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("<triangles count=\"0\">"));
        assert!(text.contains("<p></p>"));
        assert!(reader::read(text.as_bytes()).is_err());
    }

    #[test]
    fn non_finite_coordinates_are_sanitized() {
        let mut mesh = Mesh::default();
        mesh.push_triangle([f32::NAN, f32::NEG_INFINITY, 1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]);
        let text = String::from_utf8(write(&mesh).unwrap()).unwrap();
        assert!(!text.contains("NaN"));
        assert!(!text.contains("inf"));
        let back = reader::read(text.as_bytes()).unwrap();
        assert_eq!(back.triangles(), 1);
        assert_eq!(back.positions[0], [0.0, 0.0, 1.0]);
    }
}
