use crate::core::preferences::AppPreferences;
use crate::engines::{bridge, document, DetectedTools, EngineError};
use image::ImageFormat;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub fn convert(
    source: &Path,
    format: &str,
    staging_dir: &Path,
    prefs: &AppPreferences,
    tools: &DetectedTools,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let fmt = format.trim().to_ascii_uppercase();

    if fmt == "OPTIMIZE_PDF" {
        unit_progress(35);
        let out_pdf = staging_dir.join("optimized.pdf");
        bridge::optimize_pdf(source, &out_pdf, Some(cancel))?;
        return Ok(vec![out_pdf]);
    }

    if fmt == "STRIP_METADATA" {
        unit_progress(35);
        let out_pdf = staging_dir.join("stripped.pdf");
        bridge::strip_pdf_metadata(source, &out_pdf, Some(cancel))?;
        return Ok(vec![out_pdf]);
    }

    if matches!(fmt.as_str(), "PNG" | "JPG" | "HEIC" | "TIFF") {
        unit_progress(35);
        let render_dir = staging_dir.join("pdf-pages");
        let rendered =
            bridge::convert_pdf_render(source, &render_dir, &fmt, prefs.pdf_dpi, Some(cancel))?;
        return Ok(rendered);
    }

    if matches!(fmt.as_str(), "WEBP" | "BMP") {
        unit_progress(30);
        let render_dir = staging_dir.join("pdf-pages-png");
        let png_pages =
            bridge::convert_pdf_render(source, &render_dir, "PNG", prefs.pdf_dpi, Some(cancel))?;
        let (extension, encoding) = if fmt == "BMP" {
            ("bmp", ImageFormat::Bmp)
        } else {
            ("webp", ImageFormat::WebP)
        };
        let mut outputs = Vec::with_capacity(png_pages.len());
        for (idx, png_path) in png_pages.iter().enumerate() {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            let img = image::open(png_path).map_err(|e| {
                EngineError::ConversionFailed(format!("Failed to decode rendered page PNG: {e}"))
            })?;
            let output = staging_dir.join(format!("page-{:03}.{extension}", idx + 1));
            img.save_with_format(&output, encoding).map_err(|e| {
                EngineError::ConversionFailed(format!("Failed to encode page {fmt}: {e}"))
            })?;
            outputs.push(output);
        }
        return Ok(outputs);
    }

    unit_progress(35);
    let extracted_txt = staging_dir.join("extracted.txt");
    let extraction = bridge::convert_pdf_extract_text(source, &extracted_txt, Some(cancel))?;
    let text = fs::read_to_string(&extracted_txt)?;
    if text.trim().is_empty() {
        return Err(EngineError::ConversionFailed(
            "PDF contains no extractable text; Vision OCR found no readable text.".to_string(),
        ));
    }

    if fmt == "JSON" {
        let pages = extraction["pages"]
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                EngineError::ConversionFailed(
                    "PDF bridge did not return a valid page count.".into(),
                )
            })?;
        let payload = serde_json::json!({"pageCount": pages, "text": text.trim()});
        let encoded = serde_json::to_vec_pretty(&payload).map_err(|err| {
            EngineError::ConversionFailed(format!("PDF JSON encoding failed: {err}"))
        })?;
        let output = staging_dir.join("output.json");
        fs::write(&output, encoded)?;
        return Ok(vec![output]);
    }

    if fmt == "TXT" {
        return Ok(vec![extracted_txt]);
    }

    if fmt == "MD" {
        let out_md = staging_dir.join("output.md");
        let title = source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Document");
        let md = format!("# {title}\n\n{}\n", text.trim());
        fs::write(&out_md, md)?;
        return Ok(vec![out_md]);
    }

    let title = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Document");
    let html = document::plain_text_to_html(title, &text);
    let html_path = staging_dir.join("extracted.html");
    fs::write(&html_path, &html)?;

    if fmt == "HTML" {
        return Ok(vec![html_path]);
    }

    if fmt == "EPUB" {
        let out_path = staging_dir.join("output.epub");
        document::write_epub_from_html(title, &html, &out_path)?;
        return Ok(vec![out_path]);
    }

    if matches!(fmt.as_str(), "FB2" | "RST") {
        let out_path = staging_dir.join(format!("output.{}", fmt.to_ascii_lowercase()));
        if tools.pandoc.is_some() {
            match document::convert_via_pandoc(
                &html_path,
                "html",
                &fmt,
                &out_path,
                staging_dir,
                tools,
                cancel,
            ) {
                Ok(()) => return Ok(vec![out_path]),
                Err(EngineError::Cancelled) => return Err(EngineError::Cancelled),
                Err(_) => {}
            }
        }
        document::write_native_fb2_or_rst(title, &html, &fmt, &out_path)?;
        return Ok(vec![out_path]);
    }

    if matches!(fmt.as_str(), "DOCX" | "RTF" | "ODT") {
        let out_path = staging_dir.join(format!("output.{}", fmt.to_ascii_lowercase()));
        bridge::convert_doc(
            &html_path,
            &fmt,
            &out_path,
            &prefs.pdf_page_size,
            Some(cancel),
        )?;
        return Ok(vec![out_path]);
    }

    Err(EngineError::Unsupported(format!(
        "Unsupported PDF output format: {fmt}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_to_bmp_produces_bmp_files_starting_with_bm() {
        let bridge_path = bridge::resolve_bridge_binary().ok();
        if bridge_path.is_none() {
            eprintln!("SKIP: native bridge not available");
            return;
        }

        let pdf_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdfa-sample-2b.pdf");

        let stage = tempfile::tempdir().unwrap();
        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let tools = DetectedTools {
            ffmpeg: None,
            ffprobe: None,
            pandoc: None,
            bridge: bridge_path,
            pages: false,
            numbers: false,
            keynote: false,
            whisper: None,
            whisper_model: None,
            ghostscript: None,
        };

        let outs = convert(
            &pdf_path,
            "BMP",
            stage.path(),
            &prefs,
            &tools,
            &cancel,
            &|_| {},
        )
        .expect("PDF -> BMP should succeed");
        assert!(!outs.is_empty(), "Should produce at least one BMP");
        for out in &outs {
            let bmp_data = fs::read(out).unwrap();
            assert!(bmp_data.len() >= 2, "BMP file too small");
            assert_eq!(&bmp_data[0..2], b"BM", "BMP must start with BM magic");
        }
    }

    #[test]
    fn pdf_to_json_produces_json_with_pagecount_and_text() {
        let bridge_path = bridge::resolve_bridge_binary().ok();
        if bridge_path.is_none() {
            eprintln!("SKIP: native bridge not available");
            return;
        }

        let pdf_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdfa-sample-2b.pdf");

        let stage = tempfile::tempdir().unwrap();
        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let tools = DetectedTools {
            ffmpeg: None,
            ffprobe: None,
            pandoc: None,
            bridge: bridge_path,
            pages: false,
            numbers: false,
            keynote: false,
            whisper: None,
            whisper_model: None,
            ghostscript: None,
        };

        let outs = convert(
            &pdf_path,
            "JSON",
            stage.path(),
            &prefs,
            &tools,
            &cancel,
            &|_| {},
        )
        .expect("PDF -> JSON should succeed");
        assert_eq!(outs.len(), 1);
        let json_text = fs::read_to_string(&outs[0]).unwrap();
        let data: serde_json::Value = serde_json::from_str(&json_text).expect("JSON must parse");
        assert!(data["pageCount"].is_number(), "Must have pageCount field");
        assert!(data["text"].is_string(), "Must have text field");
        assert!(
            data["pageCount"].as_i64().unwrap() >= 1,
            "pageCount must be >= 1"
        );
        assert!(
            !data["text"].as_str().unwrap().is_empty(),
            "text must not be empty"
        );
    }
}
