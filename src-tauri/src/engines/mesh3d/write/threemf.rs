//! 3MF (3D Manufacturing Format) writer.
//!
//! Port of FLIP 1.0.4 `Write3mf` (Mesh3DVectorGeoEngine.cs): emits an OPC zip package
//! with `[Content_Types].xml`, `_rels/.rels` and `3D/3dmodel.model` (3MF core namespace
//! 2015/02, `unit="millimeter"`, one object `id="1"` and one build item).

use crate::engines::mesh3d::Mesh;
use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::io::{Cursor, Write as IoWrite};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="model" ContentType="application/vnd.ms-package.3dmanufacturing-3dmodel+xml"/>
</Types>
"#;

const RELS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Target="/3D/3dmodel.model" Id="rel0" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/>
</Relationships>
"#;

pub fn write(mesh: &Mesh) -> Result<Vec<u8>, String> {
    let (verts, faces) = indexed(mesh);
    let model = build_model_xml(&verts, &faces);

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let parts: [(&str, &str); 3] = [
        ("[Content_Types].xml", CONTENT_TYPES),
        ("_rels/.rels", RELS),
        ("3D/3dmodel.model", &model),
    ];
    for (name, body) in parts {
        zip.start_file(name, opts)
            .map_err(|e| format!("3MF write: cannot start part {name}: {e}"))?;
        zip.write_all(body.as_bytes())
            .map_err(|e| format!("3MF write: cannot write part {name}: {e}"))?;
    }
    let cursor = zip
        .finish()
        .map_err(|e| format!("3MF write: cannot finalize archive: {e}"))?;
    Ok(cursor.into_inner())
}

/// Shortest representation that round-trips an `f32`; non-finite values become 0 so the
/// XML stays schema-valid.
fn fmt_num(v: f32) -> String {
    if v.is_finite() {
        format!("{v}")
    } else {
        "0".to_string()
    }
}

/// Deduplicate corners into an indexed mesh (exact-bit keys, lossless: kept vertices keep
/// their original coordinates, unlike the C# quantized key which only merges vertices).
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

fn build_model_xml(verts: &[[f32; 3]], faces: &[[u32; 3]]) -> String {
    let mut xml = String::with_capacity(256 + verts.len() * 64 + faces.len() * 48);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(
        "<model unit=\"millimeter\" xml:lang=\"en-US\" \
         xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\">\n",
    );
    xml.push_str("  <resources>\n");
    xml.push_str("    <object id=\"1\" type=\"model\">\n");
    xml.push_str("      <mesh>\n");
    xml.push_str("        <vertices>\n");
    for v in verts {
        let _ = writeln!(
            xml,
            "          <vertex x=\"{}\" y=\"{}\" z=\"{}\"/>",
            fmt_num(v[0]),
            fmt_num(v[1]),
            fmt_num(v[2])
        );
    }
    xml.push_str("        </vertices>\n");
    xml.push_str("        <triangles>\n");
    for f in faces {
        let _ = writeln!(
            xml,
            "          <triangle v1=\"{}\" v2=\"{}\" v3=\"{}\"/>",
            f[0], f[1], f[2]
        );
    }
    xml.push_str("        </triangles>\n");
    xml.push_str("      </mesh>\n");
    xml.push_str("    </object>\n");
    xml.push_str("  </resources>\n");
    xml.push_str("  <build>\n");
    xml.push_str("    <item objectid=\"1\"/>\n");
    xml.push_str("  </build>\n");
    xml.push_str("</model>\n");
    xml
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::mesh3d::read::threemf as reader;
    use std::io::Read;
    use zip::ZipArchive;

    fn triangle_soup() -> Mesh {
        let mut m = Mesh::default();
        m.push_triangle([0.1, -2.5, 3.75], [1.0, 0.0, 0.0], [0.0, 1.0 / 3.0, 0.0]);
        m.push_triangle([0.1, -2.5, 3.75], [0.0, 231.0, -0.125], [7.0, 8.0, 9.0]);
        m.mesh_count = 1;
        m
    }

    fn zip_names(bytes: &[u8]) -> Vec<String> {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().to_string())
            .collect()
    }

    fn zip_part(bytes: &[u8], name: &str) -> String {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut out = String::new();
        entry.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn round_trip_preserves_triangles_and_bounds() {
        let mesh = triangle_soup();
        let bytes = write(&mesh).unwrap();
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
    }

    #[test]
    fn package_contains_required_parts_and_namespace() {
        let bytes = write(&triangle_soup()).unwrap();
        let names = zip_names(&bytes);
        assert_eq!(
            names,
            vec![
                "[Content_Types].xml".to_string(),
                "_rels/.rels".to_string(),
                "3D/3dmodel.model".to_string()
            ]
        );
        let model = zip_part(&bytes, "3D/3dmodel.model");
        assert!(model.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(model.contains(
            "xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\""
        ));
        assert!(model.contains("unit=\"millimeter\""));
        assert!(model.contains("<object id=\"1\" type=\"model\">"));
        assert!(model.contains("<item objectid=\"1\"/>"));
        assert!(zip_part(&bytes, "[Content_Types].xml")
            .contains("application/vnd.ms-package.3dmanufacturing-3dmodel+xml"));
        assert!(zip_part(&bytes, "_rels/.rels").contains("Target=\"/3D/3dmodel.model\""));
    }

    #[test]
    fn deduplicates_shared_vertices() {
        // Two triangles sharing the edge (0,1) -> 4 unique vertices, 2 triangles.
        let mut mesh = Mesh::default();
        mesh.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        mesh.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        let bytes = write(&mesh).unwrap();
        let model = zip_part(&bytes, "3D/3dmodel.model");
        assert_eq!(model.matches("<vertex ").count(), 4);
        assert_eq!(model.matches("<triangle ").count(), 2);
        let back = reader::read(&bytes).unwrap();
        assert_eq!(back.triangles(), 2);
    }

    #[test]
    fn empty_mesh_writes_valid_package_without_triangles() {
        let bytes = write(&Mesh::default()).unwrap();
        let model = zip_part(&bytes, "3D/3dmodel.model");
        assert!(!model.contains("<triangle "));
        assert!(!model.contains("<vertex "));
        assert!(reader::read(&bytes).is_err());
    }

    #[test]
    fn non_finite_coordinates_are_sanitized() {
        let mut mesh = Mesh::default();
        mesh.push_triangle([f32::NAN, f32::INFINITY, 1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]);
        let bytes = write(&mesh).unwrap();
        let model = zip_part(&bytes, "3D/3dmodel.model");
        assert!(!model.contains("NaN"));
        assert!(!model.contains("inf"));
        let back = reader::read(&bytes).unwrap();
        assert_eq!(back.triangles(), 1);
        assert_eq!(back.positions[0], [0.0, 0.0, 1.0]);
    }
}
