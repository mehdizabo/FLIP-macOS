//! 3MF (3D Manufacturing Format) reader.
//!
//! A 3MF file is an OPC zip package whose model part (`3D/3dmodel.model`, or the first
//! `*.model` part found) is XML. This is a port of FLIP 1.0.4 `Load3mf`
//! (Mesh3DVectorGeoEngine.cs) extended to honour the placement transforms the C# code
//! skipped:
//!
//! * `build/item/@transform` places a top-level object;
//! * `resources/object/components/component/@transform` composes sub-objects
//!   (`objectid` + transform) inside an assembly object.
//!
//! 3MF transforms are 12 numbers in row-major order (`m00 m01 m02 m10 m11 m12 m20 m21
//! m22 m30 m31 m32`) applied to row vectors, so the translation lives in `m30 m31 m32`
//! and a composed transform is `component * parent` in row-vector product order.

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use zip::ZipArchive;

/// Maximum number of zip entries inspected in a 3MF package.
const MAX_ZIP_ENTRIES: usize = 512;
/// Maximum uncompressed size of the model part (256 MiB), enforced before inflating.
const MAX_MODEL_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum vertices in a single `<mesh>` object.
const MAX_MESH_VERTICES: usize = 4_000_000;
/// Maximum `<object>` definitions in one model part.
const MAX_OBJECTS: usize = 100_000;
/// Maximum nesting depth of component references.
const MAX_DEPTH: usize = 64;

pub fn read(bytes: &[u8]) -> Result<Mesh, String> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("3MF: not a valid zip archive: {e}"))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "3MF: archive has {} entries, over the {MAX_ZIP_ENTRIES} entry limit",
            archive.len()
        ));
    }
    let model_index = find_model_entry(&mut archive)?;
    let xml = read_model_entry(&mut archive, model_index)?;
    parse_model(&xml)
}

/// Pick the model part: `3D/3dmodel.model` if present, else the first `*.model` under
/// the `3D/` folder, else the first `*.model` entry anywhere in the package.
fn find_model_entry(archive: &mut ZipArchive<Cursor<&[u8]>>) -> Result<usize, String> {
    let mut preferred = None;
    let mut in_3d = None;
    let mut anywhere = None;
    for i in 0..archive.len() {
        let name = {
            let entry = match archive.by_index(i) {
                Ok(e) => e,
                Err(_) => continue,
            };
            entry.name().trim_start_matches('/').replace('\\', "/")
        };
        if name.ends_with('/') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".model") {
            continue;
        }
        if lower == "3d/3dmodel.model" {
            preferred.get_or_insert(i);
        } else if lower.starts_with("3d/") {
            in_3d.get_or_insert(i);
        } else {
            anywhere.get_or_insert(i);
        }
    }
    preferred
        .or(in_3d)
        .or(anywhere)
        .ok_or_else(|| "3MF: no .model part found in archive".to_string())
}

fn read_model_entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    index: usize,
) -> Result<Vec<u8>, String> {
    let entry = archive
        .by_index(index)
        .map_err(|e| format!("3MF: cannot open model part: {e}"))?;
    let declared = entry.size();
    if declared > MAX_MODEL_BYTES {
        return Err(format!(
            "3MF: model part is {declared} bytes uncompressed, over the 256 MiB limit"
        ));
    }
    let mut data = Vec::with_capacity(declared.min(16 * 1024 * 1024) as usize);
    // Limit the read as well: the declared size comes from the archive header and can lie.
    entry
        .take(MAX_MODEL_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("3MF: cannot inflate model part: {e}"))?;
    if data.len() as u64 > MAX_MODEL_BYTES {
        return Err("3MF: model part exceeds the 256 MiB limit".to_string());
    }
    Ok(data)
}

// ── Affine transforms (row-vector convention, matching the 3MF spec) ──────────────

#[derive(Clone, Copy)]
struct Affine([f32; 12]);

impl Affine {
    const IDENTITY: Affine = Affine([
        1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
    ]);

    fn apply(&self, p: [f32; 3]) -> [f32; 3] {
        let m = &self.0;
        [
            p[0] * m[0] + p[1] * m[3] + p[2] * m[6] + m[9],
            p[0] * m[1] + p[1] * m[4] + p[2] * m[7] + m[10],
            p[0] * m[2] + p[1] * m[5] + p[2] * m[8] + m[11],
        ]
    }

    /// Row-vector product `self * other`: a point is transformed by `self` first, then
    /// by `other`.
    fn mul(&self, other: &Affine) -> Affine {
        let a = &self.0;
        let b = &other.0;
        let lin = |r: usize, c: usize| a[r] * b[c] + a[r + 1] * b[c + 3] + a[r + 2] * b[c + 6];
        let tr = |c: usize| a[9] * b[c] + a[10] * b[c + 3] + a[11] * b[c + 6] + b[c + 9];
        Affine([
            lin(0, 0),
            lin(0, 1),
            lin(0, 2),
            lin(3, 0),
            lin(3, 1),
            lin(3, 2),
            lin(6, 0),
            lin(6, 1),
            lin(6, 2),
            tr(0),
            tr(1),
            tr(2),
        ])
    }
}

// ── XML model parsing ──────────────────────────────────────────────────────────────

#[derive(Default)]
struct RawMesh {
    verts: Vec<[f32; 3]>,
    tris: Vec<[i64; 3]>,
}

struct ObjectDef {
    id: u32,
    mesh: Option<RawMesh>,
    components: Vec<(u32, Affine)>,
}

fn attr(e: &BytesStart<'_>, name: &[u8]) -> Result<Option<String>, String> {
    for a in e.attributes() {
        let a = a.map_err(|err| format!("3MF: malformed attribute: {err}"))?;
        if a.key.local_name().as_ref() == name {
            let value = a
                .unescape_value()
                .map_err(|err| format!("3MF: malformed attribute value: {err}"))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

fn parse_finite(text: &str, what: &str) -> Result<f32, String> {
    let v: f32 = text
        .trim()
        .parse()
        .map_err(|_| format!("3MF: invalid {what} value: {text:?}"))?;
    if v.is_finite() {
        Ok(v)
    } else {
        Err(format!("3MF: non-finite {what} value: {text:?}"))
    }
}

/// Vertex coordinate; missing attribute defaults to 0 as in the C# reader.
fn attr_coord(e: &BytesStart<'_>, name: &[u8]) -> Result<f32, String> {
    match attr(e, name)? {
        Some(s) => parse_finite(&s, "vertex coordinate"),
        None => Ok(0.0),
    }
}

/// Triangle index; missing attribute defaults to 0, non-numeric text is an error.
fn attr_index(e: &BytesStart<'_>, name: &[u8]) -> Result<i64, String> {
    match attr(e, name)? {
        Some(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("3MF: invalid triangle index: {s:?}")),
        None => Ok(0),
    }
}

fn attr_u32(e: &BytesStart<'_>, name: &[u8]) -> Result<Option<u32>, String> {
    match attr(e, name)? {
        Some(s) => s
            .trim()
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("3MF: invalid id value: {s:?}")),
        None => Ok(None),
    }
}

fn parse_transform(text: &str) -> Result<Affine, String> {
    let mut nums = [0f32; 12];
    let mut count = 0usize;
    for token in text.split_whitespace() {
        if count >= 12 {
            return Err("3MF: transform has more than 12 numbers".to_string());
        }
        nums[count] = parse_finite(token, "transform")?;
        count += 1;
    }
    if count != 12 {
        return Err(format!("3MF: transform has {count} numbers, expected 12"));
    }
    Ok(Affine(nums))
}

fn attr_transform(e: &BytesStart<'_>) -> Result<Affine, String> {
    match attr(e, b"transform")? {
        Some(t) => parse_transform(&t),
        None => Ok(Affine::IDENTITY),
    }
}

fn push_vertex(
    objects: &mut [ObjectDef],
    cur: Option<usize>,
    in_vertices: bool,
    e: &BytesStart<'_>,
) -> Result<(), String> {
    if !in_vertices {
        return Ok(());
    }
    let Some(ci) = cur else { return Ok(()) };
    let Some(mesh) = objects[ci].mesh.as_mut() else {
        return Ok(());
    };
    if mesh.verts.len() >= MAX_MESH_VERTICES {
        return Err(format!(
            "3MF: mesh exceeds the {MAX_MESH_VERTICES} vertex limit"
        ));
    }
    let x = attr_coord(e, b"x")?;
    let y = attr_coord(e, b"y")?;
    let z = attr_coord(e, b"z")?;
    mesh.verts.push([x, y, z]);
    Ok(())
}

fn push_triangle(
    objects: &mut [ObjectDef],
    cur: Option<usize>,
    in_triangles: bool,
    e: &BytesStart<'_>,
) -> Result<(), String> {
    if !in_triangles {
        return Ok(());
    }
    let Some(ci) = cur else { return Ok(()) };
    let Some(mesh) = objects[ci].mesh.as_mut() else {
        return Ok(());
    };
    if mesh.tris.len() >= MAX_TRIANGLES {
        return Err(format!(
            "3MF: mesh exceeds the {MAX_TRIANGLES} triangle limit"
        ));
    }
    let v1 = attr_index(e, b"v1")?;
    let v2 = attr_index(e, b"v2")?;
    let v3 = attr_index(e, b"v3")?;
    mesh.tris.push([v1, v2, v3]);
    Ok(())
}

fn push_component(
    objects: &mut [ObjectDef],
    cur: Option<usize>,
    e: &BytesStart<'_>,
) -> Result<(), String> {
    let Some(ci) = cur else { return Ok(()) };
    let target = attr_u32(e, b"objectid")?;
    let transform = attr_transform(e)?;
    if let Some(target) = target {
        objects[ci].components.push((target, transform));
    }
    Ok(())
}

fn push_item(
    items: &mut Vec<(u32, Affine)>,
    in_build: bool,
    e: &BytesStart<'_>,
) -> Result<(), String> {
    if !in_build {
        return Ok(());
    }
    let target = attr_u32(e, b"objectid")?;
    let transform = attr_transform(e)?;
    if let Some(target) = target {
        items.push((target, transform));
    }
    Ok(())
}

fn parse_model(xml: &[u8]) -> Result<Mesh, String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut objects: Vec<ObjectDef> = Vec::new();
    let mut cur_obj: Option<usize> = None;
    let mut in_vertices = false;
    let mut in_triangles = false;
    let mut in_build = false;
    let mut items: Vec<(u32, Affine)> = Vec::new();

    loop {
        let event = reader
            .read_event_into(&mut buf)
            .map_err(|e| format!("3MF: malformed model XML: {e}"))?;
        match event {
            Event::Start(e) => match e.local_name().as_ref() {
                b"object" => {
                    in_vertices = false;
                    in_triangles = false;
                    let is_model = match attr(&e, b"type")? {
                        None => true,
                        Some(t) => t.trim().eq_ignore_ascii_case("model"),
                    };
                    if is_model {
                        if let Some(id) = attr_u32(&e, b"id")? {
                            if objects.len() >= MAX_OBJECTS {
                                return Err(format!(
                                    "3MF: model has more than {MAX_OBJECTS} objects"
                                ));
                            }
                            objects.push(ObjectDef {
                                id,
                                mesh: None,
                                components: Vec::new(),
                            });
                            cur_obj = Some(objects.len() - 1);
                        } else {
                            cur_obj = None;
                        }
                    } else {
                        // Non-model objects (support, surface, other) carry no printable geometry.
                        cur_obj = None;
                    }
                }
                b"mesh" => {
                    if let Some(ci) = cur_obj {
                        objects[ci].mesh = Some(RawMesh::default());
                    }
                }
                b"vertices" => {
                    in_vertices = matches!(cur_obj, Some(ci) if objects[ci].mesh.is_some());
                }
                b"vertex" => push_vertex(&mut objects, cur_obj, in_vertices, &e)?,
                b"triangles" => {
                    in_triangles = matches!(cur_obj, Some(ci) if objects[ci].mesh.is_some());
                }
                b"triangle" => push_triangle(&mut objects, cur_obj, in_triangles, &e)?,
                b"component" => push_component(&mut objects, cur_obj, &e)?,
                b"build" => in_build = true,
                b"item" => push_item(&mut items, in_build, &e)?,
                _ => {}
            },
            Event::Empty(e) => match e.local_name().as_ref() {
                b"vertex" => push_vertex(&mut objects, cur_obj, in_vertices, &e)?,
                b"triangle" => push_triangle(&mut objects, cur_obj, in_triangles, &e)?,
                b"component" => push_component(&mut objects, cur_obj, &e)?,
                b"item" => push_item(&mut items, in_build, &e)?,
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                b"vertices" => in_vertices = false,
                b"triangles" => in_triangles = false,
                b"object" => {
                    cur_obj = None;
                    in_vertices = false;
                    in_triangles = false;
                }
                b"build" => in_build = false,
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    resolve_objects(&objects, &items)
}

// ── Instantiation ──────────────────────────────────────────────────────────────────

fn resolve_objects(objects: &[ObjectDef], items: &[(u32, Affine)]) -> Result<Mesh, String> {
    let mut by_id: HashMap<u32, usize> = HashMap::new();
    for (i, obj) in objects.iter().enumerate() {
        by_id.entry(obj.id).or_insert(i);
    }
    let mut inst = Instancer {
        objects,
        by_id: &by_id,
        out: Mesh::default(),
        mesh_count: 0,
    };
    let mut stack = Vec::new();

    if items.is_empty() {
        inst.add_roots(&mut stack)?;
    } else {
        for (id, transform) in items {
            if let Some(&ci) = by_id.get(id) {
                // A build item's transform is the outermost placement.
                inst.add_object(ci, *transform, &mut stack, 0)?;
            }
        }
        if inst.out.triangles() == 0 {
            // Build section missing or referencing nothing usable: keep C# leniency.
            inst.add_roots(&mut stack)?;
        }
    }

    let mut mesh = inst.out;
    if mesh.triangles() == 0 {
        return Err("3MF: no valid triangles found".to_string());
    }
    mesh.mesh_count = inst.mesh_count;
    Ok(mesh)
}

struct Instancer<'a> {
    objects: &'a [ObjectDef],
    by_id: &'a HashMap<u32, usize>,
    out: Mesh,
    mesh_count: usize,
}

impl Instancer<'_> {
    /// Fallback for packages without a usable `<build>`: instantiate every top-level
    /// object (one that no other object references as a component) untransformed.
    fn add_roots(&mut self, stack: &mut Vec<usize>) -> Result<(), String> {
        let mut referenced: HashSet<u32> = HashSet::new();
        for obj in self.objects {
            for (target, _) in &obj.components {
                referenced.insert(*target);
            }
        }
        let before = self.mesh_count;
        for (i, obj) in self.objects.iter().enumerate() {
            let has_geometry = obj.mesh.as_ref().is_some_and(|m| !m.tris.is_empty())
                || !obj.components.is_empty();
            if has_geometry && !referenced.contains(&obj.id) {
                self.add_object(i, Affine::IDENTITY, stack, 0)?;
            }
        }
        if self.mesh_count == before {
            // Everything is referenced somehow (or cycles): emit every object once.
            for (i, obj) in self.objects.iter().enumerate() {
                if obj.mesh.is_some() {
                    self.add_object(i, Affine::IDENTITY, stack, 0)?;
                }
            }
        }
        Ok(())
    }

    fn add_object(
        &mut self,
        obj_idx: usize,
        world: Affine,
        stack: &mut Vec<usize>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "3MF: component nesting exceeds depth {MAX_DEPTH}"
            ));
        }
        if stack.contains(&obj_idx) {
            return Err("3MF: cyclic component reference".to_string());
        }
        let objects = self.objects;
        let obj = &objects[obj_idx];

        if let Some(mesh) = &obj.mesh {
            let vcount = mesh.verts.len();
            let in_range = |i: i64| i >= 0 && (i as usize) < vcount;
            let mut emitted = false;
            for t in &mesh.tris {
                if !(in_range(t[0]) && in_range(t[1]) && in_range(t[2])) {
                    continue;
                }
                if self.out.triangles() >= MAX_TRIANGLES {
                    return Err(format!(
                        "3MF: output exceeds the {MAX_TRIANGLES} triangle limit"
                    ));
                }
                let a = world.apply(mesh.verts[t[0] as usize]);
                let b = world.apply(mesh.verts[t[1] as usize]);
                let c = world.apply(mesh.verts[t[2] as usize]);
                self.out.push_triangle(a, b, c);
                emitted = true;
            }
            if emitted {
                self.mesh_count += 1;
            }
        }

        stack.push(obj_idx);
        let mut result = Ok(());
        for (target, local) in &obj.components {
            if let Some(&child) = self.by_id.get(target) {
                // Component transform is applied first, then the parent's world transform.
                let child_world = local.mul(&world);
                if let Err(e) = self.add_object(child, child_world, stack, depth + 1) {
                    result = Err(e);
                    break;
                }
            }
        }
        stack.pop();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;

    fn zip_of(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut zw = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, body) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
        }
        zw.finish().unwrap().into_inner()
    }

    const SIMPLE_MODEL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<model unit="millimeter" xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
  <resources>
    <object id="1" type="model">
      <mesh>
        <vertices>
          <vertex x="0" y="0" z="0"/>
          <vertex x="1" y="0" z="0"/>
          <vertex x="0" y="1" z="0"/>
          <vertex x="0" y="0" z="1"/>
        </vertices>
        <triangles>
          <triangle v1="0" v2="1" v3="2"/>
          <triangle v1="0" v2="1" v3="3"/>
          <triangle v1="0" v2="2" v3="99"/>
        </triangles>
      </mesh>
    </object>
  </resources>
  <build>
    <item objectid="1"/>
  </build>
</model>"#;

    fn mesh_positions(mesh: &Mesh) -> Vec<[f32; 3]> {
        mesh.positions.iter().map(|p| [p[0], p[1], p[2]]).collect()
    }

    fn approx(a: [f32; 3], b: [f32; 3]) -> bool {
        (0..3).all(|k| (a[k] - b[k]).abs() < 1e-4)
    }

    #[test]
    fn parses_simple_model_and_skips_out_of_range_triangle() {
        let bytes = zip_of(&[("3D/3dmodel.model", SIMPLE_MODEL)]);
        let mesh = read(&bytes).unwrap();
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.mesh_count, 1);
        assert_eq!(mesh.positions.len(), 6);
        assert!(approx(mesh.positions[0], [0.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[1], [1.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[2], [0.0, 1.0, 0.0]));
        assert!(approx(mesh.positions[5], [0.0, 0.0, 1.0]));
        let (min, max) = mesh.bounds().unwrap();
        assert!(approx(min, [0.0, 0.0, 0.0]));
        assert!(approx(max, [1.0, 1.0, 1.0]));
    }

    #[test]
    fn finds_model_part_outside_default_path() {
        let bytes = zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("Other/Scene.MODEL", SIMPLE_MODEL),
        ]);
        let mesh = read(&bytes).unwrap();
        assert_eq!(mesh.triangles(), 2);
    }

    #[test]
    fn prefers_3d_3dmodel_over_other_model_parts() {
        let other = r#"<model><resources><object id="7" type="model"><mesh>
            <vertices><vertex x="0" y="0" z="0"/><vertex x="5" y="0" z="0"/><vertex x="0" y="5" z="0"/></vertices>
            <triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources>
            <build><item objectid="7"/></build></model>"#;
        let bytes = zip_of(&[("a.model", other), ("3D/3dmodel.model", SIMPLE_MODEL)]);
        let mesh = read(&bytes).unwrap();
        assert_eq!(mesh.triangles(), 2);
    }

    #[test]
    fn applies_build_item_transform() {
        // Scale (2,3,4) then translate (1,2,3) in the 3MF row-vector encoding.
        let model = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
          <resources>
            <object id="1" type="model"><mesh>
              <vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
              <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
            </mesh></object>
          </resources>
          <build><item objectid="1" transform="2 0 0 0 3 0 0 0 4 1 2 3"/></build>
        </model>"#;
        let mesh = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap();
        let pos = mesh_positions(&mesh);
        assert_eq!(pos.len(), 3);
        assert!(approx(pos[0], [1.0, 2.0, 3.0]));
        assert!(approx(pos[1], [3.0, 2.0, 3.0]));
        assert!(approx(pos[2], [1.0, 5.0, 3.0]));
    }

    #[test]
    fn composes_component_and_build_transforms() {
        // Object 1: unit triangle. Object 2: component of object 1 translated +10 in x.
        // Build: item object 2 translated +5 in y. Result: (10, 5, 0) origin.
        let model = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
          <resources>
            <object id="1" type="model"><mesh>
              <vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
              <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
            </mesh></object>
            <object id="2" type="model">
              <components>
                <component objectid="1" transform="1 0 0 0 1 0 0 0 1 10 0 0"/>
              </components>
            </object>
          </resources>
          <build><item objectid="2" transform="1 0 0 0 1 0 0 0 1 0 5 0"/></build>
        </model>"#;
        let mesh = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap();
        let pos = mesh_positions(&mesh);
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(pos[0], [10.0, 5.0, 0.0]));
        assert!(approx(pos[1], [11.0, 5.0, 0.0]));
        assert!(approx(pos[2], [10.0, 6.0, 0.0]));
    }

    #[test]
    fn component_rotation_matches_3mf_row_vector_semantics() {
        // 90 degrees about Z: columns (1,0,0)->(0,1,0), (0,1,0)->(-1,0,0).
        let model = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
          <resources>
            <object id="1"><mesh>
              <vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
              <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
            </mesh></object>
            <object id="2">
              <components><component objectid="1" transform="0 1 0 -1 0 0 0 0 1 0 0 0"/></components>
            </object>
          </resources>
          <build><item objectid="2"/></build>
        </model>"#;
        let mesh = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap();
        let pos = mesh_positions(&mesh);
        assert!(approx(pos[0], [0.0, 0.0, 0.0]));
        assert!(approx(pos[1], [0.0, 1.0, 0.0]));
        assert!(approx(pos[2], [-1.0, 0.0, 0.0]));
    }

    #[test]
    fn instantiates_multiple_build_items() {
        let model = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
          <resources>
            <object id="1" type="model"><mesh>
              <vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
              <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
            </mesh></object>
          </resources>
          <build>
            <item objectid="1"/>
            <item objectid="1" transform="1 0 0 0 1 0 0 0 1 0 0 10"/>
          </build>
        </model>"#;
        let mesh = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap();
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.mesh_count, 2);
        let (min, max) = mesh.bounds().unwrap();
        assert!(approx(min, [0.0, 0.0, 0.0]));
        assert!(approx(max, [1.0, 1.0, 10.0]));
    }

    #[test]
    fn skips_non_model_objects() {
        let model = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
          <resources>
            <object id="1" type="support"><mesh>
              <vertices><vertex x="0" y="0" z="0"/><vertex x="9" y="0" z="0"/><vertex x="0" y="9" z="0"/></vertices>
              <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
            </mesh></object>
            <object id="2" type="model"><mesh>
              <vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
              <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
            </mesh></object>
          </resources>
          <build><item objectid="2"/></build>
        </model>"#;
        let mesh = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap();
        assert_eq!(mesh.triangles(), 1);
        let (_, max) = mesh.bounds().unwrap();
        assert!(approx(max, [1.0, 1.0, 0.0]));
    }

    #[test]
    fn falls_back_to_objects_without_build_section() {
        let model = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
          <resources>
            <object id="1" type="model"><mesh>
              <vertices><vertex x="0" y="0" z="0"/><vertex x="2" y="0" z="0"/><vertex x="0" y="2" z="0"/></vertices>
              <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
            </mesh></object>
          </resources>
        </model>"#;
        let mesh = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap();
        assert_eq!(mesh.triangles(), 1);
        let (_, max) = mesh.bounds().unwrap();
        assert!(approx(max, [2.0, 2.0, 0.0]));
    }

    #[test]
    fn handles_namespaced_and_prefixed_elements_and_comments() {
        let model = r#"<?xml version="1.0"?>
<m:model xmlns:m="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
  <!-- comment -->
  <m:resources>
    <m:object id="1" type="model">
      <m:mesh>
        <m:vertices><m:vertex x="1" y="2" z="3"/><m:vertex x="4" y="5" z="6"/><m:vertex x="7" y="8" z="9"/></m:vertices>
        <m:triangles><m:triangle v1="0" v2="1" v3="2"/></m:triangles>
      </m:mesh>
    </m:object>
  </m:resources>
  <m:build><m:item objectid="1"/></m:build>
</m:model>"#;
        let mesh = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(mesh.positions[0], [1.0, 2.0, 3.0]));
        assert!(approx(mesh.positions[2], [7.0, 8.0, 9.0]));
    }

    #[test]
    fn rejects_non_zip_input() {
        let err = read(b"this is definitely not a zip archive").unwrap_err();
        assert!(err.contains("zip"), "{err}");
    }

    #[test]
    fn rejects_archive_without_model_part() {
        let bytes = zip_of(&[("readme.txt", "no model here")]);
        let err = read(&bytes).unwrap_err();
        assert!(err.contains(".model"), "{err}");
    }

    #[test]
    fn rejects_truncated_model_xml() {
        let bytes = zip_of(&[(
            "3D/3dmodel.model",
            "<model><resources><object id=\"1\" type=\"model\"><mesh><vertices>",
        )]);
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn rejects_model_without_triangles() {
        let bytes = zip_of(&[("3D/3dmodel.model", "<model><resources/></model>")]);
        let err = read(&bytes).unwrap_err();
        assert!(err.contains("no valid triangles"), "{err}");
    }

    #[test]
    fn rejects_bad_numbers_and_transforms() {
        let bad_vertex = r#"<model><resources><object id="1" type="model"><mesh>
            <vertices><vertex x="oops" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
            <triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources>
            <build><item objectid="1"/></build></model>"#;
        assert!(read(&zip_of(&[("3D/3dmodel.model", bad_vertex)])).is_err());

        let bad_transform = SIMPLE_MODEL.replace(
            "<item objectid=\"1\"/>",
            "<item objectid=\"1\" transform=\"1 0 0 0 1 0 0 0 1 0 0\"/>",
        );
        let err = read(&zip_of(&[("3D/3dmodel.model", &bad_transform)])).unwrap_err();
        assert!(err.contains("transform"), "{err}");

        let bad_triangle_index = SIMPLE_MODEL.replace("v3=\"2\"", "v3=\"x\"");
        assert!(read(&zip_of(&[("3D/3dmodel.model", &bad_triangle_index)])).is_err());
    }

    #[test]
    fn rejects_cyclic_components() {
        let model = r#"<model><resources>
            <object id="1"><components><component objectid="2"/></components></object>
            <object id="2"><components><component objectid="1"/></components></object>
          </resources><build><item objectid="1"/></build></model>"#;
        let err = read(&zip_of(&[("3D/3dmodel.model", model)])).unwrap_err();
        assert!(err.contains("cyclic"), "{err}");
    }

    #[test]
    fn rejects_archives_with_too_many_entries() {
        let mut zw = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..=MAX_ZIP_ENTRIES {
            zw.start_file(format!("f{i}.bin"), opts).unwrap();
            zw.write_all(b"x").unwrap();
        }
        zw.start_file("3D/3dmodel.model", opts).unwrap();
        zw.write_all(SIMPLE_MODEL.as_bytes()).unwrap();
        let bytes = zw.finish().unwrap().into_inner();
        let err = read(&bytes).unwrap_err();
        assert!(err.contains("entry limit"), "{err}");
    }
}
