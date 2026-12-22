use flip_lib::core::policy::{
    EngineCapabilities, MAX_CONTAINER_ENTRIES, MAX_CONTAINER_EXPANDED_BYTES,
};
use flip_lib::core::preferences::AppPreferences;
use flip_lib::engines::create_new::{
    built_in_kinds, create_new_item, ensure_templates_dir_initialized, scan_user_templates,
};
use flip_lib::engines::media;
use flip_lib::engines::{
    bridge, convert_files, convert_files_with_options, detect_tools, resolve_target_dir,
    validate_output, validate_output_with_mode, EngineError,
};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, GenericImageView, ImageBuffer, ImageFormat, Rgba};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).expect("read file for sha256");
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    format!("{:x}", hasher.finalize())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn make_transparent_test_png(path: &Path) {
    let mut img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::new(80, 60);
    for y in 0..60 {
        for x in 0..80 {
            if (20..60).contains(&x) && (10..40).contains(&y) {
                img.put_pixel(x, y, Rgba([220, 25, 25, 255]));
            } else {
                img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
        }
    }
    img.save_with_format(path, ImageFormat::Png)
        .expect("save test png");
}

fn heic_encode_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        let Ok(out) = Command::new("heif-enc").arg("--list-encoders").output() else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut in_heic = false;
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("HEIC encoders:") {
                in_heic = true;
                continue;
            }
            if in_heic {
                if trimmed.ends_with(':') {
                    break;
                }
                if trimmed.starts_with("- ") {
                    return true;
                }
            }
        }
        false
    }
}

fn svg_rasterizer_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        for tool in ["rsvg-convert", "inkscape", "resvg"] {
            if Command::new("which")
                .arg(tool)
                .status()
                .is_ok_and(|s| s.success())
            {
                return true;
            }
        }
        if let Ok(dir) = tempdir() {
            let svg = dir.path().join("probe.svg");
            let png = dir.path().join("probe.png");
            if fs::write(
                &svg,
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="red"/></svg>"#,
            )
            .is_ok()
                && Command::new("convert")
                    .args([svg.to_str().unwrap(), png.to_str().unwrap()])
                    .status()
                    .is_ok_and(|s| s.success())
                && png.is_file()
            {
                return true;
            }
        }
        false
    }
}

/// True when the `convert-doc` edge from an HTML intermediate to DOCX/RTF
/// (via LibreOffice `soffice`, or pandoc) is available on this host. On macOS
/// the native bridge handles it; on Linux LibreOffice refuses the HTML->DOCX
/// and HTML->RTF export filters, so those edges need pandoc.
fn html_doc_writer_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        Command::new("which")
            .arg("pandoc")
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// True when `bridge::convert_doc(.., "PDF", ..)` for a DOCX input can succeed
/// on this host: macOS native bridge always can; on Linux it needs LibreOffice
/// (`soffice`/`libreoffice` in the bridge's search prefixes or PATH) or pandoc.
fn docx_to_pdf_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        for tool in ["soffice", "libreoffice", "pandoc"] {
            for prefix in ["/usr/local/bin", "/usr/bin", "/bin", "/snap/bin"] {
                if Path::new(prefix).join(tool).is_file() {
                    // DOCX->PDF via soffice needs a working headless profile;
                    // a bare binary is not enough on every distro, so also
                    // require the binary to answer `--version`.
                    let ok = Command::new(Path::new(prefix).join(tool))
                        .arg("--version")
                        .output()
                        .is_ok_and(|o| o.status.success());
                    if ok {
                        return true;
                    }
                }
            }
            if Command::new("which")
                .arg(tool)
                .status()
                .is_ok_and(|s| s.success())
            {
                let ok = Command::new(tool)
                    .arg("--version")
                    .output()
                    .is_ok_and(|o| o.status.success());
                if ok {
                    return true;
                }
            }
        }
        false
    }
}

fn build_single_page_pdf_bytes(
    media_box: &str,
    crop_box: Option<&str>,
    rotate: Option<i32>,
    font_name: &str,
    content_stream: &[u8],
) -> Vec<u8> {
    let mut page_dict = format!("/Type /Page /Parent 2 0 R /MediaBox {media_box}");
    if let Some(cb) = crop_box {
        page_dict.push_str(&format!(" /CropBox {cb}"));
    }
    if let Some(rot) = rotate {
        page_dict.push_str(&format!(" /Rotate {rot}"));
    }
    page_dict.push_str(" /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R");

    let mut obj5 = format!("5 0 obj << /Length {} >> stream\n", content_stream.len()).into_bytes();
    obj5.extend_from_slice(content_stream);
    if !content_stream.ends_with(b"\n") {
        obj5.push(b'\n');
    }
    obj5.extend_from_slice(b"endstream endobj\n");

    let objs: Vec<Vec<u8>> = vec![
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
        format!("3 0 obj << {page_dict} >> endobj\n").into_bytes(),
        format!("4 0 obj << /Type /Font /Subtype /Type1 /BaseFont /{font_name} >> endobj\n")
            .into_bytes(),
        obj5,
    ];

    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0usize];
    for obj in objs {
        offsets.push(out.len());
        out.extend_from_slice(&obj);
    }
    let xref_off = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for off in &offsets[1..] {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer << /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    out
}

#[test]
fn image_matrix_exif_alpha_collisions_and_combine_pdf() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let has_heic = heic_encode_available();

    let png = dir.path().join("immagine è.png");
    let jpg = dir.path().join("sorgente.jpg");
    let webp = dir.path().join("sorgente.webp");
    make_transparent_test_png(&png);
    make_transparent_test_png(&webp);
    image::open(&png)
        .unwrap()
        .to_rgb8()
        .save_with_format(&jpg, ImageFormat::Jpeg)
        .unwrap();

    // Existing file with direct stem name must NEVER be overwritten
    let collision = dir.path().join("immagine è.jpg");
    fs::write(&collision, b"DO NOT OVERWRITE").unwrap();
    let collision_hash = sha256_file(&collision);

    let mut hashes: HashMap<PathBuf, String> = HashMap::new();
    hashes.insert(png.clone(), sha256_file(&png));
    hashes.insert(jpg.clone(), sha256_file(&jpg));
    hashes.insert(webp.clone(), sha256_file(&webp));

    let mut formats: Vec<String> = ["JPG", "PDF", "WEBP", "BMP", "TIFF", "GIF"]
        .into_iter()
        .map(String::from)
        .collect();
    if has_heic {
        formats.push("HEIC".to_string());
    }

    let res = convert_files(std::slice::from_ref(&png), &formats, &prefs, &cancel, None).unwrap();
    for r in &res {
        assert!(r.error.is_none(), "error for {}: {:?}", r.format, r.error);
        assert!(!r.outputs.is_empty());
    }
    if !has_heic {
        let heic_res = convert_files(
            std::slice::from_ref(&png),
            &["HEIC".into()],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        assert!(heic_res[0].error.is_some());
        assert!(!dir.path().join("immagine è.heic").exists());
    }

    // Verify collision preserved & output got ` 2.jpg`
    assert_eq!(sha256_file(&collision), collision_hash);
    let jpg_out = PathBuf::from(&res.iter().find(|r| r.format == "JPG").unwrap().outputs[0]);
    assert_eq!(jpg_out.file_name().unwrap().to_str().unwrap(), "immagine è 2.jpg");
    let jpg_bytes = fs::read(&jpg_out).unwrap();
    assert_eq!(&jpg_bytes[0..2], &[0xFF, 0xD8], "valid JPEG signature");

    let decoded = image::open(&jpg_out).unwrap();
    assert_eq!(decoded.dimensions(), (80, 60));
    let corner = decoded.get_pixel(0, 0);
    assert!(
        corner[0] > 245 && corner[1] > 245 && corner[2] > 245,
        "transparent alpha must flatten onto white, got {:?}",
        corner
    );

    // WebP -> PNG, JPG (and HEIC when encoder plugin is present)
    let mut webp_targets = vec!["PNG".to_string(), "JPG".to_string()];
    if has_heic {
        webp_targets.push("HEIC".to_string());
    }
    let webp_res = convert_files(
        std::slice::from_ref(&webp),
        &webp_targets,
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(webp_res.iter().all(|r| r.error.is_none()));

    // EXIF orientation 6 (80x60 rotated -> 60x80 upright)
    let jpg_raw = fs::read(&jpg).unwrap();
    let exif_app1: [u8; 36] = [
        255, 225, 0, 34, 69, 120, 105, 102, 0, 0, 73, 73, 42, 0, 8, 0, 0, 0, 1, 0, 18, 1, 3, 0,
        1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
    ];
    let rotated = dir.path().join("orientation-6.jpg");
    let mut rot_bytes = Vec::with_capacity(jpg_raw.len() + exif_app1.len());
    rot_bytes.extend_from_slice(&jpg_raw[..2]);
    rot_bytes.extend_from_slice(&exif_app1);
    rot_bytes.extend_from_slice(&jpg_raw[2..]);
    fs::write(&rotated, rot_bytes).unwrap();
    hashes.insert(rotated.clone(), sha256_file(&rotated));

    let rot_res = convert_files(std::slice::from_ref(&rotated), &["PNG".into()], &prefs, &cancel, None).unwrap();
    assert!(rot_res[0].error.is_none());
    let rot_png = PathBuf::from(&rot_res[0].outputs[0]);
    let oriented = image::open(&rot_png).unwrap();
    assert_eq!(oriented.dimensions(), (60, 80), "EXIF orientation 6 must swap dimensions");

    // Combine multiple images into one multi-page PDF
    let combined = convert_files(
        &[png.clone(), jpg.clone()],
        &["COMBINE_PDF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(combined[0].error.is_none());
    let comb_pdf = PathBuf::from(&combined[0].outputs[0]);
    assert!(fs::read(&comb_pdf).unwrap().starts_with(b"%PDF-"));

    // Corrupt image rejected cleanly
    let corrupt = dir.path().join("corrupt.png");
    fs::write(&corrupt, b"not pixel bytes").unwrap();
    let bad = convert_files(&[corrupt], &["JPG".into()], &prefs, &cancel, None).unwrap();
    assert!(bad[0].error.is_some());
    assert!(bad[0].outputs.is_empty());

    // Original hashes unchanged and zero leftover .flip-job-* directories
    for (p, h) in hashes {
        assert_eq!(sha256_file(&p), h, "source mutated: {}", p.display());
    }
    for entry in fs::read_dir(dir.path()).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".flip-job-"), "residual job dir: {name}");
    }
}

#[test]
fn structured_data_full_matrix_json_yaml_toml_xml_csv_html_md_pdf() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    let json_path = dir.path().join("users.json");
    let json_content = r#"[
      {"name":"Marco","city":"Milano","active":true,"meta":{"role":"admin"}},
      {"name":"Giulia","city":"Roma","active":false,"meta":{"role":"editor"}}
    ]"#;
    fs::write(&json_path, json_content).unwrap();
    let json_hash = sha256_file(&json_path);

    let targets: Vec<String> = ["YAML", "TOML", "XML", "CSV", "TXT", "MD", "HTML", "PDF"]
        .into_iter()
        .map(String::from)
        .collect();
    let res = convert_files(std::slice::from_ref(&json_path), &targets, &prefs, &cancel, None).unwrap();
    for r in &res {
        assert!(r.error.is_none(), "data {} failed: {:?}", r.format, r.error);
        assert_eq!(r.outputs.len(), 1);
    }

    // CSV must flatten nested `meta.role`
    let csv_out = PathBuf::from(&res.iter().find(|r| r.format == "CSV").unwrap().outputs[0]);
    let csv_text = fs::read_to_string(&csv_out).unwrap();
    assert!(csv_text.contains("meta.role"), "expected dotted key flattening: {csv_text}");
    assert!(csv_text.contains("Milano") && csv_text.contains("Giulia"));

    // CSV -> JSON roundtrip
    let csv_to_json = convert_files(std::slice::from_ref(&csv_out), &["JSON".into()], &prefs, &cancel, None).unwrap();
    assert!(csv_to_json[0].error.is_none());
    let round_json = fs::read_to_string(&csv_to_json[0].outputs[0]).unwrap();
    assert!(round_json.contains("Milano") && round_json.contains("Giulia"));

    // YAML -> TOML -> JSON roundtrip
    let yaml_out = PathBuf::from(&res.iter().find(|r| r.format == "YAML").unwrap().outputs[0]);
    let yaml_to_toml = convert_files(&[yaml_out], &["TOML".into()], &prefs, &cancel, None).unwrap();
    assert!(yaml_to_toml[0].error.is_none(), "yaml->toml: {:?}", yaml_to_toml[0].error);
    let toml_out = PathBuf::from(&yaml_to_toml[0].outputs[0]);
    let toml_to_json = convert_files(&[toml_out], &["JSON".into()], &prefs, &cancel, None).unwrap();
    assert!(toml_to_json[0].error.is_none());
    let from_toml = fs::read_to_string(&toml_to_json[0].outputs[0]).unwrap();
    assert!(from_toml.contains("Marco") && from_toml.contains("Roma"));

    // XML -> JSON
    let xml_out = PathBuf::from(&res.iter().find(|r| r.format == "XML").unwrap().outputs[0]);
    let xml_to_json = convert_files(&[xml_out], &["JSON".into()], &prefs, &cancel, None).unwrap();
    assert!(xml_to_json[0].error.is_none());
    assert!(fs::read_to_string(&xml_to_json[0].outputs[0])
        .unwrap()
        .contains("Marco"));

    assert_eq!(sha256_file(&json_path), json_hash);
}

#[test]
fn documents_and_pdf_multipage_ocr_merge_and_container_bomb() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // 182-line UTF-8 Italian text document
    let txt = dir.path().join("testo italiano.txt");
    let mut txt_body = String::from("Flip verifica testo: caffè, città, perché.\nOriginale da conservare.\n");
    for i in 1..=180 {
        txt_body.push_str(&format!("Riga {i} del documento locale.\n"));
    }
    fs::write(&txt, &txt_body).unwrap();
    let txt_hash = sha256_file(&txt);

    let doc_targets: Vec<String> = [
        "PDF", "DOCX", "MD", "HTML", "RTF", "ODT", "EPUB", "FB2", "RST", "PNG", "JPG", "WEBP",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let doc_res = convert_files(std::slice::from_ref(&txt), &doc_targets, &prefs, &cancel, None).unwrap();
    for r in &doc_res {
        assert!(r.error.is_none(), "doc {} failed: {:?}", r.format, r.error);
        assert!(!r.outputs.is_empty());
    }

    // Multi-page PDF -> PNG / WEBP / TXT / DOCX
    let pdf_path = PathBuf::from(&doc_res.iter().find(|r| r.format == "PDF").unwrap().outputs[0]);
    let png_pages = &doc_res.iter().find(|r| r.format == "PNG").unwrap().outputs;
    assert!(png_pages.len() >= 3, "expected >=3 A4 pages, got {}", png_pages.len());
    assert!(png_pages[0].contains("-p001.png"));

    let mut pdf_targets = vec![
        "PNG".into(),
        "JPG".into(),
        "WEBP".into(),
        "TXT".into(),
        "MD".into(),
        "HTML".into(),
    ];
    if heic_encode_available() {
        pdf_targets.push("HEIC".into());
    }
    // PDF -> DOCX routes through an HTML intermediate: on Linux without pandoc
    // LibreOffice has no HTML->DOCX export filter, so gate that single edge.
    if html_doc_writer_available() {
        pdf_targets.insert(4, "DOCX".into());
    }
    let pdf_res = convert_files(
        std::slice::from_ref(&pdf_path),
        &pdf_targets,
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    for r in &pdf_res {
        assert!(r.error.is_none(), "pdf -> {} failed: {:?}", r.format, r.error);
    }
    let extracted = fs::read_to_string(&pdf_res.iter().find(|r| r.format == "TXT").unwrap().outputs[0]).unwrap();
    assert!(extracted.contains("caffè") && extracted.contains("Riga 180"));

    // DOCX / RTF / ODT roundtrips -> TXT preserve UTF-8 text
    for fmt in ["DOCX", "RTF", "ODT", "HTML"] {
        let p = PathBuf::from(&doc_res.iter().find(|r| r.format == fmt).unwrap().outputs[0]);
        let rt = convert_files(&[p], &["TXT".into()], &prefs, &cancel, None).unwrap();
        assert!(rt[0].error.is_none(), "{fmt} -> TXT failed: {:?}", rt[0].error);
        let rt_text = fs::read_to_string(&rt[0].outputs[0]).unwrap();
        assert!(rt_text.contains("caffè"), "{fmt} roundtrip lost caffè");
    }

    // Markdown -> DOCX -> MD roundtrip
    let md_path = dir.path().join("sample.md");
    fs::write(&md_path, "# Title Flip\n\nBold **caffè** text.\n\n- One\n- Two\n").unwrap();
    let mut md_targets: Vec<String> = vec!["PDF".into(), "HTML".into()];
    if html_doc_writer_available() {
        md_targets.insert(0, "DOCX".into());
    }
    let md_to_docx = convert_files(&[md_path], &md_targets, &prefs, &cancel, None).unwrap();
    assert!(md_to_docx.iter().all(|r| r.error.is_none()));
    if html_doc_writer_available() {
        let docx_out = PathBuf::from(&md_to_docx.iter().find(|r| r.format == "DOCX").unwrap().outputs[0]);
        let docx_to_md = convert_files(&[docx_out], &["MD".into()], &prefs, &cancel, None).unwrap();
        assert!(docx_to_md[0].error.is_none());
        let md_back = fs::read_to_string(&docx_to_md[0].outputs[0]).unwrap();
        assert!(md_back.contains("Title Flip") && md_back.contains("caffè"));
    }

    // Scanned PDF with real text (flip-cover.png -> PDF -> TXT via Vision OCR)
    let cover_png = repo_root().join("docs/assets/flip-cover.png");
    let scanned_text_pdf = dir.path().join("scanned-text.pdf");
    bridge::convert_pdf_from_images(&scanned_text_pdf, &[cover_png], None).unwrap();
    let ocr_pdf_res = convert_files(std::slice::from_ref(&scanned_text_pdf), &["TXT".into()], &prefs, &cancel, None).unwrap();
    assert!(ocr_pdf_res[0].error.is_none(), "OCR PDF failed: {:?}", ocr_pdf_res[0].error);
    let ocr_text = fs::read_to_string(&ocr_pdf_res[0].outputs[0]).unwrap();
    #[cfg(target_os = "macos")]
    assert!(ocr_text.contains("FLIP"), "OCR PDF missed FLIP: {ocr_text}");
    #[cfg(not(target_os = "macos"))]
    assert!(
        ocr_text.contains("Convert files"),
        "OCR PDF missed cover text (tesseract reads the tagline, not the stylized wordmark): {ocr_text}"
    );

    // Blank shape PDF (no text anywhere) -> TXT rejects with OCR error rather than empty file
    let blank_img = dir.path().join("shape.png");
    make_transparent_test_png(&blank_img);
    let blank_pdf = dir.path().join("shape.pdf");
    bridge::convert_pdf_from_images(&blank_pdf, &[blank_img], None).unwrap();
    let blank_res = convert_files(std::slice::from_ref(&blank_pdf), &["TXT".into()], &prefs, &cancel, None).unwrap();
    assert!(blank_res[0].error.as_deref().unwrap_or("").contains("OCR"));

    // Merge PDFs
    let merged = convert_files(&[pdf_path, scanned_text_pdf], &["MERGE_PDF".into()], &prefs, &cancel, None).unwrap();
    assert!(merged[0].error.is_none());

    // Container bomb (> 256 MiB) rejected before conversion
    let bomb = dir.path().join("bomb.docx");
    {
        let file = File::create(&bomb).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("word/document.xml", opts).unwrap();
        let zeros = vec![0u8; 1024 * 1024];
        for _ in 0..257 {
            zip.write_all(&zeros).unwrap();
        }
        zip.finish().unwrap();
    }
    let bomb_res = convert_files(&[bomb], &["TXT".into()], &prefs, &cancel, None).unwrap();
    assert!(bomb_res[0].error.as_deref().unwrap_or("").contains("256 MiB"));
    assert!(bomb_res[0].outputs.is_empty());

    assert_eq!(sha256_file(&txt), txt_hash);
}

#[test]
fn media_native_and_ffmpeg_conversions_and_cancellation() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let tools = detect_tools(Some(&prefs));

    let tick_wav = dir.path().join("tone.wav");
    fs::copy(repo_root().join("src-tauri/resources/flip-tick.wav"), &tick_wav).unwrap();

    // Native macOS audio conversion (simulating ffmpeg = None)
    #[cfg(target_os = "macos")]
    {
        let mut native_tools = tools.clone();
        native_tools.ffmpeg = None;
        let native_m4a = dir.path().join("native.m4a");
        media::convert(&tick_wav, "M4A", &native_m4a, &native_tools, &cancel, &|_| {}).unwrap();
        assert!(fs::metadata(&native_m4a).unwrap().len() > 0);
        let native_aiff = dir.path().join("native.aiff");
        media::convert(&tick_wav, "AIFF", &native_aiff, &native_tools, &cancel, &|_| {}).unwrap();
        assert!(fs::metadata(&native_aiff).unwrap().len() > 0);
    }

    // Full FFmpeg pipeline when ffmpeg is installed
    if let Some(ref ffmpeg) = tools.ffmpeg {
        let res = convert_files(
            std::slice::from_ref(&tick_wav),
            &[
                "MP3".into(),
                "FLAC".into(),
                "OGG".into(),
                "OPUS".into(),
                "M4A".into(),
                "AAC".into(),
                "ALAC".into(),
                "CAF".into(),
            ],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        for r in &res {
            assert!(r.error.is_none(), "audio {} failed: {:?}", r.format, r.error);
        }

        let mp3_out = PathBuf::from(&res.iter().find(|r| r.format == "MP3").unwrap().outputs[0]);
        let mp3_to_wav = convert_files(&[mp3_out], &["WAV".into()], &prefs, &cancel, None).unwrap();
        assert!(mp3_to_wav[0].error.is_none());
        let wav_hdr = fs::read(&mp3_to_wav[0].outputs[0]).unwrap();
        assert_eq!(&wav_hdr[0..4], b"RIFF");
        assert_eq!(&wav_hdr[8..12], b"WAVE");

        // Synthetic 1s MP4 -> MOV, M4A, GIF
        let mp4 = dir.path().join("clip.mp4");
        let gen = Command::new(ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:d=1",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-shortest",
                mp4.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(gen.status.success(), "ffmpeg fixture gen failed");

        // Native AVFoundation video conversions (simulating ffmpeg = None)
        #[cfg(target_os = "macos")]
        {
            let mut native_tools = tools.clone();
            native_tools.ffmpeg = None;
            let native_mov = dir.path().join("native.mov");
            media::convert(&mp4, "MOV", &native_mov, &native_tools, &cancel, &|_| {}).unwrap();
            assert!(fs::metadata(&native_mov).unwrap().len() > 0);
            let native_vm4a = dir.path().join("native_v.m4a");
            media::convert(&mp4, "M4A", &native_vm4a, &native_tools, &cancel, &|_| {}).unwrap();
            assert!(fs::metadata(&native_vm4a).unwrap().len() > 0);
        }

        let vres = convert_files(
            std::slice::from_ref(&mp4),
            &["MOV".into(), "M4V".into(), "M4A".into(), "WAV".into(), "MKV".into(), "WEBM".into(), "AVI".into(), "GIF".into()],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        for r in &vres {
            assert!(r.error.is_none(), "video {} failed: {:?}", r.format, r.error);
        }
        let gif_bytes = fs::read(&vres.iter().find(|r| r.format == "GIF").unwrap().outputs[0]).unwrap();
        assert!(gif_bytes.starts_with(b"GIF8"), "valid GIF signature");
    }

    // Cancellation respected immediately before starting
    let cancelled = Arc::new(AtomicBool::new(true));
    let cres = convert_files(&[tick_wav], &["M4A".into()], &prefs, &cancelled, None);
    assert!(matches!(cres, Err(EngineError::Cancelled)));
}
/// Wave 1 (max coverage): new FFmpeg containers for audio/video plus subtitle
/// conversion (SRT/VTT/ASS). Every format listed here must be offered by
/// policy, accepted by the input gate, and actually convert with the local
/// ffmpeg when one is installed.
#[test]
fn ffmpeg_wave1_new_containers_and_subtitles_convert() {
    use flip_lib::core::policy::{family_for_ext, is_media_ext, outputs, EngineCapabilities};

    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let tools = detect_tools(Some(&prefs));
    let all = EngineCapabilities::all();

    let tick_wav = dir.path().join("tone.wav");
    fs::copy(repo_root().join("src-tauri/resources/flip-tick.wav"), &tick_wav).unwrap();

    let Some(ffmpeg) = tools.ffmpeg.clone() else {
        // ffmpeg is absent: the new extensions must still be recognised and,
        // without ffmpeg, media policy must stay empty (ZIP-only via outputs).
        for ext in ["ac3", "ape", "3gp", "ts", "flv", "srt"] {
            assert!(
                family_for_ext(ext).is_some(),
                ".{ext} must be recognised even without ffmpeg"
            );
            let outs = outputs(&[dir.path().join(format!("probe.{ext}"))], &EngineCapabilities::native_only());
            assert!(outs.iter().all(|o| o == "ZIP"), ".{ext} without ffmpeg must offer only ZIP, got {outs:?}");
        }
        return;
    };

    // 1s synthetic clip (video + audio), same fixture style as above.
    let mp4 = dir.path().join("clip.mp4");
    let gen = Command::new(&ffmpeg)
        .args([
            "-y", "-f", "lavfi", "-i", "color=c=green:s=320x240:d=1",
            "-f", "lavfi", "-i", "sine=f=440:d=1",
            "-c:v", "libx264", "-c:a", "aac", "-shortest",
            mp4.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(gen.status.success(), "ffmpeg fixture gen failed");

    // New audio/video targets from an mp4 source.
    let video_targets = [
        "3GP", "TS", "M2TS", "FLV", "F4V", "ASF", "WMV", "VOB", "RM", "OGV", "AC3", "EAC3", "WV", "MP2", "AU", "VOC", "MKA",
    ];
    let vres = convert_files(
        std::slice::from_ref(&mp4),
        &video_targets.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        &prefs, &cancel, None,
    ).unwrap();
    for r in &vres {
        assert!(r.error.is_none(), "mp4 -> {} failed: {:?}", r.format, r.error);
        assert!(!r.outputs.is_empty(), "mp4 -> {} produced no output", r.format);
        let bytes = fs::read(&r.outputs[0]).unwrap();
        assert!(!bytes.is_empty(), "mp4 -> {} output is empty", r.format);
    }

    // New audio targets from a wav source.
    let audio_targets = ["AC3", "EAC3", "WV", "MP2", "AU", "VOC", "MKA"];
    let ares = convert_files(
        std::slice::from_ref(&tick_wav),
        &audio_targets.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        &prefs, &cancel, None,
    ).unwrap();
    for r in &ares {
        assert!(r.error.is_none(), "wav -> {} failed: {:?}", r.format, r.error);
    }

    // MKA is Matroska *audio*: the video stream of the source must be dropped.
    if let Some(ffprobe) = tools.ffprobe.clone() {
        let mka = &vres.iter().find(|r| r.format == "MKA").unwrap().outputs[0];
        let probe = Command::new(&ffprobe)
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0", mka.as_str()])
            .output()
            .unwrap();
        let kinds = String::from_utf8_lossy(&probe.stdout).to_string();
        assert!(kinds.contains("audio") && !kinds.contains("video"), "MKA must be audio only, got {kinds:?}");
    }

    // Subtitle extraction from a video: an MKV with a subtitle track gives SRT;
    // a video with no subtitle track fails with a clear message and no file.
    let srt_track = dir.path().join("track.srt");
    fs::write(&srt_track, "1\n00:00:00,000 --> 00:00:01,000\nEmbedded cue\n").unwrap();
    let mkv = dir.path().join("withsubs.mkv");
    let mux = Command::new(&ffmpeg)
        .args(["-y", "-i", mp4.to_str().unwrap(), "-i", srt_track.to_str().unwrap(),
               "-map", "0", "-map", "1", "-c", "copy", "-c:s", "srt", mkv.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(mux.status.success(), "mkv fixture with subtitles failed");
    let ext_res = convert_files(std::slice::from_ref(&mkv), &["SRT".into()], &prefs, &cancel, None).unwrap();
    assert!(ext_res[0].error.is_none(), "mkv -> SRT failed: {:?}", ext_res[0].error);
    let extracted = fs::read_to_string(&ext_res[0].outputs[0]).unwrap();
    assert!(extracted.contains("Embedded cue"), "extracted SRT lost its cue: {extracted:?}");
    let no_subs = convert_files(std::slice::from_ref(&mp4), &["SRT".into()], &prefs, &cancel, None).unwrap();
    let msg = no_subs[0].error.clone().unwrap_or_default();
    assert!(msg.contains("no subtitle track"), "mp4 without subtitles must say so, got {msg:?}");
    assert!(no_subs[0].outputs.is_empty(), "no SRT file may be written for a video without subtitles");

    // Round-trip: the new AC3 output must be accepted back as audio input.
    let ac3_path = PathBuf::from(&ares.iter().find(|r| r.format == "AC3").unwrap().outputs[0]);
    assert!(is_media_ext("ac3"));
    let ac3_to_wav = convert_files(std::slice::from_ref(&ac3_path), &["WAV".into()], &prefs, &cancel, None).unwrap();
    assert!(ac3_to_wav[0].error.is_none(), "ac3 -> WAV failed: {:?}", ac3_to_wav[0].error);

    // DTS / APE / AMR / MP2 are recognised inputs. DTS can now be written when the local
    // ffmpeg ships the `dca` encoder; when it does not, it must error cleanly instead of
    // producing garbage.
    for ext in ["dts", "ape", "amr", "mp2"] {
        assert!(family_for_ext(ext).is_some(), ".{ext} must be recognised");
        let outs = outputs(&[dir.path().join(format!("probe.{ext}"))], &all);
        assert!(outs.contains(&"MP3".to_string()), ".{ext} with ffmpeg must offer MP3, got {outs:?}");
    }
    let has_dca = String::from_utf8_lossy(
        &Command::new(&ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .output()
            .unwrap()
            .stdout,
    )
    .lines()
    .any(|l| l.split_whitespace().nth(1) == Some("dca"));
    let dts_out = dir.path().join("probe_out.dts");
    let dts_result = media::convert(&tick_wav, "DTS", &dts_out, &tools, &cancel, &|_| {});
    if has_dca {
        assert!(
            dts_result.is_ok(),
            "writing DTS with a dca encoder must succeed: {:?}",
            dts_result.err()
        );
        assert!(dts_out.exists(), "DTS output was not written");
    } else {
        assert!(dts_result.is_err(), "writing DTS without a DTS encoder must fail cleanly");
    }

    // Subtitles: srt -> vtt/ass, vtt -> srt, ass -> srt.
    let srt_in = dir.path().join("subs.srt");
    fs::write(&srt_in, "1\n00:00:00,000 --> 00:00:01,000\nHello FLIP\n\n2\n00:00:01,000 --> 00:00:02,000\nSecond line\n").unwrap();
    let sres = convert_files(std::slice::from_ref(&srt_in), &["VTT".into(), "ASS".into()], &prefs, &cancel, None).unwrap();
    for r in &sres {
        assert!(r.error.is_none(), "srt -> {} failed: {:?}", r.format, r.error);
        let text = fs::read_to_string(&r.outputs[0]).unwrap();
        assert!(
            text.contains("Hello FLIP") || text.contains("Second line"),
            "{} output lost cue text: {text:?}", r.format
        );
    }
    let vtt_path = PathBuf::from(&sres.iter().find(|r| r.format == "VTT").unwrap().outputs[0]);
    let back = convert_files(std::slice::from_ref(&vtt_path), &["SRT".into()], &prefs, &cancel, None).unwrap();
    assert!(back[0].error.is_none(), "vtt -> SRT failed: {:?}", back[0].error);
    let ass_path = PathBuf::from(&sres.iter().find(|r| r.format == "ASS").unwrap().outputs[0]);
    let back2 = convert_files(std::slice::from_ref(&ass_path), &["SRT".into()], &prefs, &cancel, None).unwrap();
    assert!(back2[0].error.is_none(), "ass -> SRT failed: {:?}", back2[0].error);

    // Without ffmpeg, subtitles and the new containers must offer nothing.
    let native = EngineCapabilities::native_only();
    for ext in ["3gp", "ts", "ac3", "srt", "vtt", "ass"] {
        let outs = outputs(&[dir.path().join(format!("probe.{ext}"))], &native);
        assert!(outs.iter().all(|o| o == "ZIP"), ".{ext} without ffmpeg must offer only ZIP, got {outs:?}");
    }
}


#[test]
fn create_new_builtin_office_ooxml_user_templates_and_readonly_guard() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();

    let kinds = built_in_kinds(false);
    assert_eq!(kinds.iter().filter(|k| k.page == 1).count(), 8);
    assert!(
        !kinds.iter().find(|k| k.id == "clipboard").unwrap().available,
        "clipboard must be disabled when empty"
    );

    // Create Folder + collisions
    let f1 = create_new_item("folder", Some(dir.path()), &prefs, false).unwrap();
    assert_eq!(
        Path::new(&f1.path).file_name().unwrap().to_str().unwrap(),
        "untitled folder"
    );
    assert!(Path::new(&f1.path).is_dir());

    let f2 = create_new_item("folder", Some(dir.path()), &prefs, false).unwrap();
    assert_eq!(
        Path::new(&f2.path).file_name().unwrap().to_str().unwrap(),
        "untitled folder 2"
    );

    // Create plain text + collision
    let t1 = create_new_item("txt", Some(dir.path()), &prefs, false).unwrap();
    assert_eq!(Path::new(&t1.path).file_name().unwrap().to_str().unwrap(), "Untitled.txt");
    let t2 = create_new_item("txt", Some(dir.path()), &prefs, false).unwrap();
    assert_eq!(Path::new(&t2.path).file_name().unwrap().to_str().unwrap(), "Untitled 2.txt");

    // Create Markdown, RTF, HTML, JSON, CSV, YAML, TOML, XML, Blank PDF, Shell Script (+x), Python, Swift
    for (id, expected_name) in [
        ("md", "Untitled.md"),
        ("rtf", "Untitled.rtf"),
        ("html", "Untitled.html"),
        ("json", "Untitled.json"),
        ("csv", "Untitled.csv"),
        ("yaml", "Untitled.yaml"),
        ("toml", "Untitled.toml"),
        ("xml", "Untitled.xml"),
        ("pdf", "Untitled.pdf"),
        ("sh", "Untitled.sh"),
        ("py", "Untitled.py"),
        ("swift", "Untitled.swift"),
    ] {
        let created = create_new_item(id, Some(dir.path()), &prefs, false).unwrap();
        let p = Path::new(&created.path);
        assert_eq!(p.file_name().unwrap().to_str().unwrap(), expected_name);
        assert!(p.is_file());
        if matches!(id, "json" | "yaml" | "toml" | "xml" | "pdf") {
            let fmt = id.to_ascii_uppercase();
            assert!(
                validate_output(p, &fmt).is_ok(),
                "validate_output failed for new kind `{id}` at {}",
                p.display()
            );
        }
        if id == "pdf" {
            #[cfg(target_os = "macos")]
            {
                let swift_check = dir.path().join("check_blank_pdf.swift");
                fs::write(
                    &swift_check,
                    format!(
                        r#"import Foundation
import PDFKit
let doc = PDFDocument(url: URL(fileURLWithPath: "{}"))!
assert(doc.pageCount == 1)
let bounds = doc.page(at: 0)!.bounds(for: .mediaBox)
assert(Int(bounds.width) == 595 && Int(bounds.height) == 842)
"#,
                        p.display()
                    ),
                )
                .unwrap();
                let st = Command::new("/usr/bin/swift").arg(&swift_check).status().unwrap();
                assert!(st.success(), "PDFKit failed to open blank A4 PDF");
            }
            #[cfg(not(target_os = "macos"))]
            {
                let pdf_raw = fs::read(p).unwrap();
                let pdf_txt = String::from_utf8_lossy(&pdf_raw);
                assert!(pdf_txt.contains("/MediaBox [0 0 595 842]"), "blank PDF missing A4 MediaBox");
            }
        }
        if id == "sh" {
            let mode = fs::metadata(p).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0, "shell script must be executable");
        }
    }

    // Create valid OOXML Office files (.docx, .xlsx, .pptx) and inspect ZIP entries
    let docx = create_new_item("docx", Some(dir.path()), &prefs, false).unwrap();
    let xlsx = create_new_item("xlsx", Some(dir.path()), &prefs, false).unwrap();
    let pptx = create_new_item("pptx", Some(dir.path()), &prefs, false).unwrap();

    let docx_zip = ZipArchive::new(File::open(&docx.path).unwrap()).unwrap();
    assert!(docx_zip.file_names().any(|n| n == "word/document.xml"));

    let xlsx_zip = ZipArchive::new(File::open(&xlsx.path).unwrap()).unwrap();
    assert!(xlsx_zip.file_names().any(|n| n == "xl/workbook.xml"));

    let pptx_zip = ZipArchive::new(File::open(&pptx.path).unwrap()).unwrap();
    assert!(pptx_zip.file_names().any(|n| n == "ppt/presentation.xml"));

    // Verify native bridge can open generated DOCX -> PDF (only where the
    // bridge has an engine for it; see `docx_to_pdf_available`).
    if docx_to_pdf_available() {
        let docx_pdf = dir.path().join("from_blank_docx.pdf");
        bridge::convert_doc(Path::new(&docx.path), "PDF", &docx_pdf, "a4", None).unwrap();
        assert!(fs::read(&docx_pdf).unwrap().starts_with(b"%PDF-"));
    }

    // User Templates directory + group subfolder + placeholders
    let tmpl_root = dir.path().join("UserTemplates");
    ensure_templates_dir_initialized(&tmpl_root).unwrap();
    assert!(tmpl_root.join("README.txt").is_file());

    let group_dir = tmpl_root.join("Notes");
    fs::create_dir_all(&group_dir).unwrap();
    let note_tmpl = group_dir.join("Meeting Note.md");
    fs::write(
        &note_tmpl,
        "# Notes for {{folder}}\nDate: {{date}} {{time}}\nAuthor: {{user}}\n",
    )
    .unwrap();

    let found = scan_user_templates(&tmpl_root);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "Meeting Note");
    assert_eq!(found[0].group.as_deref(), Some("Notes"));

    let target_sub = dir.path().join("ProjectAlpha");
    fs::create_dir(&target_sub).unwrap();
    let from_tmpl = create_new_item(&found[0].id, Some(&target_sub), &prefs, false).unwrap();
    let expanded = fs::read_to_string(&from_tmpl.path).unwrap();
    assert!(expanded.contains("# Notes for ProjectAlpha"));
    assert!(!expanded.contains("{{date}}") && !expanded.contains("{{time}}") && !expanded.contains("{{user}}"));

    // Read-only folder refused cleanly
    let ro_dir = dir.path().join("ReadOnlyFolder");
    fs::create_dir(&ro_dir).unwrap();
    let mut perms = fs::metadata(&ro_dir).unwrap().permissions();
    perms.set_mode(0o555);
    fs::set_permissions(&ro_dir, perms).unwrap();
    let ro_res = create_new_item("txt", Some(&ro_dir), &prefs, false);
    // Restore permissions for tempdir cleanup before asserting
    let mut restore = fs::metadata(&ro_dir).unwrap().permissions();
    restore.set_mode(0o755);
    fs::set_permissions(&ro_dir, restore).unwrap();
    assert!(ro_res.is_err(), "read-only folder must refuse file creation");
}

#[test]
fn policy_capabilities_match_detected_tools() {
    let tools = detect_tools(None);
    let caps: EngineCapabilities = tools.capabilities();
    #[cfg(target_os = "macos")]
    assert!(tools.bridge.is_some(), "flip-macos-bridge must be discoverable");
    assert_eq!(caps.ffmpeg, tools.ffmpeg.is_some());
    assert_eq!(caps.pandoc, tools.pandoc.is_some());

    // Verify QuickLook thumbnail and non-destructive clipboard inspection via bridge
    let thumb = bridge::thumbnail(&repo_root().join("docs/assets/flip-cover.png"), 64).unwrap();
    assert!(thumb.ok);
    assert!(thumb.png_base64.unwrap_or_default().len() > 100);
    let _clip = bridge::clipboard_inspect().unwrap();
}

#[test]
fn output_subfolder_and_corrupt_data_edge_cases() {
    let dir = tempdir().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let prefs = AppPreferences {
        output_subfolder: Some("Converted".to_string()),
        ..Default::default()
    };

    let src = dir.path().join("item.json");
    fs::write(&src, r#"{"hello":"world"}"#).unwrap();
    let res = convert_files(&[src], &["YAML".into()], &prefs, &cancel, None).unwrap();
    assert!(res[0].error.is_none());
    assert_eq!(
        PathBuf::from(&res[0].outputs[0]),
        dir.path().join("Converted").join("item.yaml")
    );

    // Empty & malformed structured data rejected cleanly
    let empty_json = dir.path().join("empty.json");
    fs::write(&empty_json, "   ").unwrap();
    let bad_json = dir.path().join("bad.json");
    fs::write(&bad_json, "{not json").unwrap();
    let bad_res = convert_files(&[empty_json, bad_json], &["YAML".into()], &prefs, &cancel, None).unwrap();
    assert!(bad_res.iter().all(|r| r.error.is_some() && r.outputs.is_empty()));
    let _ = HashSet::<String>::new();
}

#[test]
fn regression_fixes_pdf_rotation_lock_exif_html_utf8_media_gif_cancel_and_iwork() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let tools = detect_tools(Some(&prefs));

    // 1. UTF-8 HTML without <meta charset="utf-8"> preserves accents in TXT
    let html_no_meta = dir.path().join("no_meta.html");
    fs::write(
        &html_no_meta,
        "<html><body><h1>Titolo caffè perché €</h1><p>Città italiana</p></body></html>",
    )
    .unwrap();
    let html_txt = convert_files(&[html_no_meta], &["TXT".into()], &prefs, &cancel, None).unwrap();
    assert!(html_txt[0].error.is_none());
    let extracted_html_txt = fs::read_to_string(&html_txt[0].outputs[0]).unwrap();
    assert!(
        extracted_html_txt.contains("caffè") && extracted_html_txt.contains("perché") && extracted_html_txt.contains('€'),
        "HTML without meta charset lost UTF-8: {extracted_html_txt}"
    );

    // 2. MD -> DOCX -> MD preserves list items & heading markers
    let md_src = dir.path().join("struct.md");
    fs::write(&md_src, "# Structured Heading\n\nBold **caffè**.\n\n- Bullet One\n- Bullet Two\n").unwrap();
    let md_docx = convert_files(&[md_src], &["DOCX".into()], &prefs, &cancel, None).unwrap();
    // On Linux without pandoc the MD->DOCX edge is unavailable (see helper);
    // assert the clean failure there and keep the full roundtrip otherwise.
    if html_doc_writer_available() {
        assert!(md_docx[0].error.is_none());
        let docx_md = convert_files(
            &[PathBuf::from(&md_docx[0].outputs[0])],
            &["MD".into()],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        assert!(docx_md[0].error.is_none());
        let round_md = fs::read_to_string(&docx_md[0].outputs[0]).unwrap();
        assert!(
            round_md.contains("- Bullet One") && round_md.contains("- Bullet Two"),
            "DOCX -> MD lost list bullets:\n{round_md}"
        );
    } else {
        assert!(md_docx[0].error.is_some(), "MD -> DOCX must fail cleanly without pandoc on Linux");
    }

    // 3. Rotated (/Rotate 90) + offset MediaBox PDF -> PNG upright & unclipped, plus Locked PDF rejection
    let rot_pdf = dir.path().join("rotated_offset.pdf");
    let locked_pdf = dir.path().join("locked.pdf");
    #[cfg(target_os = "macos")]
    {
        let swift_gen = dir.path().join("gen_pdfs.swift");
        fs::write(
            &swift_gen,
            format!(
                r#"import Foundation
import AppKit
import PDFKit
import CoreGraphics
import CoreText

let box = CGRect(x: 100, y: 100, width: 300, height: 200)
var mediaBox = box
let data = NSMutableData()
let consumer = CGDataConsumer(data: data as CFMutableData)!
let ctx = CGContext(consumer: consumer, mediaBox: &mediaBox, nil)!
ctx.beginPDFPage(nil)
ctx.setFillColor(CGColor.white)
ctx.fill(box)
let line = CTLineCreateWithAttributedString(NSAttributedString(string: "ROTATED OFFSET TEXT", attributes: [
    .font: NSFont.boldSystemFont(ofSize: 22),
    .foregroundColor: NSColor.black
]))
ctx.textPosition = CGPoint(x: 120, y: 190)
CTLineDraw(line, ctx)
ctx.endPDFPage()
ctx.closePDF()

let doc = PDFDocument(data: data as Data)!
doc.page(at: 0)!.rotation = 90
doc.write(toFile: "{}")

let doc2 = PDFDocument(data: data as Data)!
doc2.write(toFile: "{}", withOptions: [
    PDFDocumentWriteOption.ownerPasswordOption: "secret123",
    PDFDocumentWriteOption.userPasswordOption: "secret123"
])
"#,
                rot_pdf.display(),
                locked_pdf.display()
            ),
        )
        .unwrap();
        let gen_status = Command::new("/usr/bin/swift").arg(&swift_gen).status().unwrap();
        assert!(gen_status.success());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let raw_rot = build_single_page_pdf_bytes(
            "[100 100 400 300]",
            None,
            Some(90),
            "Helvetica-Bold",
            b"BT /F1 22 Tf 120 190 Td (ROTATED OFFSET TEXT) Tj ET",
        );
        fs::write(&rot_pdf, raw_rot).unwrap();
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdfa-locked.pdf"),
            &locked_pdf,
        )
        .unwrap();
    }

    let rot_pngs = convert_files(&[rot_pdf], &["PNG".into()], &prefs, &cancel, None).unwrap();
    assert!(rot_pngs[0].error.is_none());
    let rot_img = image::open(&rot_pngs[0].outputs[0]).unwrap();
    assert_eq!(rot_img.dimensions(), (400, 600), "rotated PDF must render 400x600 at 144 DPI");
    let ocr_rot = bridge::ocr(Path::new(&rot_pngs[0].outputs[0]), None, None).unwrap();
    let ocr_text = ocr_rot.get("text").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        ocr_text.contains("ROTATED OFFSET TEXT"),
        "rotated PDF OCR clipped text: {ocr_text}"
    );

    let locked_png = convert_files(std::slice::from_ref(&locked_pdf), &["PNG".into()], &prefs, &cancel, None).unwrap();
    assert!(
        locked_png[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("password-protected"),
        "expected password-protected error, got: {:?}",
        locked_png[0].error
    );
    let locked_txt = convert_files(&[locked_pdf], &["TXT".into()], &prefs, &cancel, None).unwrap();
    assert!(locked_txt[0]
        .error
        .as_deref()
        .unwrap_or("")
        .contains("password-protected"));

    // 4. EXIF preservation and GPS stripping through convert_files
    #[cfg(target_os = "macos")]
    {
        let exif_src = dir.path().join("with_exif.jpg");
        let swift_exif = dir.path().join("mk_exif.swift");
        fs::write(
            &swift_exif,
            format!(
                r#"import Foundation
import ImageIO
import UniformTypeIdentifiers
let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: "{}") as CFURL, nil)!
let img = CGImageSourceCreateImageAtIndex(src, 0, nil)!
let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: "{}") as CFURL, UTType.jpeg.identifier as CFString, 1, nil)!
let props: [CFString: Any] = [
    kCGImagePropertyTIFFDictionary: [kCGImagePropertyTIFFMake: "FlipCam"],
    kCGImagePropertyExifDictionary: [kCGImagePropertyExifUserComment: "FlipExif"],
    kCGImagePropertyGPSDictionary: [kCGImagePropertyGPSLatitude: 45.4642, kCGImagePropertyGPSLongitude: 9.1900]
]
CGImageDestinationAddImage(dest, img, props as CFDictionary)
CGImageDestinationFinalize(dest)
"#,
                repo_root().join("docs/assets/flip-cover.png").display(),
                exif_src.display()
            ),
        )
        .unwrap();
        assert!(Command::new("/usr/bin/swift").arg(&swift_exif).status().unwrap().success());

        let mut no_gps_prefs = prefs.clone();
        no_gps_prefs.preserve_exif = true;
        no_gps_prefs.strip_gps_exif = true;
        let jpg_nogps = convert_files(std::slice::from_ref(&exif_src), &["TIFF".into()], &no_gps_prefs, &cancel, None).unwrap();
        assert!(jpg_nogps[0].error.is_none());
        let tiff_nogps_path = PathBuf::from(&jpg_nogps[0].outputs[0]);

        let inspect_exif = dir.path().join("inspect_exif.swift");
        fs::write(
            &inspect_exif,
            format!(
                r#"import Foundation
import ImageIO
let s = CGImageSourceCreateWithURL(URL(fileURLWithPath: "{}") as CFURL, nil)!
let p = CGImageSourceCopyPropertiesAtIndex(s, 0, nil) as? [CFString: Any] ?? [:]
print("exif=\(p[kCGImagePropertyExifDictionary] != nil) tiff=\(p[kCGImagePropertyTIFFDictionary] != nil) gps=\(p[kCGImagePropertyGPSDictionary] != nil)")
"#,
                tiff_nogps_path.display()
            ),
        )
        .unwrap();
        let exif_out = Command::new("/usr/bin/swift").arg(&inspect_exif).output().unwrap();
        let exif_stdout = String::from_utf8_lossy(&exif_out.stdout);
        assert!(
            exif_stdout.contains("exif=true") && exif_stdout.contains("tiff=true") && exif_stdout.contains("gps=false"),
            "unexpected EXIF/GPS result: {exif_stdout}"
        );
    }

    // 5. Native MP4 -> GIF without FFmpeg, odd-dimension MP4 -> MOV, and mid-flight cancellation
    if let Some(ref ffmpeg) = tools.ffmpeg {
        let odd_mp4 = dir.path().join("odd.mp4");
        let gen_odd = Command::new(ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=s=321x241:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:d=1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv444p",
                "-c:a",
                "aac",
                "-shortest",
                odd_mp4.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(gen_odd.status.success());

        let mov_res = convert_files(std::slice::from_ref(&odd_mp4), &["MOV".into()], &prefs, &cancel, None).unwrap();
        assert!(mov_res[0].error.is_none(), "odd dimension MP4->MOV failed: {:?}", mov_res[0].error);

        // Native GIF without FFmpeg (matching Policy::outputs for native_only!)
        #[cfg(target_os = "macos")]
        {
            let mut native_tools = tools.clone();
            native_tools.ffmpeg = None;
            let native_gif = dir.path().join("native.gif");
            media::convert(&odd_mp4, "GIF", &native_gif, &native_tools, &cancel, &|_| {}).unwrap();
            let gif_hdr = fs::read(&native_gif).unwrap();
            assert!(gif_hdr.starts_with(b"GIF8"), "native Video->GIF failed");
        }

        // Mid-flight cancellation of running FFmpeg
        let long_wav = dir.path().join("long.wav");
        let gen_long = Command::new(ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:d=30",
                long_wav.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(gen_long.status.success());

        let cancel_mid = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel_mid);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            cancel_trigger.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let mid_res = convert_files(&[long_wav], &["OGG".into()], &prefs, &cancel_mid, None);
        handle.join().unwrap();
        assert!(
            matches!(mid_res, Err(EngineError::Cancelled)),
            "expected mid-flight cancellation, got {:?}",
            mid_res
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "cancellation took too long: {:?}",
            started.elapsed()
        );
    }

    // 6. iWork Create New explicit handling + template symlink refusal
    if !Path::new("/Applications/Pages.app").exists() {
        let pages_err = create_new_item("pages", Some(dir.path()), &prefs, false).unwrap_err();
        assert!(matches!(pages_err, EngineError::Unsupported(_)));
    }
    let real_tmpl = dir.path().join("real.txt");
    fs::write(&real_tmpl, "hi").unwrap();
    let link_tmpl = dir.path().join("link.txt");
    std::os::unix::fs::symlink(&real_tmpl, &link_tmpl).unwrap();
    let tmpl_err = create_new_item(&format!("template:{}", link_tmpl.display()), Some(dir.path()), &prefs, false);
    assert!(tmpl_err.is_err(), "symlinked template must be refused");
}

#[test]
fn deep_audit_regressions_a4_pagination_predecode_40mp_ocr_exif_empty_ocr_images_pdf_and_html_lfi() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // 1. Multi-page A4 & Letter PDF pagination (>= 3 pages for 180 lines, real A4/Letter page sizes)
    let txt_180 = dir.path().join("lines180.txt");
    let mut lines_body = String::new();
    for i in 1..=180 {
        lines_body.push_str(&format!("Line {i:03} — local macOS CoreText A4 pagination check.\n"));
    }
    fs::write(&txt_180, &lines_body).unwrap();

    let a4_pdf = dir.path().join("lines180_a4.pdf");
    let a4_info = bridge::convert_doc(&txt_180, "PDF", &a4_pdf, "a4", None).unwrap();
    let a4_pages = a4_info.get("pages").and_then(|v| v.as_u64()).unwrap_or(0);
    assert!(a4_pages >= 3, "expected >= 3 A4 pages for 180 lines, got {a4_pages}");

    let letter_pdf = dir.path().join("lines180_letter.pdf");
    let letter_info = bridge::convert_doc(&txt_180, "PDF", &letter_pdf, "letter", None).unwrap();
    let letter_pages = letter_info.get("pages").and_then(|v| v.as_u64()).unwrap_or(0);
    assert!(letter_pages >= 3, "expected >= 3 Letter pages for 180 lines, got {letter_pages}");

    // 2. Pre-decode > 40 MP guard in convertImage and imagesToPDF (7001x6000 = 42,006,000 px)
    let big_png = dir.path().join("over40mp.png");
    {
        // Minimal 1-bit grayscale 7001x6000 PNG via raw image encoder (fast & tiny on disk/RAM)
        let img = image::ImageBuffer::<image::Luma<u8>, Vec<u8>>::new(7001, 6000);
        img.save_with_format(&big_png, ImageFormat::Png).unwrap();
    }
    let big_out = dir.path().join("over40mp_out.jpg");
    let big_img_err = bridge::convert_image(&big_png, "JPG", &big_out, 0.9, true, false, None).unwrap_err();
    assert!(
        big_img_err.to_string().contains("40 megapixel"),
        "expected 40 megapixel pre-decode error, got: {big_img_err}"
    );
    assert!(!big_out.exists());

    let big_pdf_out = dir.path().join("over40mp.pdf");
    let big_pdf_err = bridge::convert_pdf_from_images(&big_pdf_out, &[big_png], None).unwrap_err();
    assert!(
        big_pdf_err.to_string().contains("40 megapixel"),
        "expected 40 megapixel error in imagesToPDF, got: {big_pdf_err}"
    );
    assert!(!big_pdf_out.exists());

    // 3. OCR EXIF orientation (Orientation 6) + refuse 0-byte TXT on empty OCR (both image and PDF)
    let rotated_ocr_jpg = dir.path().join("ocr_exif6.jpg");
    #[cfg(target_os = "macos")]
    {
        let rotated_img_400x200 = dir.path().join("ocr_plain_upright.png");
        let swift_ocr_fixture = dir.path().join("mk_ocr_exif.swift");
        fs::write(
            &swift_ocr_fixture,
            format!(
                r#"import Foundation
import AppKit
import CoreGraphics
import CoreText
import ImageIO
import UniformTypeIdentifiers

// Draw crisp upright text into 420x140 context
let w = 420, h = 140
let cs = CGColorSpace(name: CGColorSpace.sRGB)!
let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0, space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
ctx.setFillColor(CGColor.white)
ctx.fill(CGRect(x: 0, y: 0, width: w, height: h))
let str = NSAttributedString(string: "FLIP OCR ORIENTED", attributes: [
    .font: NSFont.boldSystemFont(ofSize: 32),
    .foregroundColor: NSColor.black
])
let line = CTLineCreateWithAttributedString(str)
ctx.textPosition = CGPoint(x: 24, y: 56)
CTLineDraw(line, ctx)
let upright = ctx.makeImage()!

let uprightDest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: "{}") as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(uprightDest, upright, nil)
CGImageDestinationFinalize(uprightDest)

// Store rotated pixels (90 deg CCW = 140x420) with EXIF Orientation = 6 (90 deg CW to display upright)
let rotCtx = CGContext(data: nil, width: h, height: w, bitsPerComponent: 8, bytesPerRow: 0, space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
rotCtx.translateBy(x: CGFloat(h), y: 0)
rotCtx.rotate(by: .pi / 2)
rotCtx.draw(upright, in: CGRect(x: 0, y: 0, width: w, height: h))
let storedRotated = rotCtx.makeImage()!

let jpgDest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: "{}") as CFURL, UTType.jpeg.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(jpgDest, storedRotated, [kCGImagePropertyOrientation: 6] as CFDictionary)
CGImageDestinationFinalize(jpgDest)
"#,
                rotated_img_400x200.display(),
                rotated_ocr_jpg.display()
            ),
        )
        .unwrap();
        assert!(Command::new("/usr/bin/swift").arg(&swift_ocr_fixture).status().unwrap().success());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let raw_rot_jpg = dir.path().join("ocr_rot_plain.jpg");
        let st = Command::new("convert")
            .args([
                "-size",
                "420x140",
                "xc:white",
                "-fill",
                "black",
                "-font",
                "Liberation-Sans",
                "-pointsize",
                "32",
                "-gravity",
                "Center",
                "-annotate",
                "+0+0",
                "FLIP OCR ORIENTED",
                "-rotate",
                "-90",
                raw_rot_jpg.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(st.success(), "ImageMagick convert failed to build OCR fixture (needs a `Liberation-Sans` font registered in ImageMagick)");
        let jpg_raw = fs::read(&raw_rot_jpg).unwrap();
        let exif_app1_rot6: [u8; 36] = [
            255, 225, 0, 34, 69, 120, 105, 102, 0, 0, 73, 73, 42, 0, 8, 0, 0, 0, 1, 0, 18, 1, 3,
            0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
        ];
        let mut with_exif = Vec::with_capacity(jpg_raw.len() + exif_app1_rot6.len());
        with_exif.extend_from_slice(&jpg_raw[..2]);
        with_exif.extend_from_slice(&exif_app1_rot6);
        with_exif.extend_from_slice(&jpg_raw[2..]);
        fs::write(&rotated_ocr_jpg, with_exif).unwrap();
    }

    let ocr_out_txt = dir.path().join("ocr_exif6.txt");
    let ocr_res = bridge::ocr(&rotated_ocr_jpg, Some(&ocr_out_txt), None).unwrap();
    let ocr_text = ocr_res.get("text").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        ocr_text.contains("FLIP") && ocr_text.contains("ORIENTED"),
        "OCR missed EXIF-oriented text: {ocr_text}"
    );
    assert!(fs::metadata(&ocr_out_txt).unwrap().len() > 0);

    // Empty OCR must fail and refuse writing a 0-byte TXT file
    let blank_img = dir.path().join("blank_shape.png");
    make_transparent_test_png(&blank_img);
    let blank_ocr_txt = dir.path().join("blank_ocr.txt");
    let blank_ocr_err = bridge::ocr(&blank_img, Some(&blank_ocr_txt), None).unwrap_err();
    assert!(blank_ocr_err.to_string().contains("OCR"));
    assert!(!blank_ocr_txt.exists(), "0-byte TXT must NOT be written on empty OCR");

    let blank_pdf = dir.path().join("blank_shape.pdf");
    bridge::convert_pdf_from_images(&blank_pdf, std::slice::from_ref(&blank_img), None).unwrap();
    let blank_pdf_txt = dir.path().join("blank_pdf.txt");
    let blank_pdf_err = bridge::convert_pdf_extract_text(&blank_pdf, &blank_pdf_txt, None).unwrap_err();
    assert!(blank_pdf_err.to_string().contains("OCR"));
    assert!(!blank_pdf_txt.exists(), "0-byte TXT must NOT be written on empty PDF OCR");

    // 4. imagesToPDF A4 595x842 layout, >128 guard, and no-overwrite guard
    let combined_a4 = dir.path().join("combined_a4.pdf");
    bridge::convert_pdf_from_images(&combined_a4, &[rotated_ocr_jpg, blank_img.clone()], None).unwrap();
    // Overwrite refusal
    assert!(bridge::convert_pdf_from_images(&combined_a4, std::slice::from_ref(&blank_img), None).is_err());
    // >128 file refusal
    let too_many_imgs: Vec<PathBuf> = vec![blank_img; 129];
    assert!(bridge::convert_pdf_from_images(&dir.path().join("too_many.pdf"), &too_many_imgs, None).is_err());

    // Inspect PDF bounds of a4_pdf, letter_pdf, and combined_a4
    #[cfg(target_os = "macos")]
    {
        let inspect_pdfs = dir.path().join("inspect_pdfs.swift");
        fs::write(
            &inspect_pdfs,
            format!(
                r#"import Foundation
import PDFKit
func check(_ path: String, _ expectW: CGFloat, _ expectH: CGFloat, _ minPages: Int) {{
    let doc = PDFDocument(url: URL(fileURLWithPath: path))!
    assert(doc.pageCount >= minPages, "pageCount \(doc.pageCount) < \(minPages) for \(path)")
    for i in 0..<doc.pageCount {{
        let b = doc.page(at: i)!.bounds(for: .mediaBox)
        assert(abs(b.width - expectW) < 1.0 && abs(b.height - expectH) < 1.0, "bad mediaBox \(b) for \(path)")
    }}
}}
check("{}", 595.28, 841.89, 3)
check("{}", 612.0, 792.0, 3)
check("{}", 595.0, 842.0, 2)
print("PDF_LAYOUT_OK")
"#,
                a4_pdf.display(),
                letter_pdf.display(),
                combined_a4.display()
            ),
        )
        .unwrap();
        let pdf_inspect_out = Command::new("/usr/bin/swift").arg(&inspect_pdfs).output().unwrap();
        assert!(
            pdf_inspect_out.status.success() && String::from_utf8_lossy(&pdf_inspect_out.stdout).contains("PDF_LAYOUT_OK"),
            "PDF layout check failed: stderr={}",
            String::from_utf8_lossy(&pdf_inspect_out.stderr)
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let check_pdfinfo = |path: &Path, expect_size: &str, min_pages: usize| {
            let out = Command::new("pdfinfo").arg(path).output().unwrap();
            assert!(out.status.success(), "pdfinfo failed for {}", path.display());
            let txt = String::from_utf8_lossy(&out.stdout);
            let pages = txt
                .lines()
                .find_map(|l| l.strip_prefix("Pages:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            assert!(pages >= min_pages, "expected >= {min_pages} pages for {}, got {pages}\n{txt}", path.display());
            assert!(txt.contains(expect_size), "expected {expect_size} in pdfinfo for {}:\n{txt}", path.display());
        };
        check_pdfinfo(&a4_pdf, "595.28 x 841.89", 3);
        check_pdfinfo(&letter_pdf, "612 x 792", 3);
        check_pdfinfo(&combined_a4, "595 x 842", 2);
    }

    // 5. HTML local file inclusion (LFI) blocked during import
    let secret_file = dir.path().join("local_secret.txt");
    fs::write(&secret_file, "SECRET_LOCAL_TOKEN_9911").unwrap();
    let lfi_html = dir.path().join("lfi_probe.html");
    fs::write(
        &lfi_html,
        format!(
            "<!doctype html><html><head><link rel=\"stylesheet\" href=\"file://{}\"></head>\
             <body><h1>Safe Title</h1><iframe src=\"file://{}\"></iframe>\
             <img src=\"file://{}\"><p>Clean paragraph.</p></body></html>",
            secret_file.display(),
            secret_file.display(),
            secret_file.display()
        ),
    )
    .unwrap();
    let lfi_res = convert_files(&[lfi_html], &["TXT".into(), "PDF".into()], &prefs, &cancel, None).unwrap();
    for r in &lfi_res {
        assert!(r.error.is_none(), "HTML sanitize failed for {}: {:?}", r.format, r.error);
    }
    let lfi_txt = fs::read_to_string(&lfi_res.iter().find(|r| r.format == "TXT").unwrap().outputs[0]).unwrap();
    assert!(lfi_txt.contains("Safe Title") && lfi_txt.contains("Clean paragraph."));
    assert!(!lfi_txt.contains("SECRET_LOCAL_TOKEN_9911"), "HTML LFI leaked local file: {lfi_txt}");

    // 6. Permissions & iWork package bundle policy check
    let perms = bridge::permissions(false, false, false).unwrap();
    assert!(!perms.automation_finder.is_empty());

    let pkg_pages = dir.path().join("bundle.pages");
    fs::create_dir_all(pkg_pages.join("QuickLook")).unwrap();
    // Copy valid PDF as Preview.pdf inside package-format .pages bundle
    fs::copy(&combined_a4, pkg_pages.join("QuickLook/Preview.pdf")).unwrap();
    let pkg_res = convert_files(&[pkg_pages], &["PDF".into()], &prefs, &cancel, None).unwrap();
    assert!(pkg_res[0].error.is_none(), "package .pages -> PDF failed: {:?}", pkg_res[0].error);
    assert!(fs::read(&pkg_res[0].outputs[0]).unwrap().starts_with(b"%PDF-"));

    // 7. Regression tests from Step 5 skeptical review:
    // 7a. 144 DPI A4 document PNG OCR 2x retry succeeds on crisp 11.5pt body text
    let a4_pages_dir = dir.path().join("a4_144_pages");
    let rendered_144 = bridge::convert_pdf_render(&a4_pdf, &a4_pages_dir, "PNG", 144, None).unwrap();
    assert!(rendered_144.len() >= 3);
    let ocr_144 = bridge::ocr(&rendered_144[0], None, None).unwrap();
    let ocr_144_txt = ocr_144.get("text").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        ocr_144_txt.contains("Line 001") || ocr_144_txt.contains("CoreText"),
        "144 DPI A4 OCR failed: {ocr_144_txt}"
    );

    // 7b. HTML @import without semicolon does NOT swallow </style>/body, and huge font does NOT truncate trailing text
    let import_html = dir.path().join("no_semi_import.html");
    fs::write(
        &import_html,
        format!(
            "<html><head><style>@import 'file://{}'</style></head>\
             <body><p srcset=\"file://{}\">VISIBLE_AFTER_IMPORT</p></body></html>",
            secret_file.display(),
            secret_file.display()
        ),
    )
    .unwrap();
    let imp_res = convert_files(&[import_html], &["TXT".into(), "PDF".into()], &prefs, &cancel, None).unwrap();
    assert!(imp_res.iter().all(|r| r.error.is_none()));
    let imp_txt = fs::read_to_string(&imp_res.iter().find(|r| r.format == "TXT").unwrap().outputs[0]).unwrap();
    assert!(imp_txt.contains("VISIBLE_AFTER_IMPORT"), "HTML @import ate body: {imp_txt}");

    let huge_glyph_html = dir.path().join("huge_glyph.html");
    fs::write(
        &huge_glyph_html,
        "<html><body><p style=\"font-size:900pt\">X</p><p>AFTER_HUGE_GLYPH</p></body></html>",
    )
    .unwrap();
    let huge_pdf_res = convert_files(&[huge_glyph_html], &["PDF".into()], &prefs, &cancel, None).unwrap();
    assert!(huge_pdf_res[0].error.is_none());
    let huge_extracted = dir.path().join("huge_extracted.txt");
    bridge::convert_pdf_extract_text(Path::new(&huge_pdf_res[0].outputs[0]), &huge_extracted, None).unwrap();
    let huge_txt = fs::read_to_string(&huge_extracted).unwrap();
    assert!(huge_txt.contains("AFTER_HUGE_GLYPH"), "huge glyph truncated PDF text: {huge_txt}");

    // 7c. > 40 MP image -> PDF through convert_files rejects cleanly without fallback decode
    let over40_pdf_res = convert_files(&[dir.path().join("over40mp.png")], &["PDF".into()], &prefs, &cancel, None).unwrap();
    assert!(
        over40_pdf_res[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("40 megapixel"),
        "expected 40 megapixel error, got: {:?}",
        over40_pdf_res[0].error
    );

    // 7d. iWork zip bomb (> 256 MiB QuickLook/Preview.pdf) rejected before extraction
    let pages_bomb = dir.path().join("bomb.pages");
    {
        let file = File::create(&pages_bomb).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("QuickLook/Preview.pdf", opts).unwrap();
        let zeros = vec![0u8; 1024 * 1024];
        for _ in 0..257 {
            zip.write_all(&zeros).unwrap();
        }
        zip.finish().unwrap();
    }
    let pages_bomb_res = convert_files(&[pages_bomb], &["PDF".into()], &prefs, &cancel, None).unwrap();
    assert!(
        pages_bomb_res[0].error.as_deref().unwrap_or("").contains("256 MiB"),
        "expected 256 MiB error for bomb.pages, got: {:?}",
        pages_bomb_res[0].error
    );

    // 7e. clipboard-save refuses overwriting an existing file
    let existing_clip = dir.path().join("keep_clip.txt");
    fs::write(&existing_clip, b"KEEP_ME_SAFE").unwrap();
    let clip_save_res = bridge::clipboard_save(&existing_clip);
    assert!(clip_save_res.is_err(), "clipboard_save must refuse overwriting existing file");
    assert_eq!(fs::read(&existing_clip).unwrap(), b"KEEP_ME_SAFE");
}

struct RestoreDirPermissions(PathBuf);

impl Drop for RestoreDirPermissions {
    fn drop(&mut self) {
        if let Ok(meta) = fs::metadata(&self.0) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = fs::set_permissions(&self.0, perms);
        }
    }
}

#[test]
fn readonly_source_directory_falls_back_to_fallback_folder() {
    let dir = tempdir().unwrap();
    let ro_dir = dir.path().join("ReadOnlyMount");
    fs::create_dir(&ro_dir).unwrap();

    let ro_png = ro_dir.join("mounted.png");
    let ro_json = ro_dir.join("mounted.json");
    make_transparent_test_png(&ro_png);
    fs::write(&ro_json, r#"{"readonly":true,"count":42}"#).unwrap();
    for ro_file in [&ro_png, &ro_json] {
        let mut fperms = fs::metadata(ro_file).unwrap().permissions();
        fperms.set_mode(0o444);
        fs::set_permissions(ro_file, fperms).unwrap();
    }

    let png_hash = sha256_file(&ro_png);
    let json_hash = sha256_file(&ro_json);

    let _ro_guard = RestoreDirPermissions(ro_dir.clone());
    let mut ro_perms = fs::metadata(&ro_dir).unwrap().permissions();
    ro_perms.set_mode(0o555);
    fs::set_permissions(&ro_dir, ro_perms).unwrap();

    // Non-existent nested fallback_folder should be created automatically
    let fallback_dir = dir.path().join("FallbackOut/Nested");
    let prefs = AppPreferences {
        fallback_folder: Some(fallback_dir.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let cancel = Arc::new(AtomicBool::new(false));

    let img_res = convert_files(
        std::slice::from_ref(&ro_png),
        &["JPG".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(img_res[0].error.is_none(), "ro png->jpg error: {:?}", img_res[0].error);
    let jpg_out = PathBuf::from(&img_res[0].outputs[0]);
    assert_eq!(jpg_out.parent(), Some(fallback_dir.as_path()));
    assert_eq!(jpg_out.file_name().unwrap().to_str().unwrap(), "mounted.jpg");
    assert!(jpg_out.is_file());
    assert!(!fs::metadata(&jpg_out).unwrap().permissions().readonly());

    // Even with output_subfolder configured, a read-only source directory falls back cleanly
    let prefs_with_sub = AppPreferences {
        fallback_folder: Some(fallback_dir.to_string_lossy().into_owned()),
        output_subfolder: Some("Converted".to_string()),
        ..Default::default()
    };
    let data_res = convert_files(
        std::slice::from_ref(&ro_json),
        &["YAML".into()],
        &prefs_with_sub,
        &cancel,
        None,
    )
    .unwrap();
    assert!(data_res[0].error.is_none(), "ro json->yaml error: {:?}", data_res[0].error);
    let yaml_out = PathBuf::from(&data_res[0].outputs[0]);
    assert_eq!(yaml_out.parent(), Some(fallback_dir.as_path()));
    assert_eq!(yaml_out.file_name().unwrap().to_str().unwrap(), "mounted.yaml");
    assert!(fs::read_to_string(&yaml_out).unwrap().contains("readonly: true"));

    // Combine-PDF batch action from read-only folder also lands in fallback_folder
    let ro_png2 = dir.path().join("writable.png");
    make_transparent_test_png(&ro_png2);
    let merge_res = convert_files(
        &[ro_png.clone(), ro_png2],
        &["COMBINE_PDF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(merge_res[0].error.is_none(), "ro combine error: {:?}", merge_res[0].error);
    let comb_out = PathBuf::from(&merge_res[0].outputs[0]);
    assert_eq!(comb_out.parent(), Some(fallback_dir.as_path()));
    assert!(fs::read(&comb_out).unwrap().starts_with(b"%PDF-"));

    // Read-only source folder must remain completely untouched
    let mut ro_entries: Vec<String> = fs::read_dir(&ro_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    ro_entries.sort();
    assert_eq!(ro_entries, vec!["mounted.json", "mounted.png"]);
    assert_eq!(sha256_file(&ro_png), png_hash);
    assert_eq!(sha256_file(&ro_json), json_hash);

    // If fallback_folder itself is also read-only, resolve_target_dir falls back to ~/Downloads
    let ro_fallback = dir.path().join("ReadOnlyFallback");
    fs::create_dir(&ro_fallback).unwrap();
    let _fb_guard = RestoreDirPermissions(ro_fallback.clone());
    let mut fb_perms = fs::metadata(&ro_fallback).unwrap().permissions();
    fb_perms.set_mode(0o555);
    fs::set_permissions(&ro_fallback, fb_perms).unwrap();

    let prefs_ro_fb = AppPreferences {
        fallback_folder: Some(ro_fallback.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let resolved_secondary = resolve_target_dir(&ro_png, &prefs_ro_fb).unwrap();
    let expected_downloads = dirs::download_dir().unwrap_or_else(|| {
        dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Downloads")
    });
    assert_eq!(resolved_secondary, expected_downloads);
}

fn assert_valid_epub3_archive(epub_path: &Path) {
    use std::io::Read;
    let file = File::open(epub_path).expect("open generated epub");
    let mut archive = ZipArchive::new(file).expect("parse epub zip");
    assert!(archive.len() >= 6, "expected >= 6 EPUB 3 container entries");

    {
        let mut entry0 = archive.by_index(0).expect("entry 0 mimetype");
        assert_eq!(entry0.name(), "mimetype", "EPUB 3 requires mimetype as entry 0");
        assert_eq!(
            entry0.compression(),
            CompressionMethod::Stored,
            "EPUB 3 requires mimetype stored uncompressed"
        );
        let mut mime = String::new();
        entry0.read_to_string(&mut mime).unwrap();
        assert_eq!(mime, "application/epub+zip");
    }

    for required in [
        "META-INF/container.xml",
        "OEBPS/content.opf",
        "OEBPS/nav.xhtml",
        "OEBPS/style.css",
        "OEBPS/chapter.xhtml",
    ] {
        assert!(
            archive.by_name(required).is_ok(),
            "EPUB 3 missing required entry `{required}`"
        );
    }

    let mut opf = String::new();
    archive.by_name("OEBPS/content.opf").unwrap().read_to_string(&mut opf).unwrap();
    assert!(opf.contains("dc:identifier") && opf.contains("dc:title") && opf.contains("dc:language"));
    assert!(opf.contains("dcterms:modified"));

    let mut nav = String::new();
    archive.by_name("OEBPS/nav.xhtml").unwrap().read_to_string(&mut nav).unwrap();
    assert!(nav.contains("epub:type=\"toc\""));
}

#[test]
fn native_epub3_md_epub_txt_and_pdf_epub_roundtrips_without_pandoc() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // 1. MD -> EPUB (zero Pandoc) + mimetype Stored entry 0 verification
    let md_src = dir.path().join("handbook.md");
    fs::write(
        &md_src,
        "# FLIP Native EPUB\n\nEspresso & **caffè** guide.\n\n- Alpha chapter\n- Beta chapter\n",
    )
    .unwrap();
    let md_hash = sha256_file(&md_src);

    let md_to_epub = convert_files(std::slice::from_ref(&md_src), &["EPUB".into()], &prefs, &cancel, None).unwrap();
    assert!(md_to_epub[0].error.is_none(), "MD -> EPUB failed: {:?}", md_to_epub[0].error);
    let epub_from_md = PathBuf::from(&md_to_epub[0].outputs[0]);
    assert_valid_epub3_archive(&epub_from_md);

    // 2. EPUB -> all native target formats (TXT, MD, HTML, RTF, DOCX, ODT, PDF, PNG, JPG, WEBP, and HEIC if supported)
    let mut epub_targets: Vec<String> = [
        "TXT", "MD", "HTML", "ODT", "PDF", "PNG", "JPG", "WEBP",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if html_doc_writer_available() {
        epub_targets.insert(3, "RTF".into());
        epub_targets.insert(4, "DOCX".into());
    }
    if heic_encode_available() {
        epub_targets.push("HEIC".to_string());
    }
    let epub_outs = convert_files(std::slice::from_ref(&epub_from_md), &epub_targets, &prefs, &cancel, None).unwrap();
    for r in &epub_outs {
        assert!(r.error.is_none(), "EPUB -> {} failed: {:?}", r.format, r.error);
        assert!(!r.outputs.is_empty(), "EPUB -> {} produced 0 outputs", r.format);
    }

    let epub_txt = fs::read_to_string(&epub_outs.iter().find(|r| r.format == "TXT").unwrap().outputs[0]).unwrap();
    assert!(
        epub_txt.contains("FLIP Native EPUB") && epub_txt.contains("caffè") && epub_txt.contains("Beta chapter"),
        "EPUB -> TXT lost content:\n{epub_txt}"
    );
    let epub_md = fs::read_to_string(&epub_outs.iter().find(|r| r.format == "MD").unwrap().outputs[0]).unwrap();
    assert!(epub_md.contains("# FLIP Native EPUB") && epub_md.contains("caffè"));
    let epub_pdf = PathBuf::from(&epub_outs.iter().find(|r| r.format == "PDF").unwrap().outputs[0]);
    assert!(fs::read(&epub_pdf).unwrap().starts_with(b"%PDF-"));

    // 3. PDF -> EPUB -> TXT roundtrip (zero Pandoc)
    let pdf_to_epub = convert_files(std::slice::from_ref(&epub_pdf), &["EPUB".into()], &prefs, &cancel, None).unwrap();
    assert!(pdf_to_epub[0].error.is_none(), "PDF -> EPUB failed: {:?}", pdf_to_epub[0].error);
    let epub_from_pdf = PathBuf::from(&pdf_to_epub[0].outputs[0]);
    assert_valid_epub3_archive(&epub_from_pdf);

    let pdf_epub_txt = convert_files(&[epub_from_pdf], &["TXT".into()], &prefs, &cancel, None).unwrap();
    assert!(pdf_epub_txt[0].error.is_none(), "PDF->EPUB->TXT failed: {:?}", pdf_epub_txt[0].error);
    let roundtrip_txt = fs::read_to_string(&pdf_epub_txt[0].outputs[0]).unwrap();
    assert!(
        roundtrip_txt.contains("FLIP Native EPUB") && roundtrip_txt.contains("caffè"),
        "PDF -> EPUB -> TXT lost text:\n{roundtrip_txt}"
    );

    // 4. DOCX / ODT / RTF / TXT / HTML -> EPUB roundtrips
    for fmt in ["TXT", "HTML", "ODT"] {
        let mid_path = PathBuf::from(&epub_outs.iter().find(|r| r.format == fmt).unwrap().outputs[0]);
        let to_epub = convert_files(&[mid_path], &["EPUB".into()], &prefs, &cancel, None).unwrap();
        assert!(to_epub[0].error.is_none(), "{fmt} -> EPUB failed: {:?}", to_epub[0].error);
        let gen_epub = PathBuf::from(&to_epub[0].outputs[0]);
        assert_valid_epub3_archive(&gen_epub);
        let back_txt = convert_files(&[gen_epub], &["TXT".into()], &prefs, &cancel, None).unwrap();
        assert!(back_txt[0].error.is_none(), "{fmt}->EPUB->TXT failed: {:?}", back_txt[0].error);
        let text = fs::read_to_string(&back_txt[0].outputs[0]).unwrap();
        assert!(text.contains("caffè"), "{fmt} -> EPUB -> TXT lost caffè:\n{text}");
    }
    if html_doc_writer_available() {
        for fmt in ["DOCX", "RTF"] {
            let mid_path = PathBuf::from(&epub_outs.iter().find(|r| r.format == fmt).unwrap().outputs[0]);
            let to_epub = convert_files(&[mid_path], &["EPUB".into()], &prefs, &cancel, None).unwrap();
            assert!(to_epub[0].error.is_none(), "{fmt} -> EPUB failed: {:?}", to_epub[0].error);
            let gen_epub = PathBuf::from(&to_epub[0].outputs[0]);
            assert_valid_epub3_archive(&gen_epub);
            let back_txt = convert_files(&[gen_epub], &["TXT".into()], &prefs, &cancel, None).unwrap();
            assert!(back_txt[0].error.is_none(), "{fmt}->EPUB->TXT failed: {:?}", back_txt[0].error);
            let text = fs::read_to_string(&back_txt[0].outputs[0]).unwrap();
            assert!(text.contains("caffè"), "{fmt} -> EPUB -> TXT lost caffè:\n{text}");
        }
    }

    assert_eq!(sha256_file(&md_src), md_hash);
}

fn assert_no_residual_staging(root: &Path) {
    for entry in fs::read_dir(root).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".flip-job-"),
            "Residual staging directory leaked in {}: {name}",
            root.display()
        );
    }
}

fn build_test_pdf(path: &Path, page_count: usize, embed_rgb_image: bool) {
    // Minimal valid PDF 1.4 generator with Helvetica font, selectable text per page,
    // and optional uncompressed 500x360 DeviceRGB raster stream (~540 KB) for OPTIMIZE_PDF tests.
    let mut pdf = Vec::<u8>::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = Vec::<usize>::new();
    let img_obj_id = 4usize;
    let first_page_id = if embed_rgb_image { 5 } else { 4 };

    // 1: Catalog
    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    // 2: Pages
    let kids: String = (0..page_count)
        .map(|i| format!("{} 0 R", first_page_id + i * 2))
        .collect::<Vec<_>>()
        .join(" ");
    offsets.push(pdf.len());
    pdf.extend_from_slice(
        format!("2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {page_count} >>\nendobj\n")
            .as_bytes(),
    );

    // 3: Font
    offsets.push(pdf.len());
    pdf.extend_from_slice(
        b"3 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
    );

    // 4: Optional large uncompressed RGB Image XObject
    if embed_rgb_image {
        let w = 500usize;
        let h = 360usize;
        let mut raw_rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                raw_rgb.push(((x * 255) / w) as u8);
                raw_rgb.push(((y * 255) / h) as u8);
                raw_rgb.push((((x ^ y) * 3) & 0xFF) as u8);
            }
        }
        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{img_obj_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
                raw_rgb.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&raw_rgb);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }

    let xobj_res = if embed_rgb_image {
        format!(" /XObject << /Im1 {img_obj_id} 0 R >>")
    } else {
        String::new()
    };

    for i in 0..page_count {
        let page_id = first_page_id + i * 2;
        let content_id = page_id + 1;
        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{page_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >>{xobj_res} >> /Contents {content_id} 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );

        let stream_body = if embed_rgb_image {
            format!(
                "q 500 0 0 360 47 220 cm /Im1 Do Q\nBT /F1 18 Tf 72 720 Td (FLIP Selectable Marker Page {}) Tj ET\n",
                i + 1
            )
        } else {
            format!("BT /F1 14 Tf 72 720 Td (Page {}) Tj ET\n", i + 1)
        };
        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{content_id} 0 obj\n<< /Length {} >>\nstream\n{stream_body}endstream\nendobj\n",
                stream_body.len()
            )
            .as_bytes(),
        );
    }

    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for off in &offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );

    fs::write(path, &pdf).expect("write generated pdf");
}

#[test]
fn zip_and_unzip_roundtrip_dedup_collisions_and_safety_rejections() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // 1. Single-file ZIP + non-overwrite collision (`note.zip` -> `note 2.zip`)
    let note = dir.path().join("note.txt");
    fs::write(&note, b"single zip payload").unwrap();
    let note_hash = sha256_file(&note);

    let single_zip_res =
        convert_files(std::slice::from_ref(&note), &["ZIP".into()], &prefs, &cancel, None).unwrap();
    assert!(single_zip_res[0].error.is_none(), "{:?}", single_zip_res[0].error);
    let first_zip = PathBuf::from(&single_zip_res[0].outputs[0]);
    assert_eq!(first_zip.file_name().unwrap().to_str().unwrap(), "note.zip");
    let first_zip_hash = sha256_file(&first_zip);

    let second_zip_res =
        convert_files(std::slice::from_ref(&note), &["ZIP".into()], &prefs, &cancel, None).unwrap();
    assert!(second_zip_res[0].error.is_none(), "{:?}", second_zip_res[0].error);
    let second_zip = PathBuf::from(&second_zip_res[0].outputs[0]);
    assert_eq!(second_zip.file_name().unwrap().to_str().unwrap(), "note 2.zip");
    assert_eq!(sha256_file(&first_zip), first_zip_hash);
    assert_eq!(sha256_file(&note), note_hash);

    // 2. Single .zip refused for ZIP (must use UNZIP)
    let double_zip_err =
        convert_files(std::slice::from_ref(&first_zip), &["ZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(double_zip_err[0].error.is_some());

    // 3. Multi-file ZIP across distinct folders with colliding basenames -> `report.txt` & `report (2).txt`
    let folder_a = dir.path().join("folder_a");
    let folder_b = dir.path().join("folder_b");
    let folder_c = dir.path().join("folder_c");
    fs::create_dir_all(&folder_a).unwrap();
    fs::create_dir_all(&folder_b).unwrap();
    fs::create_dir_all(&folder_c).unwrap();
    let r_a = folder_a.join("report.txt");
    let r_b = folder_b.join("report.txt");
    let pic_c = folder_c.join("photo.png");
    fs::write(&r_a, b"alpha report").unwrap();
    fs::write(&r_b, b"beta report").unwrap();
    make_transparent_test_png(&pic_c);

    let batch_zip_res = convert_files(
        &[r_a.clone(), r_b.clone(), pic_c.clone()],
        &["ZIP".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(batch_zip_res[0].error.is_none(), "{:?}", batch_zip_res[0].error);
    let batch_zip = PathBuf::from(&batch_zip_res[0].outputs[0]);
    assert_eq!(batch_zip.file_name().unwrap().to_str().unwrap(), "report.zip");

    let mut zr = ZipArchive::new(File::open(&batch_zip).unwrap()).unwrap();
    assert_eq!(zr.len(), 3);
    let mut entry_contents = HashMap::new();
    for idx in 0..zr.len() {
        let mut e = zr.by_index(idx).unwrap();
        let mut data = Vec::new();
        e.read_to_end(&mut data).unwrap();
        entry_contents.insert(e.name().to_string(), data);
    }
    assert_eq!(entry_contents.get("report.txt").map(Vec::as_slice), Some(b"alpha report".as_slice()));
    assert_eq!(entry_contents.get("report (2).txt").map(Vec::as_slice), Some(b"beta report".as_slice()));
    assert!(entry_contents.contains_key("photo.png"));

    // 4. UNZIP nested folder with executable permissions + sibling collision (`bundle` & `bundle 2`)
    let bundle_zip = dir.path().join("bundle.zip");
    {
        let mut zw = ZipWriter::new(File::create(&bundle_zip).unwrap());
        zw.add_directory(
            "docs/",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
        zw.start_file(
            "docs/readme.txt",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
        zw.write_all(b"Hello bundle").unwrap();
        zw.start_file(
            "bin/run.sh",
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755),
        )
        .unwrap();
        zw.write_all(b"#!/bin/sh\necho ok\n").unwrap();
        zw.finish().unwrap();
    }

    let unzip1 =
        convert_files(std::slice::from_ref(&bundle_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(unzip1[0].error.is_none(), "{:?}", unzip1[0].error);
    let out_dir1 = PathBuf::from(&unzip1[0].outputs[0]);
    assert_eq!(out_dir1, dir.path().join("bundle"));
    assert_eq!(
        fs::read_to_string(out_dir1.join("docs/readme.txt")).unwrap(),
        "Hello bundle"
    );
    let script_mode = fs::metadata(out_dir1.join("bin/run.sh")).unwrap().permissions().mode();
    assert_ne!(script_mode & 0o111, 0, "executable bit should be preserved");

    let unzip2 =
        convert_files(std::slice::from_ref(&bundle_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(unzip2[0].error.is_none(), "{:?}", unzip2[0].error);
    let out_dir2 = PathBuf::from(&unzip2[0].outputs[0]);
    assert_eq!(out_dir2, dir.path().join("bundle 2"));
    assert_eq!(
        fs::read_to_string(out_dir1.join("docs/readme.txt")).unwrap(),
        "Hello bundle"
    );
    assert_eq!(
        fs::read_to_string(out_dir2.join("docs/readme.txt")).unwrap(),
        "Hello bundle"
    );

    // 5. Reject zip-slip traversal (`../escaped.txt` and `/tmp/abs.txt`)
    let slip_zip = dir.path().join("slip.zip");
    {
        let mut zw = ZipWriter::new(File::create(&slip_zip).unwrap());
        zw.start_file("../escaped.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"pwned").unwrap();
        zw.finish().unwrap();
    }
    let slip_res =
        convert_files(std::slice::from_ref(&slip_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(slip_res[0].error.is_some());
    assert!(!dir.path().join("escaped.txt").exists());
    assert!(!dir.path().join("slip").exists());

    let abs_zip = dir.path().join("abs.zip");
    {
        let mut zw = ZipWriter::new(File::create(&abs_zip).unwrap());
        zw.start_file("/tmp/abs_escaped.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"pwned").unwrap();
        zw.finish().unwrap();
    }
    let abs_res =
        convert_files(std::slice::from_ref(&abs_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(abs_res[0].error.is_some());

    // 6. Reject Unix symlink entry (`S_IFLNK = 0o120000`)
    let link_zip = dir.path().join("symlink.zip");
    {
        let mut zw = ZipWriter::new(File::create(&link_zip).unwrap());
        zw.add_symlink("leak", "/etc/passwd", SimpleFileOptions::default())
            .unwrap();
        zw.finish().unwrap();
    }
    let link_res =
        convert_files(std::slice::from_ref(&link_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(link_res[0].error.is_some());
    assert!(!dir.path().join("symlink").exists());

    // 7. Reject > MAX_CONTAINER_ENTRIES (4,096)
    let many_zip = dir.path().join("many.zip");
    {
        let mut zw = ZipWriter::new(File::create(&many_zip).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..=MAX_CONTAINER_ENTRIES {
            zw.start_file(format!("e{i}.txt"), opts).unwrap();
        }
        zw.finish().unwrap();
    }
    let many_res =
        convert_files(std::slice::from_ref(&many_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(many_res[0].error.is_some());
    assert!(!dir.path().join("many").exists());

    // 8. Reject cumulative > MAX_CONTAINER_EXPANDED_BYTES (256 MiB) compression bomb
    let bomb_zip = dir.path().join("bomb.zip");
    {
        let mut zw = ZipWriter::new(File::create(&bomb_zip).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let chunk = vec![0u8; 1024 * 1024];
        let half_limit_mib = (MAX_CONTAINER_EXPANDED_BYTES as usize / (1024 * 1024)) / 2 + 8;
        for part in ["part_a.bin", "part_b.bin"] {
            zw.start_file(part, opts).unwrap();
            for _ in 0..half_limit_mib {
                zw.write_all(&chunk).unwrap();
            }
        }
        zw.finish().unwrap();
    }
    let bomb_res =
        convert_files(std::slice::from_ref(&bomb_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(bomb_res[0].error.is_some());
    assert!(!dir.path().join("bomb").exists());

    // 8b. Also verify forged small header uncompressed_size cannot bypass cumulative actual-byte check
    let mut forged = fs::read(&bomb_zip).unwrap();
    let half_bytes = (((MAX_CONTAINER_EXPANDED_BYTES as usize / (1024 * 1024)) / 2 + 8) * 1024 * 1024) as u32;
    let half_le = half_bytes.to_le_bytes();
    let forged_le = 16u32.to_le_bytes();
    let mut patched_headers = 0usize;
    for idx in 0..forged.len().saturating_sub(30) {
        if &forged[idx..idx + 4] == b"PK\x03\x04" && forged[idx + 22..idx + 26] == half_le {
            forged[idx + 22..idx + 26].copy_from_slice(&forged_le);
            patched_headers += 1;
        } else if &forged[idx..idx + 4] == b"PK\x01\x02" && forged[idx + 24..idx + 28] == half_le {
            forged[idx + 24..idx + 28].copy_from_slice(&forged_le);
            patched_headers += 1;
        }
    }
    assert_eq!(patched_headers, 4, "expected 2 local + 2 central headers");
    let forged_zip = dir.path().join("forged_bomb.zip");
    fs::write(&forged_zip, &forged).unwrap();
    let forged_res =
        convert_files(std::slice::from_ref(&forged_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    let forged_err = forged_res[0].error.as_deref().unwrap_or("");
    assert!(
        forged_err.contains("256 MiB"),
        "expected 256 MiB bomb error for forged header bomb, got: {forged_err:?}"
    );
    assert!(!dir.path().join("forged_bomb").exists());

    // 8c. Zip directory entry marked via Unix S_IFDIR mode without trailing `/` extracts as dir cleanly
    let s_ifdir_zip = dir.path().join("unix_dir.zip");
    {
        let mut zw = ZipWriter::new(File::create(&s_ifdir_zip).unwrap());
        zw.start_file(
            "subdir",
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755),
        )
        .unwrap();
        zw.start_file("subdir/hello.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"inside unix S_IFDIR").unwrap();
        zw.finish().unwrap();
    }
    {
        let mut raw = fs::read(&s_ifdir_zip).unwrap();
        let mut patched = false;
        for idx in 0..raw.len().saturating_sub(52) {
            if &raw[idx..idx + 4] == b"PK\x01\x02" {
                let nlen = u16::from_le_bytes([raw[idx + 28], raw[idx + 29]]) as usize;
                if nlen == 6 && idx + 46 + nlen <= raw.len() && &raw[idx + 46..idx + 52] == b"subdir" {
                    let dir_mode = (0o040755u16).to_le_bytes();
                    raw[idx + 40..idx + 42].copy_from_slice(&dir_mode);
                    patched = true;
                }
            }
        }
        assert!(patched, "failed to locate central header for subdir");
        fs::write(&s_ifdir_zip, &raw).unwrap();
    }
    let s_ifdir_res =
        convert_files(std::slice::from_ref(&s_ifdir_zip), &["UNZIP".into()], &prefs, &cancel, None)
            .unwrap();
    assert!(s_ifdir_res[0].error.is_none(), "{:?}", s_ifdir_res[0].error);
    let s_ifdir_out = PathBuf::from(&s_ifdir_res[0].outputs[0]);
    assert!(s_ifdir_out.join("subdir").is_dir());
    assert_eq!(
        fs::read_to_string(s_ifdir_out.join("subdir/hello.txt")).unwrap(),
        "inside unix S_IFDIR"
    );

    assert_no_residual_staging(dir.path());
}

#[cfg(target_os = "macos")]
#[test]
fn vision_remove_bg_cuts_subject_and_rejects_blank_image() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    let src_cover = repo_root().join("docs/assets/flip-cover.png");
    let cover_png = dir.path().join("cover.png");
    fs::copy(&src_cover, &cover_png).unwrap();
    let cover_hash = sha256_file(&cover_png);

    let bg_res = convert_files(
        std::slice::from_ref(&cover_png),
        &["REMOVE_BG".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(bg_res[0].error.is_none(), "REMOVE_BG failed: {:?}", bg_res[0].error);
    let out_png = PathBuf::from(&bg_res[0].outputs[0]);
    assert_eq!(out_png.file_name().unwrap().to_str().unwrap(), "cover 2.png");
    assert_eq!(sha256_file(&cover_png), cover_hash);

    let rgba = image::open(&out_png).unwrap().to_rgba8();
    assert_eq!(rgba.dimensions(), image::image_dimensions(&cover_png).unwrap());
    let transparent_px = rgba.pixels().filter(|p| p[3] < 20).count();
    let opaque_px = rgba.pixels().filter(|p| p[3] > 200).count();
    assert!(transparent_px > 1000, "expected background transparency, got {transparent_px}");
    assert!(opaque_px > 1000, "expected foreground subject pixels, got {opaque_px}");

    // Solid uniform frame has no foreground subject and must fail cleanly without creating output
    let blank_png = dir.path().join("blank.png");
    let blank_img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(120, 90, Rgba([128, 128, 128, 255]));
    blank_img.save_with_format(&blank_png, ImageFormat::Png).unwrap();

    let blank_res = convert_files(
        std::slice::from_ref(&blank_png),
        &["REMOVE_BG".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    let blank_err = blank_res[0].error.as_deref().unwrap_or("");
    assert!(
        !blank_err.is_empty()
            && (blank_err.to_ascii_lowercase().contains("foreground")
                || blank_err.to_ascii_lowercase().contains("subject")),
        "unexpected blank REMOVE_BG error: {blank_err:?}"
    );
    assert!(!dir.path().join("blank 2.png").exists());

    // EXIF Orientation=6 JPEG normalizes upright before Vision mask generation
    let exif6_jpg = dir.path().join("cover_exif6.jpg");
    let mk_exif6 = dir.path().join("mk_exif6_bg.swift");
    fs::write(
        &mk_exif6,
        format!(
            r#"import Foundation
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers
let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: "{}") as CFURL, nil)!
let cg = CGImageSourceCreateImageAtIndex(src, 0, nil)!
let w = cg.width, h = cg.height
let cs = CGColorSpace(name: CGColorSpace.sRGB)!
let rot = CGContext(data: nil, width: h, height: w, bitsPerComponent: 8, bytesPerRow: 0, space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
rot.translateBy(x: CGFloat(h), y: 0)
rot.rotate(by: .pi / 2)
rot.draw(cg, in: CGRect(x: 0, y: 0, width: w, height: h))
let rotCg = rot.makeImage()!
let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: "{}") as CFURL, UTType.jpeg.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(dest, rotCg, [kCGImagePropertyOrientation: 6] as CFDictionary)
CGImageDestinationFinalize(dest)
"#,
            cover_png.display(),
            exif6_jpg.display()
        ),
    )
    .unwrap();
    assert!(Command::new("/usr/bin/swift").arg(&mk_exif6).status().unwrap().success());
    let exif6_res = convert_files(
        std::slice::from_ref(&exif6_jpg),
        &["REMOVE_BG".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(exif6_res[0].error.is_none(), "EXIF6 REMOVE_BG failed: {:?}", exif6_res[0].error);
    let exif6_out = PathBuf::from(&exif6_res[0].outputs[0]);
    let exif6_rgba = image::open(&exif6_out).unwrap().to_rgba8();
    assert_eq!(
        exif6_rgba.dimensions(),
        image::image_dimensions(&cover_png).unwrap(),
        "EXIF Orientation=6 REMOVE_BG output must be upright"
    );
    assert!(exif6_rgba.pixels().filter(|p| p[3] < 20).count() > 1000);

    assert_no_residual_staging(dir.path());
}

#[test]
fn optimize_pdf_shrinks_heavy_pdf_preserves_text_and_rejects_over_200_pages() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // 1. 2-page PDF with heavy uncompressed RGB images + selectable Helvetica text
    let heavy_pdf = dir.path().join("heavy.pdf");
    build_test_pdf(&heavy_pdf, 2, true);
    let heavy_len = fs::metadata(&heavy_pdf).unwrap().len();
    let heavy_hash = sha256_file(&heavy_pdf);
    assert!(heavy_len > 500_000, "expected uncompressed heavy PDF, got {heavy_len}");

    let opt_res = convert_files(
        std::slice::from_ref(&heavy_pdf),
        &["OPTIMIZE_PDF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(opt_res[0].error.is_none(), "OPTIMIZE_PDF failed: {:?}", opt_res[0].error);
    let out_pdf = PathBuf::from(&opt_res[0].outputs[0]);
    assert_eq!(out_pdf.file_name().unwrap().to_str().unwrap(), "heavy 2.pdf");
    assert_eq!(sha256_file(&heavy_pdf), heavy_hash);

    let out_bytes = fs::read(&out_pdf).unwrap();
    assert!(out_bytes.starts_with(b"%PDF-"));
    assert!(out_bytes.windows(5).any(|w| w == b"%%EOF"));
    assert!(
        (out_bytes.len() as u64) < heavy_len / 2,
        "expected Quartz OPTIMIZE_PDF size reduction (< {}), got {}",
        heavy_len / 2,
        out_bytes.len()
    );

    // Selectable vector text must still extract cleanly after optimization
    let txt_res = convert_files(
        std::slice::from_ref(&out_pdf),
        &["TXT".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(txt_res[0].error.is_none(), "TXT extract failed: {:?}", txt_res[0].error);
    let extracted = fs::read_to_string(&txt_res[0].outputs[0]).unwrap();
    assert!(
        extracted.contains("FLIP Selectable Marker Page 1")
            && extracted.contains("FLIP Selectable Marker Page 2"),
        "Optimized PDF lost selectable text:\n{extracted}"
    );

    // 2. Reject 201-page PDF cleanly with 200-page safety limit
    let pdf_201 = dir.path().join("too_many_pages.pdf");
    build_test_pdf(&pdf_201, 201, false);
    let over_res = convert_files(
        std::slice::from_ref(&pdf_201),
        &["OPTIMIZE_PDF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    let over_err = over_res[0].error.as_deref().unwrap_or("");
    assert!(
        over_err.contains("200"),
        "expected 200-page limit error, got: {over_err:?}"
    );
    assert!(!dir.path().join("too_many_pages 2.pdf").exists());

    // 3. Reject locked/encrypted PDF and preserve CropBox + Rotate 90 dimensions
    let locked_pdf = dir.path().join("locked_opt.pdf");
    let crop_rot_pdf = dir.path().join("crop_rot90.pdf");
    let crop_raw = build_single_page_pdf_bytes(
        "[0 0 600 800]",
        Some("[50 50 350 450]"),
        Some(90),
        "Helvetica",
        b"BT /F1 18 Tf 100 200 Td (CROP ROT90) Tj ET",
    );
    fs::write(&crop_rot_pdf, crop_raw).unwrap();

    #[cfg(target_os = "macos")]
    {
        let lock_script = dir.path().join("lock_opt_pdf.swift");
        fs::write(
            &lock_script,
            format!(
                r#"import Foundation
import PDFKit
let doc = PDFDocument(url: URL(fileURLWithPath: "{}"))!
doc.write(to: URL(fileURLWithPath: "{}"), withOptions: [.userPasswordOption: "secret", .ownerPasswordOption: "owner"])
"#,
                heavy_pdf.display(),
                locked_pdf.display()
            ),
        )
        .unwrap();
        assert!(Command::new("/usr/bin/swift").arg(&lock_script).status().unwrap().success());
    }
    #[cfg(not(target_os = "macos"))]
    {
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdfa-locked.pdf"),
            &locked_pdf,
        )
        .unwrap();
    }

    let locked_res = convert_files(
        std::slice::from_ref(&locked_pdf),
        &["OPTIMIZE_PDF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(
        locked_res[0]
            .error
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("password"),
        "expected password/encrypted error, got: {:?}",
        locked_res[0].error
    );

    let crop_opt_res = convert_files(
        std::slice::from_ref(&crop_rot_pdf),
        &["OPTIMIZE_PDF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(crop_opt_res[0].error.is_none(), "{:?}", crop_opt_res[0].error);
    let crop_opt_out = PathBuf::from(&crop_opt_res[0].outputs[0]);
    #[cfg(target_os = "macos")]
    {
        let check_crop = dir.path().join("check_crop_opt.swift");
        fs::write(
            &check_crop,
            format!(
                r#"import Foundation
import PDFKit
let doc = PDFDocument(url: URL(fileURLWithPath: "{}"))!
let page = doc.page(at: 0)!
let box = page.bounds(for: .cropBox)
// CropBox [50 50 350 450] is 300x400; rotated 90 degrees becomes 400x300
assert(abs(box.width - 400.0) < 2.0 && abs(box.height - 300.0) < 2.0, "unexpected cropped rotated bounds: \(box)")
assert((page.string ?? "").contains("CROP ROT90"), "lost text: \(page.string ?? "")")
print("CROP_ROT_OK")
"#,
                crop_opt_out.display()
            ),
        )
        .unwrap();
        let check_out = Command::new("/usr/bin/swift").arg(&check_crop).output().unwrap();
        assert!(
            check_out.status.success() && String::from_utf8_lossy(&check_out.stdout).contains("CROP_ROT_OK"),
            "CropBox/Rotate90 check failed: {}",
            String::from_utf8_lossy(&check_out.stderr)
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let info = Command::new("pdfinfo").arg(&crop_opt_out).output().unwrap();
        assert!(info.status.success());
        let info_txt = String::from_utf8_lossy(&info.stdout);
        assert!(info_txt.contains("400 x 300"), "unexpected CropBox/Rotate90 size:\n{info_txt}");
        let txt_out = Command::new("pdftotext").args([crop_opt_out.to_str().unwrap(), "-"]).output().unwrap();
        assert!(txt_out.status.success());
        assert!(String::from_utf8_lossy(&txt_out.stdout).contains("CROP ROT90"));
    }

    assert_no_residual_staging(dir.path());
}

#[cfg(target_os = "macos")]
fn write_pcm16_wav(path: &Path, sample_rate: u32, channels: u16, frames: usize) {
    let data_bytes = (frames * channels as usize * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate * channels as u32 * 2;
    let block_align = channels * 2;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let val = ((2.0 * std::f64::consts::PI * 440.0 * (i as f64) / (sample_rate as f64)).sin()
            * 14000.0) as i16;
        for _ in 0..channels {
            out.extend_from_slice(&val.to_le_bytes());
        }
    }
    fs::write(path, out).expect("write synthetic wav");
}

#[cfg(target_os = "macos")]
#[test]
fn native_zero_ffmpeg_audio_caf_and_flac_roundtrips() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut native_tools = detect_tools(Some(&prefs));
    native_tools.ffmpeg = None;
    native_tools.ffprobe = None;

    // 1. Standard 1s stereo WAV -> CAF -> WAV and WAV -> FLAC -> WAV (with tools.ffmpeg = None)
    let wav_1s = dir.path().join("tone_1s.wav");
    write_pcm16_wav(&wav_1s, 44100, 2, 44100);

    let out_caf = dir.path().join("tone_1s.caf");
    media::convert(&wav_1s, "CAF", &out_caf, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&out_caf, "CAF").unwrap();
    assert_eq!(&fs::read(&out_caf).unwrap()[0..4], b"caff");

    let caf_to_wav = dir.path().join("from_caf.wav");
    media::convert(&out_caf, "WAV", &caf_to_wav, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&caf_to_wav, "WAV").unwrap();

    let out_flac = dir.path().join("tone_1s.flac");
    media::convert(&wav_1s, "FLAC", &out_flac, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&out_flac, "FLAC").unwrap();
    let flac_bytes = fs::read(&out_flac).unwrap();
    assert_eq!(&flac_bytes[0..4], b"fLaC");
    assert!(flac_bytes.len() > 1000, "1s FLAC must contain real encoded frames");

    let flac_to_wav = dir.path().join("from_flac.wav");
    media::convert(&out_flac, "WAV", &flac_to_wav, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&flac_to_wav, "WAV").unwrap();

    // 2. Cross-conversions without FFmpeg: FLAC <-> CAF, M4A -> CAF/FLAC, AIFF -> CAF, ALAC -> CAF
    let flac_to_caf = dir.path().join("f2c.caf");
    media::convert(&out_flac, "CAF", &flac_to_caf, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&flac_to_caf, "CAF").unwrap();

    let caf_to_flac = dir.path().join("c2f.flac");
    media::convert(&out_caf, "FLAC", &caf_to_flac, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&caf_to_flac, "FLAC").unwrap();

    let out_m4a = dir.path().join("tone_1s.m4a");
    media::convert(&wav_1s, "M4A", &out_m4a, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&out_m4a, "M4A").unwrap();

    let m4a_to_caf = dir.path().join("m4a2c.caf");
    media::convert(&out_m4a, "CAF", &m4a_to_caf, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&m4a_to_caf, "CAF").unwrap();

    let m4a_to_flac = dir.path().join("m4a2f.flac");
    media::convert(&out_m4a, "FLAC", &m4a_to_flac, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&m4a_to_flac, "FLAC").unwrap();

    let out_aiff = dir.path().join("tone_1s.aiff");
    media::convert(&wav_1s, "AIFF", &out_aiff, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&out_aiff, "AIFF").unwrap();
    let aiff_to_caf = dir.path().join("aiff2c.caf");
    media::convert(&out_aiff, "CAF", &aiff_to_caf, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&aiff_to_caf, "CAF").unwrap();

    let out_alac = dir.path().join("tone_1s.alac");
    media::convert(&wav_1s, "ALAC", &out_alac, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&out_alac, "ALAC").unwrap();
    let alac_to_caf = dir.path().join("alac2c.caf");
    media::convert(&out_alac, "CAF", &alac_to_caf, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&alac_to_caf, "CAF").unwrap();

    let flac_to_m4a = dir.path().join("f2m.m4a");
    media::convert(&out_flac, "M4A", &flac_to_m4a, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&flac_to_m4a, "M4A").unwrap();

    let caf_to_m4a = dir.path().join("c2m.m4a");
    media::convert(&out_caf, "M4A", &caf_to_m4a, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&caf_to_m4a, "M4A").unwrap();

    let flac_to_alac = dir.path().join("f2alac.alac");
    media::convert(&out_flac, "ALAC", &flac_to_alac, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&flac_to_alac, "ALAC").unwrap();

    let alac_to_flac = dir.path().join("alac2f.flac");
    media::convert(&out_alac, "FLAC", &alac_to_flac, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&alac_to_flac, "FLAC").unwrap();

    let alac_to_m4a = dir.path().join("alac2m.m4a");
    media::convert(&out_alac, "M4A", &alac_to_m4a, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&alac_to_m4a, "M4A").unwrap();
    let m4a_from_alac_to_wav = dir.path().join("alac_m4a_back.wav");
    media::convert(&alac_to_m4a, "WAV", &m4a_from_alac_to_wav, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&m4a_from_alac_to_wav, "WAV").unwrap();

    // 3. Short audio fixture (< 4608 frames, e.g. flip-tick.wav = 1764 frames) still produces valid FLAC & CAF
    let tick_wav = repo_root().join("src-tauri/resources/flip-tick.wav");
    let tick_flac = dir.path().join("tick.flac");
    media::convert(&tick_wav, "FLAC", &tick_flac, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&tick_flac, "FLAC").unwrap();
    let tick_back = dir.path().join("tick_back.wav");
    media::convert(&tick_flac, "WAV", &tick_back, &native_tools, &cancel, &|_| {}).unwrap();
    validate_output(&tick_back, "WAV").unwrap();

    // 4. Reject header-only 42-byte FLAC in validate_output
    let broken_flac = dir.path().join("broken_42b.flac");
    fs::write(&broken_flac, vec![b'f', b'L', b'a', b'C', 0, 0, 0, 34]).unwrap();
    assert!(validate_output(&broken_flac, "FLAC").is_err());

    // 5. MP3/OGG/OPUS outputs remain FFmpeg-gated when tools.ffmpeg = None
    for gated in ["MP3", "OGG", "OPUS"] {
        let out_gated = dir.path().join(format!("gated.{}", gated.to_ascii_lowercase()));
        let err = media::convert(&wav_1s, gated, &out_gated, &native_tools, &cancel, &|_| {}).unwrap_err();
        assert!(
            matches!(err, EngineError::Unsupported(_)),
            "expected Unsupported for {gated} without FFmpeg, got {err:?}"
        );
    }

    let ogg_stub = dir.path().join("clip.ogg");
    fs::write(&ogg_stub, b"OggS").unwrap();
    let ogg_err = media::convert(
        &ogg_stub,
        "WAV",
        &dir.path().join("ogg.wav"),
        &native_tools,
        &cancel,
        &|_| {},
    )
    .unwrap_err();
    assert!(matches!(ogg_err, EngineError::Unsupported(_)));
}

#[test]
fn native_zero_pandoc_fb2_and_rst_matrix_and_tool_disable_overrides() {
    let dir = tempdir().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));

    // Force zero-Pandoc / zero-FFmpeg mode via preference "none" / "disabled" overrides
    let prefs = AppPreferences {
        pandoc_path: Some("none".to_string()),
        ffmpeg_path: Some("disabled".to_string()),
        ..Default::default()
    };

    let tools = detect_tools(Some(&prefs));
    assert!(tools.pandoc.is_none(), "pandoc override 'none' must disable Pandoc");
    assert!(tools.ffmpeg.is_none(), "ffmpeg override 'disabled' must disable FFmpeg");
    assert!(tools.ffprobe.is_none(), "disabled FFmpeg must also disable ffprobe");

    let md_src = dir.path().join("zero_pandoc_story.md");
    let md_content = r#"# Zero Pandoc Guide

Welcome to **native** *pure-Rust* docs with `inline_code()` and [Example](https://example.com).

> Always keep plain text fidelity intact.

- First point
- Second point

```rust
fn verify() {
    let a = 1;

    let b = 2;
}
```
"#;
    fs::write(&md_src, md_content).unwrap();

    // MD -> FB2 -> TXT (zero Pandoc)
    let md_to_fb2 = convert_files(
        std::slice::from_ref(&md_src),
        &["FB2".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(md_to_fb2[0].error.is_none(), "MD->FB2 error: {:?}", md_to_fb2[0].error);
    let fb2_path = PathBuf::from(&md_to_fb2[0].outputs[0]);
    assert!(validate_output(&fb2_path, "FB2").is_ok());
    let fb2_raw = fs::read_to_string(&fb2_path).unwrap();
    assert!(fb2_raw.contains("<FictionBook"), "fb2 missing FictionBook root");
    assert!(fb2_raw.contains("<p><code>fn verify() {</code></p>"));
    assert!(fb2_raw.contains("<p><code>    let b = 2;</code></p>"));

    let fb2_to_txt = convert_files(
        std::slice::from_ref(&fb2_path),
        &["TXT".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(fb2_to_txt[0].error.is_none(), "FB2->TXT error: {:?}", fb2_to_txt[0].error);
    let fb2_txt = fs::read_to_string(&fb2_to_txt[0].outputs[0]).unwrap();
    assert!(fb2_txt.contains("Zero Pandoc Guide"), "fb2_txt={fb2_txt}");
    assert!(fb2_txt.contains("let b = 2;"), "fb2_txt={fb2_txt}");
    assert!(
        fb2_txt.contains("Always keep plain text fidelity intact."),
        "fb2_txt={fb2_txt}"
    );

    // FB2 -> EPUB (zero Pandoc)
    let fb2_to_epub = convert_files(
        std::slice::from_ref(&fb2_path),
        &["EPUB".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(fb2_to_epub[0].error.is_none(), "FB2->EPUB error: {:?}", fb2_to_epub[0].error);
    let epub_path = PathBuf::from(&fb2_to_epub[0].outputs[0]);
    assert!(validate_output(&epub_path, "EPUB").is_ok());

    // MD -> RST -> HTML -> TXT (zero Pandoc)
    let md_to_rst = convert_files(
        std::slice::from_ref(&md_src),
        &["RST".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(md_to_rst[0].error.is_none(), "MD->RST error: {:?}", md_to_rst[0].error);
    let rst_path = PathBuf::from(&md_to_rst[0].outputs[0]);
    assert!(validate_output(&rst_path, "RST").is_ok());
    let rst_raw = fs::read_to_string(&rst_path).unwrap();
    assert!(rst_raw.contains("Zero Pandoc Guide\n================="), "rst={rst_raw}");
    assert!(rst_raw.contains("**native**"), "rst={rst_raw}");
    assert!(rst_raw.contains("`Example <https://example.com>`_"), "rst={rst_raw}");

    let rst_to_html = convert_files(
        std::slice::from_ref(&rst_path),
        &["HTML".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(rst_to_html[0].error.is_none(), "RST->HTML error: {:?}", rst_to_html[0].error);
    let html_path = PathBuf::from(&rst_to_html[0].outputs[0]);
    let html_raw = fs::read_to_string(&html_path).unwrap();
    assert!(html_raw.contains("<h1>Zero Pandoc Guide</h1>"), "html={html_raw}");
    assert!(html_raw.contains("<strong>native</strong>"), "html={html_raw}");

    let html_to_txt = convert_files(
        std::slice::from_ref(&html_path),
        &["TXT".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(html_to_txt[0].error.is_none());
    let rst_txt = fs::read_to_string(&html_to_txt[0].outputs[0]).unwrap();
    assert!(rst_txt.contains("Zero Pandoc Guide"), "rst_txt={rst_txt}");
    assert!(rst_txt.contains("let a = 1;"), "rst_txt={rst_txt}");

    // RST -> PDF & PDF -> FB2 / RST without Pandoc
    let rst_to_pdf = convert_files(
        std::slice::from_ref(&rst_path),
        &["PDF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(rst_to_pdf[0].error.is_none(), "RST->PDF error: {:?}", rst_to_pdf[0].error);
    let pdf_path = PathBuf::from(&rst_to_pdf[0].outputs[0]);
    assert!(validate_output(&pdf_path, "PDF").is_ok());

    let pdf_to_fb2_rst = convert_files(
        std::slice::from_ref(&pdf_path),
        &["FB2".into(), "RST".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    for r in &pdf_to_fb2_rst {
        assert!(r.error.is_none(), "PDF->{} error: {:?}", r.format, r.error);
    }

    // CLI subprocess test with FLIP_DISABLE_PANDOC=1 & FLIP_DISABLE_FFMPEG=1
    let cli_home = tempdir().unwrap();
    let cli_bin = env!("CARGO_BIN_EXE_flip");
    let cli_md = dir.path().join("cli_story.md");
    fs::write(&cli_md, "# CLI Test\n\nBody paragraph.\n").unwrap();

    let cli_out = std::process::Command::new(cli_bin)
        .args(["convert", cli_md.to_str().unwrap(), "--to", "fb2,rst"])
        .env("HOME", cli_home.path())
        .env("FLIP_DISABLE_PANDOC", "1")
        .env("FLIP_DISABLE_FFMPEG", "1")
        .output()
        .unwrap();
    assert!(
        cli_out.status.success(),
        "CLI convert with disabled pandoc/ffmpeg failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert!(dir.path().join("cli_story.fb2").is_file());
    assert!(dir.path().join("cli_story.rst").is_file());

    // FLIP_DISABLE_FFMPEG=1 blocks FFmpeg-only formats cleanly even if Homebrew ffmpeg exists
    let tick_wav = repo_root().join("src-tauri/resources/flip-tick.wav");
    let wav_copy = dir.path().join("tone_disable_check.wav");
    fs::copy(&tick_wav, &wav_copy).unwrap();
    let cli_ffmpeg_disabled = std::process::Command::new(cli_bin)
        .args(["convert", wav_copy.to_str().unwrap(), "--to", "mp3"])
        .env("HOME", cli_home.path())
        .env("FLIP_DISABLE_FFMPEG", "1")
        .output()
        .unwrap();
    assert!(
        !cli_ffmpeg_disabled.status.success(),
        "Expected MP3 conversion to fail when FLIP_DISABLE_FFMPEG=1"
    );
}

#[test]
fn zero_pandoc_full_fb2_rst_matrix_across_docs_and_images() {
    let dir = tempdir().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let prefs = AppPreferences {
        pandoc_path: Some("none".to_string()),
        ..AppPreferences::default()
    };
    assert!(
        detect_tools(Some(&prefs)).pandoc.is_none(),
        "pandoc_path=\"none\" must disable pandoc cleanly"
    );

    let seed_md = dir.path().join("matrix_seed.md");
    fs::write(
        &seed_md,
        "# Matrix Story\n\nNative pure-Rust body with **emphasis** and `snippet()`.\n",
    )
    .unwrap();
    let seed_conv = convert_files(
        std::slice::from_ref(&seed_md),
        &["FB2".into(), "RST".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(seed_conv.iter().all(|r| r.error.is_none()));
    let fb2_src = PathBuf::from(&seed_conv[0].outputs[0]);
    let rst_src = PathBuf::from(&seed_conv[1].outputs[0]);

    // 1) Full native FB2 -> PDF, DOCX, ODT, RTF, HTML, MD, RST, PNG, JPG, WEBP (and HEIC if supported)
    let mut fb2_targets: Vec<String> = [
        "PDF", "ODT", "HTML", "MD", "RST", "PNG", "JPG", "WEBP",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    // This test forces pandoc off; on Linux the FB2->DOCX/RTF edges need it
    // (LibreOffice has no HTML->DOCX/RTF export filters), so gate them out.
    if html_doc_writer_available() {
        fb2_targets.insert(1, "DOCX".into());
        fb2_targets.insert(3, "RTF".into());
    }
    if heic_encode_available() {
        fb2_targets.push("HEIC".to_string());
    }
    let fb2_results = convert_files(
        std::slice::from_ref(&fb2_src),
        &fb2_targets,
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    let mut artifact_by_fmt: HashMap<String, PathBuf> = HashMap::new();
    for res in &fb2_results {
        assert!(
            res.error.is_none(),
            "FB2->{} failed: {:?}",
            res.format,
            res.error
        );
        assert!(
            !res.outputs.is_empty(),
            "FB2->{} produced no output files",
            res.format
        );
        for out_str in &res.outputs {
            let p = PathBuf::from(out_str);
            assert!(
                validate_output(&p, &res.format).is_ok(),
                "validate_output failed for FB2->{} at {}",
                res.format,
                p.display()
            );
        }
        artifact_by_fmt.insert(res.format.clone(), PathBuf::from(&res.outputs[0]));
    }

    // 2) Full native RST -> FB2, DOCX, ODT, RTF, EPUB, MD, TXT, PNG
    let rst_targets: Vec<&str> = if html_doc_writer_available() {
        vec!["FB2", "DOCX", "ODT", "RTF", "EPUB", "MD", "TXT", "PNG"]
    } else {
        vec!["FB2", "ODT", "EPUB", "MD", "TXT", "PNG"]
    };
    let rst_results = convert_files(
        std::slice::from_ref(&rst_src),
        &rst_targets.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    for res in &rst_results {
        assert!(
            res.error.is_none(),
            "RST->{} failed: {:?}",
            res.format,
            res.error
        );
        assert!(
            !res.outputs.is_empty(),
            "RST->{} produced no output files",
            res.format
        );
        for out_str in &res.outputs {
            let p = PathBuf::from(out_str);
            assert!(
                validate_output(&p, &res.format).is_ok(),
                "validate_output failed for RST->{} at {}",
                res.format,
                p.display()
            );
        }
    }

    // 3) DOCX / RTF / ODT / HTML / EPUB -> FB2 & RST
    let epub_seed = convert_files(
        std::slice::from_ref(&seed_md),
        &["EPUB".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    let epub_path = PathBuf::from(&epub_seed[0].outputs[0]);
    let mut doc_inputs = vec![
        artifact_by_fmt.get("ODT").unwrap().clone(),
        artifact_by_fmt.get("HTML").unwrap().clone(),
        epub_path,
    ];
    if html_doc_writer_available() {
        doc_inputs.insert(0, artifact_by_fmt.get("DOCX").unwrap().clone());
        doc_inputs.insert(1, artifact_by_fmt.get("RTF").unwrap().clone());
    }
    for doc_in in &doc_inputs {
        let out_dir = tempdir().unwrap();
        let staged_in = out_dir.path().join(doc_in.file_name().unwrap());
        fs::copy(doc_in, &staged_in).unwrap();
        let res = convert_files(
            std::slice::from_ref(&staged_in),
            &["FB2".into(), "RST".into()],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        for item in &res {
            assert!(
                item.error.is_none(),
                "{} -> {} failed: {:?}",
                doc_in.display(),
                item.format,
                item.error
            );
            let out_p = PathBuf::from(&item.outputs[0]);
            assert!(validate_output(&out_p, &item.format).is_ok());
            let content = fs::read_to_string(&out_p).unwrap();
            assert!(
                content.contains("Matrix Story") || content.contains("pure-Rust"),
                "Missing expected prose in {} -> {}: {}",
                doc_in.display(),
                item.format,
                content
            );
        }
    }
}

#[test]
fn pandoc_preference_fallback_and_cancel_propagation() {
    let dir = tempdir().unwrap();
    let src_md = dir.path().join("mock_src.md");
    fs::write(&src_md, "# Mock Title\n\nNative fallback body.\n").unwrap();

    // 1) Mock Pandoc succeeding -> preferred over native Rust
    let ok_script = dir.path().join("mock-pandoc-ok.sh");
    fs::write(
        &ok_script,
        r#"#!/bin/sh
OUT=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o|--output) OUT="$2"; shift 2 ;;
    --output=*) OUT="${1#--output=}"; shift ;;
    *) shift ;;
  esac
done
cat > "$OUT" << 'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0">
  <body><section><p>MOCK_PANDOC_USED</p></section></body>
</FictionBook>
EOF
"#,
    )
    .unwrap();
    fs::set_permissions(&ok_script, fs::Permissions::from_mode(0o755)).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let prefs_ok = AppPreferences {
        pandoc_path: Some(ok_script.to_string_lossy().into_owned()),
        ..AppPreferences::default()
    };
    let tools_ok = detect_tools(Some(&prefs_ok));
    assert!(tools_ok.pandoc.is_some());

    let res_ok = convert_files(
        std::slice::from_ref(&src_md),
        &["FB2".into()],
        &prefs_ok,
        &cancel,
        None,
    )
    .unwrap();
    assert!(res_ok[0].error.is_none());
    let out_ok = fs::read_to_string(&res_ok[0].outputs[0]).unwrap();
    assert!(out_ok.contains("MOCK_PANDOC_USED"), "out_ok={out_ok}");

    // 2) Mock Pandoc failing -> falls back cleanly to native Rust writer
    let fail_script = dir.path().join("mock-pandoc-fail.sh");
    fs::write(&fail_script, "#!/bin/sh\necho 'mock pandoc boom' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&fail_script, fs::Permissions::from_mode(0o755)).unwrap();

    let fail_dir = tempdir().unwrap();
    let fail_src_md = fail_dir.path().join("mock_src.md");
    fs::copy(&src_md, &fail_src_md).unwrap();
    let prefs_fail = AppPreferences {
        pandoc_path: Some(fail_script.to_string_lossy().into_owned()),
        ..AppPreferences::default()
    };
    let res_fail = convert_files(
        std::slice::from_ref(&fail_src_md),
        &["FB2".into(), "RST".into()],
        &prefs_fail,
        &cancel,
        None,
    )
    .unwrap();
    for item in &res_fail {
        assert!(item.error.is_none(), "fallback failed: {:?}", item.error);
        let body = fs::read_to_string(&item.outputs[0]).unwrap();
        assert!(body.contains("Native fallback body."), "body={body}");
    }

    // 3) Cancelled while Pandoc is executing -> must propagate cancellation without falling back
    let slow_script = dir.path().join("mock-pandoc-slow.sh");
    fs::write(&slow_script, "#!/bin/sh\nsleep 2\nexit 0\n").unwrap();
    fs::set_permissions(&slow_script, fs::Permissions::from_mode(0o755)).unwrap();

    let cancel_dir = tempdir().unwrap();
    let cancel_src_md = cancel_dir.path().join("mock_src.md");
    fs::copy(&src_md, &cancel_src_md).unwrap();
    let prefs_cancel = AppPreferences {
        pandoc_path: Some(slow_script.to_string_lossy().into_owned()),
        ..AppPreferences::default()
    };
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel_flag);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(90));
        cancel_trigger.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let res_cancel = convert_files(
        std::slice::from_ref(&cancel_src_md),
        &["FB2".into()],
        &prefs_cancel,
        &cancel_flag,
        None,
    );
    match res_cancel {
        Err(EngineError::Cancelled) => {}
        Ok(items) => {
            let err_msg = items[0].error.as_deref().unwrap_or("");
            assert!(
                err_msg.to_ascii_lowercase().contains("cancel"),
                "Expected cancel error, got items={items:?}"
            );
        }
        Err(other) => panic!("Unexpected error on cancel: {other:?}"),
    }
}

#[test]
fn svg_input_rasterization_ico_output_and_animate_gif_batch() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // 1) SVG input rasterization across all image targets (PNG, JPG, WEBP, HEIC, PDF, BMP, TIFF, GIF, ICO, ICNS, TXT)
    let has_svg = svg_rasterizer_available();
    let svg_path = dir.path().join("badge.svg");
    let mut svg_webp_out: Option<PathBuf> = None;
    if has_svg {
        fs::write(
            &svg_path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="200" viewBox="0 0 400 200">
  <rect x="16" y="16" width="368" height="168" rx="18" fill="#1d4ed8"/>
  <text x="200" y="114" font-family="Helvetica, Arial, sans-serif" font-size="44" font-weight="bold" fill="#ffffff" text-anchor="middle">FLIP SVG</text>
</svg>"##,
        )
        .unwrap();

        let mut svg_targets: Vec<String> = [
            "PNG", "JPG", "WEBP", "PDF", "BMP", "TIFF", "GIF", "ICO", "ICNS", "TXT",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if heic_encode_available() {
            svg_targets.push("HEIC".to_string());
        }

        let svg_res = convert_files(
            std::slice::from_ref(&svg_path),
            &svg_targets,
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        for item in &svg_res {
            assert!(
                item.error.is_none(),
                "SVG -> {} failed: {:?}",
                item.format,
                item.error
            );
            assert_eq!(item.outputs.len(), 1);
            let out_p = PathBuf::from(&item.outputs[0]);
            assert!(
                validate_output(&out_p, &item.format).is_ok(),
                "validate_output failed for SVG -> {}",
                item.format
            );
        }

        svg_webp_out = Some(PathBuf::from(
            &svg_res.iter().find(|r| r.format == "WEBP").unwrap().outputs[0],
        ));
        let svg_png = PathBuf::from(&svg_res.iter().find(|r| r.format == "PNG").unwrap().outputs[0]);
        let svg_png_img = image::open(&svg_png).unwrap();
        assert_eq!(svg_png_img.dimensions(), (1024, 512));
        // Transparent corner outside rx=18 rect
        assert_eq!(svg_png_img.get_pixel(0, 0)[3], 0);

        let svg_txt = PathBuf::from(&svg_res.iter().find(|r| r.format == "TXT").unwrap().outputs[0]);
        let ocr_text = fs::read_to_string(&svg_txt).unwrap();
        assert!(
            ocr_text.to_ascii_uppercase().contains("FLIP")
                || ocr_text.to_ascii_uppercase().contains("SVG"),
            "SVG OCR missed text: {ocr_text}"
        );

        // ViewBox-only SVG (without width/height attributes) -> PNG & ICO
        let vb_svg = dir.path().join("viewbox_only.svg");
        fs::write(
            &vb_svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 200"><rect x="0" y="0" width="400" height="200" fill="#10b981"/></svg>"##,
        )
        .unwrap();
        let vb_res = convert_files(
            std::slice::from_ref(&vb_svg),
            &["PNG".into(), "ICO".into()],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        assert!(vb_res.iter().all(|r| r.error.is_none()), "viewBox-only SVG failed: {vb_res:?}");
        let vb_png = image::open(&vb_res.iter().find(|r| r.format == "PNG").unwrap().outputs[0]).unwrap();
        assert_eq!(vb_png.dimensions(), (1024, 512));
        let vb_ico = image::open(&vb_res.iter().find(|r| r.format == "ICO").unwrap().outputs[0]).unwrap();
        assert_eq!(vb_ico.dimensions(), (256, 256));

        // SVG LFI blocking: external file:// <image href> and CSS url(file://) must be neutralized while #id fragments keep working
        let secret_png = dir.path().join("secret_blue.png");
        let secret_buf: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(128, 128, Rgba([0, 0, 255, 255]));
        secret_buf.save_with_format(&secret_png, ImageFormat::Png).unwrap();
        let lfi_svg = dir.path().join("lfi_probe.svg");
        fs::write(
            &lfi_svg,
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="200" height="200">
  <defs>
    <linearGradient id="safeGrad"><stop offset="0%" stop-color="#22c55e"/><stop offset="100%" stop-color="#16a34a"/></linearGradient>
    <rect id="safeRect" x="0" y="0" width="200" height="200" fill="url(#safeGrad)"/>
  </defs>
  <use href="#safeRect"/>
  <image href="file://{}" x="0" y="0" width="200" height="200"/>
  <image xlink:href="file://{}" x="0" y="0" width="200" height="200"/>
</svg>"##,
                secret_png.display(),
                secret_png.display(),
            ),
        )
        .unwrap();
        let lfi_res = convert_files(std::slice::from_ref(&lfi_svg), &["PNG".into()], &prefs, &cancel, None).unwrap();
        assert!(lfi_res[0].error.is_none(), "LFI SVG failed: {:?}", lfi_res[0].error);
        let lfi_img = image::open(&lfi_res[0].outputs[0]).unwrap();
        let mid_px = lfi_img.get_pixel(512, 512);
        assert!(mid_px[1] > 120 && mid_px[2] < 120, "SVG LFI leaked secret blue image or broke #safeGrad: {mid_px:?}");
    }

    // Corrupt SVG must fail cleanly without leaving an output file
    let bad_svg = dir.path().join("corrupt.svg");
    fs::write(&bad_svg, "not an svg at all").unwrap();
    let bad_svg_res = convert_files(
        std::slice::from_ref(&bad_svg),
        &["PNG".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(bad_svg_res[0].error.is_some());
    assert!(!dir.path().join("corrupt.png").exists());

    // SVG -> REMOVE_BG with embedded safe data:image/png;base64 subject
    #[cfg(target_os = "macos")]
    {
        let cover_bytes = fs::read(repo_root().join("docs/assets/flip-cover.png")).unwrap();
        let b64_chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut cover_b64 = String::with_capacity(cover_bytes.len().div_ceil(3) * 4);
        for chunk in cover_bytes.chunks(3) {
            let b0 = chunk[0] as usize;
            let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
            let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
            cover_b64.push(b64_chars[b0 >> 2] as char);
            cover_b64.push(b64_chars[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
            cover_b64.push(if chunk.len() > 1 { b64_chars[((b1 & 0x0f) << 2) | (b2 >> 6)] as char } else { '=' });
            cover_b64.push(if chunk.len() > 2 { b64_chars[b2 & 0x3f] as char } else { '=' });
        }
        let subject_svg = dir.path().join("subject.svg");
        fs::write(
            &subject_svg,
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512"><rect width="512" height="512" fill="#f8fafc"/><image href="data:image/png;base64,{cover_b64}" x="64" y="64" width="384" height="384"/></svg>"##
            ),
        )
        .unwrap();
        let svg_rmbg = convert_files(
            std::slice::from_ref(&subject_svg),
            &["REMOVE_BG".into()],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        assert!(svg_rmbg[0].error.is_none(), "SVG -> REMOVE_BG failed: {:?}", svg_rmbg[0].error);
        let rmbg_out = PathBuf::from(&svg_rmbg[0].outputs[0]);
        assert!(validate_output(&rmbg_out, "REMOVE_BG").is_ok());
        assert_eq!(image::open(&rmbg_out).unwrap().get_pixel(0, 0)[3], 0);
    }

    // 2) ICO output sizing, aspect-fit square RGBA padding, header magic, and .ico -> .png roundtrip
    let wide_png = dir.path().join("wide.png");
    let wide_buf: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(512, 256, Rgba([240, 60, 40, 255]));
    wide_buf.save_with_format(&wide_png, ImageFormat::Png).unwrap();

    let small_png = dir.path().join("small.png");
    let small_buf: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(80, 60, Rgba([20, 180, 90, 255]));
    small_buf.save_with_format(&small_png, ImageFormat::Png).unwrap();

    let ico_wide_res = convert_files(
        std::slice::from_ref(&wide_png),
        &["ICO".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(ico_wide_res[0].error.is_none(), "{:?}", ico_wide_res[0].error);
    let wide_ico = PathBuf::from(&ico_wide_res[0].outputs[0]);
    let wide_hdr = fs::read(&wide_ico).unwrap();
    assert_eq!(&wide_hdr[..4], &[0x00, 0x00, 0x01, 0x00]);
    let wide_ico_img = image::open(&wide_ico).unwrap();
    assert_eq!(wide_ico_img.dimensions(), (256, 256));
    assert_eq!(wide_ico_img.get_pixel(0, 0)[3], 0, "top padding must be transparent");
    assert_eq!(wide_ico_img.get_pixel(128, 128)[3], 255, "center pixel must be opaque");

    // Roundtrip .ico -> .png
    let ico_to_png = convert_files(
        std::slice::from_ref(&wide_ico),
        &["PNG".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(ico_to_png[0].error.is_none(), "{:?}", ico_to_png[0].error);
    assert_eq!(
        image::open(&ico_to_png[0].outputs[0]).unwrap().dimensions(),
        (256, 256)
    );

    let ico_small_res = convert_files(
        std::slice::from_ref(&small_png),
        &["ICO".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(ico_small_res[0].error.is_none());
    let small_ico_img = image::open(&ico_small_res[0].outputs[0]).unwrap();
    assert_eq!(small_ico_img.dimensions(), (80, 80));
    assert_eq!(small_ico_img.get_pixel(0, 0)[3], 0);
    assert_eq!(small_ico_img.get_pixel(40, 40)[3], 255);

    // 3) Multi-image ANIMATE_GIF batch action (mixed PNG + SVG + oversized 800x400)
    let large_png = dir.path().join("frame_large.png");
    let large_buf: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(800, 400, Rgba([10, 140, 220, 255]));
    large_buf.save_with_format(&large_png, ImageFormat::Png).unwrap();

    let middle_frame = if has_svg { svg_path.clone() } else { wide_png.clone() };
    let anim_sources = vec![large_png.clone(), middle_frame, small_png.clone()];
    let anim_res = convert_files(&anim_sources, &["ANIMATE_GIF".into()], &prefs, &cancel, None).unwrap();
    assert!(anim_res[0].error.is_none(), "{:?}", anim_res[0].error);
    let anim_gif = PathBuf::from(&anim_res[0].outputs[0]);
    assert_eq!(anim_gif.file_name().unwrap().to_str().unwrap(), "frame_large.gif");

    let decoder = GifDecoder::new(std::io::BufReader::new(File::open(&anim_gif).unwrap())).unwrap();
    let frames = decoder.into_frames().collect_frames().unwrap();
    assert_eq!(frames.len(), 3);
    for frame in &frames {
        let (fw, fh) = frame.buffer().dimensions();
        assert!(fw <= 640 && fh <= 640, "GIF frame exceeded 640px: {fw}x{fh}");
        assert_eq!(frame.delay().numer_denom_ms(), (400, 1));
    }
    let anim_bytes = fs::read(&anim_gif).unwrap();
    assert!(anim_bytes.windows(11).any(|w| w == b"NETSCAPE2.0"), "animated GIF must encode infinite loop");
    assert!(anim_bytes.ends_with(&[0x3B]), "animated GIF must end with trailer");

    // WebP -> ICO conversion check
    let svg_webp = match svg_webp_out {
        Some(p) => p,
        None => {
            let webp_gen = convert_files(
                std::slice::from_ref(&wide_png),
                &["WEBP".into()],
                &prefs,
                &cancel,
                None,
            )
            .unwrap();
            assert!(webp_gen[0].error.is_none(), "{:?}", webp_gen[0].error);
            PathBuf::from(&webp_gen[0].outputs[0])
        }
    };
    let webp_to_ico = convert_files(
        std::slice::from_ref(&svg_webp),
        &["ICO".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(webp_to_ico[0].error.is_none(), "WEBP -> ICO failed: {:?}", webp_to_ico[0].error);
    assert!(validate_output(Path::new(&webp_to_ico[0].outputs[0]), "ICO").is_ok());

    // Second run must create non-overwriting `frame_large 2.gif`
    let anim_res2 = convert_files(&anim_sources, &["ANIMATE_GIF".into()], &prefs, &cancel, None).unwrap();
    assert!(anim_res2[0].error.is_none());
    let anim_gif2 = PathBuf::from(&anim_res2[0].outputs[0]);
    assert_eq!(anim_gif2.file_name().unwrap().to_str().unwrap(), "frame_large 2.gif");

    // Single image rejects ANIMATE_GIF cleanly
    let single_anim = convert_files(
        std::slice::from_ref(&small_png),
        &["ANIMATE_GIF".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(single_anim[0].error.is_some());

    // Pre-cancelled ANIMATE_GIF returns EngineError::Cancelled
    let precancel = Arc::new(AtomicBool::new(true));
    let cancel_res = convert_files(&anim_sources, &["ANIMATE_GIF".into()], &prefs, &precancel, None);
    assert!(matches!(cancel_res, Err(EngineError::Cancelled)));
}

#[test]
fn xlsx_bidirectional_spreadsheet_sparse_cells_and_container_bomb() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // 1. CSV -> XLSX -> JSON roundtrip
    let csv_path = dir.path().join("team.csv");
    fs::write(
        &csv_path,
        "name,score,active,note\nMarco,95,true,\"hello, world\"\nGiulia,88.5,false,cafè\n",
    )
    .unwrap();
    let csv_hash = sha256_file(&csv_path);

    let csv_to_xlsx = convert_files(
        std::slice::from_ref(&csv_path),
        &["XLSX".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(csv_to_xlsx[0].error.is_none(), "{:?}", csv_to_xlsx[0].error);
    let xlsx_from_csv = PathBuf::from(&csv_to_xlsx[0].outputs[0]);
    assert!(validate_output(&xlsx_from_csv, "XLSX").is_ok());

    let xlsx_to_json = convert_files(
        std::slice::from_ref(&xlsx_from_csv),
        &["JSON".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(xlsx_to_json[0].error.is_none(), "{:?}", xlsx_to_json[0].error);
    let parsed_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&xlsx_to_json[0].outputs[0]).unwrap()).unwrap();
    let arr = parsed_json.as_array().expect("JSON array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "Marco");
    assert_eq!(arr[0]["score"], 95);
    assert_eq!(arr[0]["active"], true);
    assert_eq!(arr[0]["note"], "hello, world");
    assert_eq!(arr[1]["name"], "Giulia");
    assert_eq!(arr[1]["score"], 88.5);
    assert_eq!(arr[1]["active"], false);
    assert_eq!(arr[1]["note"], "cafè");

    // 2. JSON -> XLSX -> CSV / MD / HTML / PDF
    let json_path = dir.path().join("records.json");
    fs::write(
        &json_path,
        r#"[
          {"id": 1, "title": "Alpha", "meta": {"owner": "Ada"}},
          {"id": 2, "title": "Beta", "meta": {"owner": "Lin"}}
        ]"#,
    )
    .unwrap();
    let json_to_xlsx = convert_files(
        std::slice::from_ref(&json_path),
        &["XLSX".into()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(json_to_xlsx[0].error.is_none());
    let xlsx_from_json = PathBuf::from(&json_to_xlsx[0].outputs[0]);
    assert!(validate_output(&xlsx_from_json, "XLSX").is_ok());

    let xlsx_targets: Vec<String> = ["CSV", "MD", "HTML", "PDF"]
        .into_iter()
        .map(String::from)
        .collect();
    let xlsx_exports = convert_files(
        std::slice::from_ref(&xlsx_from_json),
        &xlsx_targets,
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    for res in &xlsx_exports {
        assert!(res.error.is_none(), "XLSX -> {} failed: {:?}", res.format, res.error);
        assert_eq!(res.outputs.len(), 1);
        assert!(validate_output(Path::new(&res.outputs[0]), &res.format).is_ok());
    }
    let csv_back = fs::read_to_string(&xlsx_exports.iter().find(|r| r.format == "CSV").unwrap().outputs[0]).unwrap();
    assert!(csv_back.contains("meta.owner") && csv_back.contains("Ada") && csv_back.contains("Lin"));
    let md_back = fs::read_to_string(&xlsx_exports.iter().find(|r| r.format == "MD").unwrap().outputs[0]).unwrap();
    assert!(md_back.contains("| id | title | meta.owner |"));

    // 3. Sparse cells + sharedStrings + inlineStr + str + bool + AA1 column alignment + custom sheet path via workbook.xml
    let sparse_xlsx = dir.path().join("sparse.xlsx");
    {
        let file = File::create(&sparse_xlsx).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("[Content_Types].xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
</Types>"#,
        )
        .unwrap();

        zip.start_file("xl/workbook.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Data" sheetId="1" r:id="rId9"/></sheets>
</workbook>"#,
        )
        .unwrap();

        zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/custom_sheet.xml"/>
</Relationships>"#,
        )
        .unwrap();

        zip.start_file("xl/sharedStrings.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3">
  <si><t>item</t></si>
  <si><t>count</t></si>
  <si><r><t>Apple</t></r></si>
</sst>"#,
        )
        .unwrap();

        zip.start_file("xl/worksheets/custom_sheet.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="s"><v>0</v></c>
      <c r="C1" t="s"><v>1</v></c>
      <c r="AA1" t="inlineStr"><is><t>wide_col</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="s"><v>2</v></c>
      <c r="C2"><v>42</v></c>
      <c r="AA2" t="str"><v>formula-ok</v></c>
    </row>
    <row r="3">
      <c r="A3" t="inlineStr"><is><t>Banana</t></is></c>
      <c r="B3" t="b"><v>1</v></c>
      <c r="AA3" t="b"><v>0</v></c>
    </row>
  </sheetData>
</worksheet>"#,
        )
        .unwrap();
        zip.finish().unwrap();
    }

    let sparse_res = convert_files(&[sparse_xlsx], &["JSON".into()], &prefs, &cancel, None).unwrap();
    assert!(sparse_res[0].error.is_none(), "{:?}", sparse_res[0].error);
    let sparse_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&sparse_res[0].outputs[0]).unwrap()).unwrap();
    let sarr = sparse_json.as_array().unwrap();
    assert_eq!(sarr.len(), 2);
    assert_eq!(sarr[0]["item"], "Apple");
    assert_eq!(sarr[0]["col_2"], "");
    assert_eq!(sarr[0]["count"], 42);
    assert_eq!(sarr[0]["wide_col"], "formula-ok");
    assert_eq!(sarr[1]["item"], "Banana");
    assert_eq!(sarr[1]["col_2"], true);
    assert_eq!(sarr[1]["count"], "");
    assert_eq!(sarr[1]["wide_col"], false);

    // 4. Empty/headerless XLSX (including Create New blank XLSX) rejected cleanly
    let blank_xlsx = create_new_item("xlsx", Some(dir.path()), &prefs, false).unwrap();
    assert!(validate_output(Path::new(&blank_xlsx.path), "XLSX").is_ok());
    let blank_conv = convert_files(&[PathBuf::from(&blank_xlsx.path)], &["JSON".into()], &prefs, &cancel, None).unwrap();
    assert!(blank_conv[0].error.is_some(), "empty worksheet must be rejected");
    assert!(blank_conv[0].outputs.is_empty());

    // 5. Container bomb XLSX (> 256 MiB) rejected before conversion
    let bomb_xlsx = dir.path().join("bomb.xlsx");
    {
        let file = File::create(&bomb_xlsx).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        let zeros = vec![0u8; 1024 * 1024];
        for _ in 0..257 {
            zip.write_all(&zeros).unwrap();
        }
        zip.finish().unwrap();
    }
    let bomb_res = convert_files(&[bomb_xlsx], &["JSON".into()], &prefs, &cancel, None).unwrap();
    assert!(bomb_res[0].error.as_deref().unwrap_or("").contains("256 MiB"));
    assert!(bomb_res[0].outputs.is_empty());

    assert_eq!(sha256_file(&csv_path), csv_hash);
}

#[test]
fn raw_mode_preserves_verbatim_code_and_renders_literal_pdf_while_smart_mode_converts() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    let html_content = "<!DOCTYPE html><html><head><title>Test</title></head><body><h1>Heading</h1><script>const x = 1;</script></body></html>";
    let html_path = dir.path().join("page.html");
    fs::write(&html_path, html_content).unwrap();

    // 1. Raw Mode -> MD and TXT preserve HTML source 100% verbatim
    let raw_res = convert_files_with_options(
        std::slice::from_ref(&html_path),
        &["MD".into(), "TXT".into()],
        &prefs,
        &cancel,
        None,
        true,
    )
    .unwrap();
    assert_eq!(raw_res.len(), 2);
    for r in &raw_res {
        assert!(r.error.is_none(), "raw {} failed: {:?}", r.format, r.error);
        assert_eq!(r.outputs.len(), 1);
        let out_str = fs::read_to_string(&r.outputs[0]).unwrap();
        assert_eq!(out_str, html_content, "raw {} altered content", r.format);
    }

    // 2. Smart Mode -> MD and TXT perform normal HTML conversion (no <script>, heading converted)
    let smart_dir = dir.path().join("smart");
    fs::create_dir_all(&smart_dir).unwrap();
    let smart_html = smart_dir.join("page.html");
    fs::write(&smart_html, html_content).unwrap();
    let smart_res = convert_files_with_options(
        &[smart_html],
        &["MD".into(), "TXT".into()],
        &prefs,
        &cancel,
        None,
        false,
    )
    .unwrap();
    for r in &smart_res {
        assert!(r.error.is_none(), "smart {} failed: {:?}", r.format, r.error);
    }
    let smart_md = fs::read_to_string(&smart_res.iter().find(|r| r.format == "MD").unwrap().outputs[0]).unwrap();
    assert!(!smart_md.contains("<script>"), "smart MD kept script tag: {smart_md}");
    assert!(smart_md.contains("Heading"), "smart MD lost Heading: {smart_md}");
    let smart_txt = fs::read_to_string(&smart_res.iter().find(|r| r.format == "TXT").unwrap().outputs[0]).unwrap();
    assert!(!smart_txt.contains("<h1>"), "smart TXT kept raw h1 tag: {smart_txt}");
    assert!(smart_txt.contains("Heading"), "smart TXT lost Heading: {smart_txt}");

    // 3. Raw Mode -> PDF produces valid %PDF- containing the literal HTML markup text
    let pdf_dir = dir.path().join("pdf_raw");
    fs::create_dir_all(&pdf_dir).unwrap();
    let pdf_html = pdf_dir.join("code.html");
    fs::write(&pdf_html, html_content).unwrap();
    let raw_pdf_res = convert_files_with_options(
        &[pdf_html],
        &["PDF".into(), "DOCX".into(), "EPUB".into()],
        &prefs,
        &cancel,
        None,
        true,
    )
    .unwrap();
    for r in &raw_pdf_res {
        assert!(r.error.is_none(), "raw {} failed: {:?}", r.format, r.error);
    }
    let raw_pdf_path = PathBuf::from(&raw_pdf_res.iter().find(|r| r.format == "PDF").unwrap().outputs[0]);
    let pdf_bytes = fs::read(&raw_pdf_path).unwrap();
    assert!(pdf_bytes.starts_with(b"%PDF-"), "raw PDF missing %PDF- header");

    let pdf_text_res = convert_files(&[raw_pdf_path], &["TXT".into()], &prefs, &cancel, None).unwrap();
    assert!(pdf_text_res[0].error.is_none());
    let extracted_pdf_txt = fs::read_to_string(&pdf_text_res[0].outputs[0]).unwrap();
    let normalized_pdf_txt = extracted_pdf_txt.replace(['\r', '\n'], "");
    assert!(
        normalized_pdf_txt.contains("<h1>Heading</h1>")
            && normalized_pdf_txt.contains("<script>const x = 1;</script>"),
        "raw PDF did not preserve literal HTML tags: {extracted_pdf_txt}"
    );

    // 4. Raw Mode skips strict XML/FB2 schema validation (e.g. MD -> FB2 raw copy)
    let md_src = dir.path().join("notes.md");
    fs::write(&md_src, "# Raw Markdown\n\nPlain text").unwrap();
    let raw_fb2 = convert_files_with_options(&[md_src], &["FB2".into()], &prefs, &cancel, None, true).unwrap();
    assert!(raw_fb2[0].error.is_none(), "raw MD->FB2 failed: {:?}", raw_fb2[0].error);
    let fb2_out = PathBuf::from(&raw_fb2[0].outputs[0]);
    assert!(validate_output_with_mode(&fb2_out, "FB2", true).is_ok());
    assert!(validate_output_with_mode(&fb2_out, "FB2", false).is_err());

    // 5. Invalid UTF-8 file rejected cleanly in Raw Mode
    let bad_utf8 = dir.path().join("binary.txt");
    fs::write(&bad_utf8, [0xFF, 0xFE, 0x00, 0x80]).unwrap();
    let bad_res = convert_files_with_options(&[bad_utf8], &["MD".into()], &prefs, &cancel, None, true).unwrap();
    assert!(bad_res[0].error.is_some());
    assert!(bad_res[0].outputs.is_empty());
}

/// Wave 2: new FFmpeg containers (HEVC, MPEG, MPG, DIVX, XVID, RMVB, MD report, RA, WMA, DTS),
/// archive extraction for TAR/TGZ/GZ and TSV/INI/JSONL data conversions.
#[test]
fn wave2_media_archive_and_data_formats_convert() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let tools = detect_tools(Some(&prefs));

    // --- Data: JSON -> TSV / INI / JSONL and back ---
    let json_in = dir.path().join("sample.json");
    fs::write(&json_in, r#"{"name":"flip","version":1,"tags":["a","b"]}"#).unwrap();
    let dres = convert_files(
        std::slice::from_ref(&json_in),
        &["TSV".to_string(), "INI".to_string(), "JSONL".to_string()],
        &prefs, &cancel, None,
    ).unwrap();
    for r in &dres {
        assert!(r.error.is_none(), "json -> {} failed: {:?}", r.format, r.error);
        assert!(!r.outputs.is_empty(), "json -> {} produced nothing", r.format);
        let text = fs::read_to_string(&r.outputs[0]).unwrap();
        assert!(!text.trim().is_empty(), "json -> {} output is empty", r.format);
    }
    let tsv_out = PathBuf::from(&dres.iter().find(|r| r.format == "TSV").unwrap().outputs[0]);
    let back = convert_files(std::slice::from_ref(&tsv_out), &["JSON".to_string()], &prefs, &cancel, None).unwrap();
    assert!(back[0].error.is_none(), "tsv -> JSON failed: {:?}", back[0].error);

    // --- Archives: TAR / TGZ / GZ creation and extraction through the pipeline ---
    let note = dir.path().join("note.txt");
    fs::write(&note, b"archive payload").unwrap();
    let tar_out = dir.path().join("bundle.tar");
    flip_lib::engines::archive::tar_files(std::slice::from_ref(&note), &tar_out, &cancel).unwrap();
    let extract = dir.path().join("bundle");
    let xres = convert_files(std::slice::from_ref(&tar_out), &["UNZIP".to_string()], &prefs, &cancel, None).unwrap();
    assert!(xres[0].error.is_none(), "tar -> UNZIP failed: {:?}", xres[0].error);
    let extract_dir = PathBuf::from(&xres[0].outputs[0]);
    assert!(extract_dir.join("note.txt").exists() || extract.join("note.txt").exists());
    let gz_out = dir.path().join("note.txt.gz");
    flip_lib::engines::archive::gz_file(std::slice::from_ref(&note), &gz_out, &cancel).unwrap();
    let gz_res = convert_files(std::slice::from_ref(&gz_out), &["UNZIP".to_string()], &prefs, &cancel, None).unwrap();
    assert!(gz_res[0].error.is_none(), "gz -> UNZIP failed: {:?}", gz_res[0].error);

    // --- Media: new FFmpeg target containers + metadata report (needs ffmpeg) ---
    let Some(ffmpeg) = tools.ffmpeg.clone() else { return; };
    let mp4 = dir.path().join("clip.mp4");
    let gen = Command::new(&ffmpeg)
        .args([
            "-y", "-f", "lavfi", "-i", "color=c=blue:s=160x120:d=1",
            "-f", "lavfi", "-i", "sine=f=440:d=1",
            "-c:v", "libx264", "-c:a", "aac", "-shortest",
            mp4.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(gen.status.success(), "ffmpeg fixture generation failed");
    let targets: Vec<String> = ["HEVC", "MPEG", "MPG", "DIVX", "XVID", "RMVB", "RA", "WMA", "DTS", "MD"]
        .iter().map(|s| s.to_string()).collect();
    let mres = convert_files(std::slice::from_ref(&mp4), &targets, &prefs, &cancel, None).unwrap();
    for r in &mres {
        assert!(r.error.is_none(), "mp4 -> {} failed: {:?}", r.format, r.error);
        assert!(!r.outputs.is_empty(), "mp4 -> {} produced no output", r.format);
    }
    let md = mres.iter().find(|r| r.format == "MD").unwrap();
    let md_text = fs::read_to_string(&md.outputs[0]).unwrap();
    assert!(md_text.contains("```json"), "MD metadata report missing fenced json: {md_text:?}");
}


#[test]
fn mesh_and_vector_conversions_end_to_end() {
    use flip_lib::engines::mesh3d::{write::write_mesh, Mesh};

    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let cancel = Arc::new(AtomicBool::new(false));

    // Unit cube (12 triangles) built in code: every format's reader and writer is
    // exercised across the full mesh matrix.
    let mut mesh = Mesh {
        positions: Vec::new(),
        mesh_count: 1,
    };
    let corners: [[f32; 3]; 8] = [
        [0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0], [1.0, 0.0, 1.0], [1.0, 1.0, 1.0], [0.0, 1.0, 1.0],
    ];
    let faces: [[usize; 3]; 12] = [
        [0, 2, 1], [0, 3, 2], [4, 5, 6], [4, 6, 7], [0, 1, 5], [0, 5, 4],
        [2, 3, 7], [2, 7, 6], [0, 4, 7], [0, 7, 3], [1, 2, 6], [1, 6, 5],
    ];
    for f in faces {
        mesh.push_triangle(corners[f[0]], corners[f[1]], corners[f[2]]);
    }

    let sources: [(&str, &str); 8] = [
        ("cube_stl.stl", "stl"),
        ("cube_obj.obj", "obj"),
        ("cube_ply.ply", "ply"),
        ("cube_glb.glb", "glb"),
        ("cube_gltf.gltf", "gltf"),
        ("cube_3mf.3mf", "3mf"),
        ("cube_dae.dae", "dae"),
        ("cube_fbx.fbx", "fbx"),
    ];
    for (name, ext) in sources {
        let bytes = write_mesh(ext, &mesh).unwrap_or_else(|e| panic!("write {ext}: {e}"));
        fs::write(dir.path().join(name), bytes).unwrap();
    }

    // Each source converts to a different mesh target.
    let mesh_target_for: [(&str, &str); 8] = [
        ("cube_stl.stl", "OBJ"),
        ("cube_obj.obj", "GLB"),
        ("cube_ply.ply", "DAE"),
        ("cube_glb.glb", "3MF"),
        ("cube_gltf.gltf", "FBX"),
        ("cube_3mf.3mf", "STL"),
        ("cube_dae.dae", "PLY"),
        ("cube_fbx.fbx", "GLTF"),
    ];
    for (name, target) in mesh_target_for {
        let src = dir.path().join(name);
        let res = convert_files(
            std::slice::from_ref(&src),
            &[target.to_string()],
            &prefs,
            &cancel,
            None,
        )
        .unwrap();
        assert!(
            res[0].error.is_none(),
            "{name} -> {target} failed: {:?}",
            res[0].error
        );
        let out = PathBuf::from(&res[0].outputs[0]);
        assert!(out.exists(), "missing output for {name} -> {target}");
        assert!(out.metadata().unwrap().len() > 0);
    }

    // One mesh source renders every image, vector and PDF deliverable.
    let src = dir.path().join("cube_stl.stl");
    let renders: Vec<String> = ["PNG", "JPG", "WEBP", "BMP", "PDF", "GIF", "SVG", "DXF"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let res = convert_files(std::slice::from_ref(&src), &renders, &prefs, &cancel, None).unwrap();
    for r in &res {
        assert!(r.error.is_none(), "stl -> {} failed: {:?}", r.format, r.error);
        let out = PathBuf::from(&r.outputs[0]);
        assert!(
            out.exists() && out.metadata().unwrap().len() > 0,
            "empty output for {}",
            r.format
        );
        validate_output(&out, &r.format).unwrap_or_else(|e| panic!("validation {}: {e}", r.format));
    }

    // Vector: SVG -> DXF -> SVG/PNG/PDF.
    let svg = dir.path().join("shape.svg");
    fs::write(
        &svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><rect x="10" y="10" width="40" height="30"/><circle cx="70" cy="60" r="20"/><path d="M5 90 L40 95 L20 60 Z"/></svg>"#,
    )
    .unwrap();
    let dxf = convert_files(
        std::slice::from_ref(&svg),
        &["DXF".to_string()],
        &prefs,
        &cancel,
        None,
    )
    .unwrap();
    assert!(dxf[0].error.is_none(), "svg -> DXF failed: {:?}", dxf[0].error);
    let dxf_path = PathBuf::from(&dxf[0].outputs[0]);
    assert!(dxf_path.exists());
    let back: Vec<String> = ["SVG", "PNG", "PDF"].iter().map(|s| s.to_string()).collect();
    let vec_res = convert_files(std::slice::from_ref(&dxf_path), &back, &prefs, &cancel, None).unwrap();
    for r in &vec_res {
        assert!(r.error.is_none(), "dxf -> {} failed: {:?}", r.format, r.error);
        assert!(
            PathBuf::from(&r.outputs[0]).exists(),
            "dxf -> {} produced no file",
            r.format
        );
    }
}
