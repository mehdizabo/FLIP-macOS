//! Comic book archives (`.cbz`, a zip of page images) turned into a book: PDF, EPUB or OCR text.

use crate::engines::{bridge, EngineError};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Natural sort: split into text/digit runs and compare with numeric ordering for digits.
fn natural_sort_key(path: &Path) -> impl Ord {
    let name = path.to_string_lossy().to_ascii_lowercase();

    let mut runs: Vec<(bool, u64, String)> = Vec::new();
    let mut current = String::new();
    let mut is_digit = false;

    for ch in name.chars() {
        let ch_is_digit = ch.is_ascii_digit();
        if ch_is_digit != is_digit && !current.is_empty() {
            if is_digit {
                let num = current.parse::<u64>().unwrap_or(0);
                runs.push((true, num, current.clone()));
            } else {
                runs.push((false, 0, current.clone()));
            }
            current.clear();
        }
        current.push(ch);
        is_digit = ch_is_digit;
    }
    if !current.is_empty() {
        if is_digit {
            let num = current.parse::<u64>().unwrap_or(0);
            runs.push((true, num, current));
        } else {
            runs.push((false, 0, current));
        }
    }

    runs
}

/// Collect page images from extracted cbz, sorted naturally, filtering hidden files and __MACOSX.
fn collect_pages(extract_dir: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let mut pages = Vec::new();
    let image_exts = ["jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff"];

    fn walk_dir(
        dir: &Path,
        pages: &mut Vec<PathBuf>,
        image_exts: &[&str],
    ) -> Result<(), std::io::Error> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();

            // Skip hidden files and __MACOSX.
            if name_str.starts_with('.') || name_str == "__MACOSX" {
                continue;
            }

            if path.is_dir() {
                walk_dir(&path, pages, image_exts)?;
            } else if path.is_file() {
                if let Some(ext) = path.extension() {
                    let ext_lower = ext.to_string_lossy().to_ascii_lowercase();
                    if image_exts.contains(&ext_lower.as_str()) {
                        pages.push(path);
                    }
                }
            }
        }
        Ok(())
    }

    walk_dir(extract_dir, &mut pages, &image_exts)?;

    if pages.is_empty() {
        return Err(EngineError::ConversionFailed(
            "The comic archive contains no page images.".to_string(),
        ));
    }

    // Sort naturally by relative path.
    pages.sort_by_cached_key(|page| {
        let relative = page.strip_prefix(extract_dir).unwrap_or(page);
        (natural_sort_key(relative), relative.to_path_buf())
    });

    Ok(pages)
}

/// Convert page to PNG if needed, return path to PNG.
fn ensure_png(page_path: &Path, staging_dir: &Path, index: usize) -> Result<PathBuf, EngineError> {
    let ext_lower = page_path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    // Already PNG, return as-is.
    if ext_lower == "png" {
        return Ok(page_path.to_path_buf());
    }

    // Load, convert, save to temp PNG.
    let img = image::open(page_path).map_err(|e| {
        EngineError::ConversionFailed(format!(
            "Failed to load image {}: {}",
            page_path.display(),
            e
        ))
    })?;

    let png_path = staging_dir.join(format!("converted-{index:04}.png"));

    img.save_with_format(&png_path, image::ImageFormat::Png)
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to convert to PNG: {}", e)))?;

    Ok(png_path)
}

/// `format` is `PDF`, `EPUB` or `TXT`; outputs are written inside `staging_dir`.
pub fn convert(
    source: &Path,
    format: &str,
    staging_dir: &Path,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    // Extract cbz.
    let cbz_pages_dir = staging_dir.join("cbz-pages");
    crate::engines::archive::extract_archive(source, &cbz_pages_dir, cancel)?;
    unit_progress(30);

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    // Collect pages.
    let pages = collect_pages(&cbz_pages_dir)?;

    match format {
        "PDF" => convert_to_pdf(&pages, staging_dir, cancel, unit_progress),
        "EPUB" => {
            // For EPUB, may need to convert some formats; collect after potential conversions.
            let png_pages = convert_pages_to_png(&pages, staging_dir, cancel)?;
            convert_to_epub(&png_pages, source, staging_dir, cancel, unit_progress)
        }
        "TXT" => convert_to_txt(&pages, staging_dir, cancel, unit_progress),
        _ => Err(EngineError::Unsupported(format!(
            "CBZ to {format} is not implemented."
        ))),
    }
}

/// Convert PDF via bridge from images, handling format conversions as needed.
fn convert_to_pdf(
    pages: &[PathBuf],
    staging_dir: &Path,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let mut pdf_pages = Vec::new();

    // Check which pages need conversion.
    for (i, page) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        let ext_lower = page
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();

        // Bridge accepts jpg, jpeg, png; convert others to png.
        if matches!(ext_lower.as_str(), "jpg" | "jpeg" | "png") {
            pdf_pages.push(page.clone());
        } else {
            let png_path = ensure_png(page, staging_dir, i)?;
            pdf_pages.push(png_path);
        }

        let progress = 30 + (i * 50 / pages.len()) as u8;
        unit_progress(progress);
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    let out_pdf = staging_dir.join("output.pdf");
    bridge::convert_pdf_from_images(&out_pdf, &pdf_pages, Some(cancel))?;
    unit_progress(90);

    Ok(vec![out_pdf])
}

/// Convert pages to PNG if needed (for EPUB).
fn convert_pages_to_png(
    pages: &[PathBuf],
    staging_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<PathBuf>, EngineError> {
    let mut png_pages = Vec::new();

    for (i, page) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        let ext_lower = page
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();

        if matches!(ext_lower.as_str(), "png" | "jpg" | "jpeg" | "gif") {
            png_pages.push(page.clone());
        } else {
            let png_path = ensure_png(page, staging_dir, i)?;
            png_pages.push(png_path);
        }
    }

    Ok(png_pages)
}

/// Convert EPUB 3 structure with images as full pages.
fn convert_to_epub(
    pages: &[PathBuf],
    source: &Path,
    staging_dir: &Path,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    let out_epub = staging_dir.join("output.epub");
    let file = File::create(&out_epub)?;
    let mut zip = ZipWriter::new(file);

    let options_stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let options_deflate =
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    // 1. mimetype (STORED, uncompressed, first entry).
    zip.start_file("mimetype", options_stored)
        .map_err(|e| EngineError::Io(e.into()))?;
    zip.write_all(b"application/epub+zip")
        .map_err(EngineError::Io)?;

    // 2. META-INF/container.xml
    zip.start_file("META-INF/container.xml", options_deflate)
        .map_err(|e| EngineError::Io(e.into()))?;
    let container_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    zip.write_all(container_xml.as_bytes())
        .map_err(EngineError::Io)?;

    // 3. Collect page info and build manifest, spine.
    let mut manifest_items = String::new();
    let mut spine_itemrefs = String::new();
    let mut nav_items = String::new();

    for (i, page_path) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        let page_num = i + 1;
        let page_id = format!("page{:04}", page_num);
        let xhtml_id = format!("xhtml{:04}", page_num);
        let xhtml_file = format!("pages/{:04}.xhtml", page_num);

        // Copy image to OEBPS/images/
        let img_name = format!(
            "{:04}.{}",
            page_num,
            page_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("png")
        );
        let img_oebps_path = format!("OEBPS/images/{}", img_name);
        let img_data = fs::read(page_path)?;

        zip.start_file(&img_oebps_path, options_deflate)
            .map_err(|e| EngineError::Io(e.into()))?;
        zip.write_all(&img_data).map_err(EngineError::Io)?;

        let media_type = match page_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" => "image/jpeg",
            "png" => "image/png",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => "image/png",
        };

        // Add to manifest.
        manifest_items.push_str(&format!(
            r#"    <item id="{}" href="images/{}" media-type="{}"{}/>"#,
            page_id,
            img_name,
            media_type,
            if i == 0 {
                r#" properties="cover-image""#
            } else {
                ""
            }
        ));
        manifest_items.push('\n');

        // Add XHTML page to manifest.
        manifest_items.push_str(&format!(
            r#"    <item id="{}" href="{}" media-type="application/xhtml+xml"/>"#,
            xhtml_id, xhtml_file
        ));
        manifest_items.push('\n');

        // Add to spine.
        spine_itemrefs.push_str(&format!(r#"    <itemref idref="{}"/>"#, xhtml_id));
        spine_itemrefs.push('\n');

        // Add to nav.
        nav_items.push_str(&format!(
            r#"      <li><a href="{}">{}</a></li>"#,
            xhtml_file, page_num
        ));
        nav_items.push('\n');

        unit_progress(30 + (i * 50 / pages.len()) as u8);
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    // 4. OEBPS/content.opf
    let title = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Comic");
    let title_escaped = escape_xml(title);
    let uuid = uuid::Uuid::new_v4();

    let content_opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="book-uuid" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="book-uuid">urn:uuid:{}</dc:identifier>
    <dc:title>{}</dc:title>
    <dc:language>en</dc:language>
    <meta property="dcterms:modified">{}</meta>
    <meta property="rendition:layout">pre-paginated</meta>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
{}  </manifest>
  <spine>
{}  </spine>
</package>"#,
        uuid,
        title_escaped,
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        manifest_items,
        spine_itemrefs
    );

    zip.start_file("OEBPS/content.opf", options_deflate)
        .map_err(|e| EngineError::Io(e.into()))?;
    zip.write_all(content_opf.as_bytes())
        .map_err(EngineError::Io)?;

    // 5. OEBPS/nav.xhtml
    let nav_xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <head>
    <title>Table of Contents</title>
  </head>
  <body>
    <nav epub:type="toc">
      <ol>
{}      </ol>
    </nav>
  </body>
</html>"#,
        nav_items
    );

    zip.start_file("OEBPS/nav.xhtml", options_deflate)
        .map_err(|e| EngineError::Io(e.into()))?;
    zip.write_all(nav_xhtml.as_bytes())
        .map_err(EngineError::Io)?;

    // 6. Create XHTML pages.
    for (i, page_path) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        let page_num = i + 1;
        let img_name = format!(
            "{:04}.{}",
            page_num,
            page_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("png")
        );
        let xhtml_file = format!("OEBPS/pages/{:04}.xhtml", page_num);

        let (width, height) = image::image_dimensions(page_path).map_err(|err| {
            EngineError::ConversionFailed(format!("Could not read comic page dimensions: {err}"))
        })?;
        let page_xhtml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head>
    <title>Page {}</title>
    <meta name="viewport" content="width={}, height={}"/>
    <style>
      img {{ max-width: 100%; height: auto; }}
    </style>
  </head>
  <body>
    <img src="../images/{}" alt=""/>
  </body>
</html>"#,
            page_num, width, height, img_name
        );

        zip.start_file(&xhtml_file, options_deflate)
            .map_err(|e| EngineError::Io(e.into()))?;
        zip.write_all(page_xhtml.as_bytes())?;
    }

    zip.finish().map_err(|e| EngineError::Io(e.into()))?;
    unit_progress(90);

    Ok(vec![out_epub])
}

/// Convert to TXT via OCR.
fn convert_to_txt(
    pages: &[PathBuf],
    staging_dir: &Path,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let mut texts = Vec::new();

    for (i, page_path) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        let page = ensure_png(page_path, staging_dir, i)?;
        match bridge::ocr(&page, None, Some(cancel)) {
            Ok(value) => {
                let text = value
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        EngineError::ConversionFailed("Vision OCR did not return text.".into())
                    })?;
                if !text.trim().is_empty() {
                    texts.push(text.trim().to_owned());
                }
            }
            Err(bridge::BridgeError::CommandFailed(_, message))
                if message.contains("Vision OCR found no readable text in image") => {}
            Err(err) => return Err(err.into()),
        }
        unit_progress(30 + (i * 50 / pages.len()) as u8);
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    // Filter empty pages and join with blank lines.
    let non_empty: Vec<_> = texts
        .iter()
        .filter(|t| !t.trim().is_empty())
        .map(|s| s.as_str())
        .collect();

    if non_empty.is_empty() {
        return Err(EngineError::ConversionFailed(
            "OCR found no readable text in the comic pages.".to_string(),
        ));
    }

    let combined = non_empty.join("\n\n");
    let out_txt = staging_dir.join("output.txt");
    fs::write(&out_txt, combined)?;
    unit_progress(90);

    Ok(vec![out_txt])
}

/// Escape XML special characters.
fn escape_xml(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '&' => "&amp;".to_string(),
            '"' => "&quot;".to_string(),
            '\'' => "&apos;".to_string(),
            _ => c.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zip::ZipWriter;

    fn create_test_png(width: u32, height: u32) -> Vec<u8> {
        use std::io::Cursor;
        let img = image::RgbImage::new(width, height);
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    fn create_test_cbz(
        dir: &Path,
        page_names: &[&str],
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let cbz_path = dir.join("test.cbz");
        let file = File::create(&cbz_path)?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();

        for page_name in page_names {
            let png_data = create_test_png(100, 100);
            zip.start_file(page_name, options)?;
            zip.write_all(&png_data)?;
        }

        // Add ignored entries.
        let png_data = create_test_png(10, 10);
        zip.start_file("__MACOSX/._hidden.png", options)?;
        zip.write_all(&png_data)?;

        zip.start_file(".hidden.png", options)?;
        zip.write_all(&png_data)?;

        zip.finish()?;
        Ok(cbz_path)
    }

    #[test]
    fn test_natural_sort() {
        let paths = vec![
            Path::new("page10.png"),
            Path::new("page2.png"),
            Path::new("page1.png"),
        ];

        let mut sorted = paths.clone();
        sorted.sort_by_key(|a| natural_sort_key(a));

        assert_eq!(sorted[0], Path::new("page1.png"));
        assert_eq!(sorted[1], Path::new("page2.png"));
        assert_eq!(sorted[2], Path::new("page10.png"));
    }

    #[test]
    fn test_natural_sort_filtering() {
        let temp = TempDir::new().unwrap();
        let cbz = create_test_cbz(temp.path(), &["p1.png", "p2.png", "p10.png"]).unwrap();

        let extract_dir = temp.path().join("extract");
        // Don't create extract_dir; extract_archive handles that

        let cancel = Arc::new(AtomicBool::new(false));
        crate::engines::archive::extract_archive(&cbz, &extract_dir, &cancel).unwrap();

        let pages = collect_pages(&extract_dir).unwrap();
        assert_eq!(pages.len(), 3);

        let names: Vec<_> = pages
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();

        assert_eq!(names, vec!["p1.png", "p2.png", "p10.png"]);
    }

    #[test]
    fn test_empty_cbz() {
        let temp = TempDir::new().unwrap();
        let cbz = create_test_cbz(temp.path(), &[]).unwrap();

        let extract_dir = temp.path().join("extract");
        // Don't create extract_dir; extract_archive handles that

        let cancel = Arc::new(AtomicBool::new(false));
        crate::engines::archive::extract_archive(&cbz, &extract_dir, &cancel).unwrap();

        let result = collect_pages(&extract_dir);
        assert!(result.is_err());
        if let Err(EngineError::ConversionFailed(msg)) = result {
            assert!(msg.contains("no page images"));
        }
    }

    #[test]
    fn test_unsupported_format() {
        let temp = TempDir::new().unwrap();
        let cbz = create_test_cbz(temp.path(), &["p1.png"]).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let result = convert(&cbz, "INVALID", temp.path(), &cancel, &|_| {});
        assert!(result.is_err());
        if let Err(EngineError::Unsupported(msg)) = result {
            assert!(msg.contains("not implemented"));
        }
    }

    #[test]
    fn test_epub_structure() {
        let temp = TempDir::new().unwrap();
        let cbz = create_test_cbz(temp.path(), &["p1.png", "p2.png"]).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let result = convert(&cbz, "EPUB", temp.path(), &cancel, &|_| {});
        assert!(result.is_ok());

        let outputs = result.unwrap();
        assert_eq!(outputs.len(), 1);

        let epub_path = &outputs[0];
        assert!(epub_path.exists());

        // Open EPUB and verify structure.
        let file = File::open(epub_path).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();

        // Check mimetype is first entry and STORED.
        {
            let mimetype_file = zip.by_index(0).unwrap();
            assert_eq!(mimetype_file.name(), "mimetype");
            assert_eq!(mimetype_file.compression(), CompressionMethod::Stored);
            let mut content = String::new();
            let mut reader = mimetype_file;
            std::io::Read::read_to_string(&mut reader, &mut content).unwrap();
            assert_eq!(content, "application/epub+zip");
        } // mimetype_file is dropped here, releasing the borrow

        // Verify structure.
        assert!(zip.by_name("META-INF/container.xml").is_ok());
        let mut opf = String::new();
        std::io::Read::read_to_string(&mut zip.by_name("OEBPS/content.opf").unwrap(), &mut opf)
            .unwrap();
        assert!(opf
            .contains(r#"href="images/0001.png" media-type="image/png" properties="cover-image""#));
        assert!(zip.by_name("OEBPS/nav.xhtml").is_ok());
        assert!(zip.by_name("OEBPS/pages/0001.xhtml").is_ok());
        assert!(zip.by_name("OEBPS/pages/0002.xhtml").is_ok());
    }

    #[test]
    fn comic_pdf_and_ocr_use_the_real_bridge() {
        if bridge::resolve_bridge_binary().is_err() {
            return;
        }
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("text.cbz");
        let mut zip = ZipWriter::new(File::create(&source).unwrap());
        let fixture = include_bytes!("../../tests/fixtures/redact-sample.png");
        for (name, bytes) in [
            ("p1.png", create_test_png(100, 100)),
            ("p2.png", fixture.to_vec()),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(&bytes).unwrap();
        }
        zip.finish().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        for format in ["PDF", "TXT"] {
            let stage = TempDir::new().unwrap();
            let result = convert(&source, format, stage.path(), &cancel, &|_| {}).unwrap();
            let bytes = fs::read(&result[0]).unwrap();
            if format == "PDF" {
                assert!(bytes.starts_with(b"%PDF"));
                let rendered = bridge::convert_pdf_render(
                    &result[0],
                    &stage.path().join("render"),
                    "PNG",
                    72,
                    Some(&cancel),
                )
                .unwrap();
                assert_eq!(rendered.len(), 2);
            } else {
                let expected = bridge::ocr(
                    &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/redact-sample.png"),
                    None,
                    Some(&cancel),
                )
                .unwrap();
                assert_eq!(
                    String::from_utf8(bytes).unwrap(),
                    expected["text"].as_str().unwrap().trim()
                );
            }
        }
    }

    #[test]
    fn test_escape_xml() {
        assert_eq!(escape_xml("hello"), "hello");
        assert_eq!(escape_xml("<tag>"), "&lt;tag&gt;");
        assert_eq!(escape_xml("a&b"), "a&amp;b");
        assert_eq!(escape_xml(r#""quoted""#), "&quot;quoted&quot;");
    }
}
