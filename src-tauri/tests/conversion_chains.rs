//! Wave A regression: the multi-hop planner and a real conversion chain.
//!
//! A *chain* is a target the wheel reaches only through intermediate formats:
//! `core::policy::planned_conversion_hops` returns its executable hop tokens,
//! final token included, while `direct_outputs` never lists the final target for
//! the source. These tests pin both halves of that contract:
//!
//! 1. the planner finds a new chain on this Mac, and a hop whose engine is
//!    missing disappears (Ghostscript is optional, so `pdfa` is the probe);
//! 2. the planned chain runs through the real dispatcher with real engines:
//!    every hop's result header is checked, the user's original survives byte
//!    for byte, and no `.flip-job-*` staging directory is left behind.
//!
//! Capability detection is honest. The PDF/A assertions read the actual
//! `EngineCapabilities` of this machine instead of assuming Ghostscript: with
//! and without it are both exercised at the policy level, and the mixed
//! selection keeps `PDFA` only when every source reaches it and the engine is
//! installed.

use flip_lib::core::policy::{
    direct_outputs, outputs, planned_conversion_hops, EngineCapabilities,
};
use flip_lib::core::preferences::AppPreferences;
use flip_lib::engines::bridge;
use flip_lib::engines::{convert_files, detect_tools};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tempfile::tempdir;

/// The chain this Mac can actually run, picked from the real matrix:
/// a PDF renders to a bitmap, then the bitmap becomes an animated GIF.
const CHAIN_SOURCE: &str = "pdf";
const CHAIN_TARGET: &str = "gif";

fn capabilities() -> EngineCapabilities {
    detect_tools(Some(&AppPreferences::default())).capabilities()
}

fn contains_token(tokens: &[String], token: &str) -> bool {
    tokens.iter().any(|t| t.eq_ignore_ascii_case(token))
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

fn pdf_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

fn png_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
}

fn bmp_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"BM")
}

fn gif_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")
}

/// Checks the on-disk result really has the format the hop token promised.
fn assert_result_header(token: &str, path: &Path) {
    let bytes = fs::read(path).unwrap();
    assert!(path.is_file(), "{} is not a file", path.display());
    assert!(!bytes.is_empty(), "{} is empty", path.display());
    match token.to_ascii_uppercase().as_str() {
        "PDF" | "PDFA" => assert!(pdf_magic(&bytes), "{} is not a PDF", path.display()),
        "PNG" => assert!(png_magic(&bytes), "{} is not a PNG", path.display()),
        "BMP" => assert!(bmp_magic(&bytes), "{} is not a BMP", path.display()),
        "GIF" => assert!(gif_magic(&bytes), "{} is not a GIF", path.display()),
        "JPG" => assert!(
            bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
            "{} is not a JPEG",
            path.display()
        ),
        // TXT/JSON/MD and friends: nothing to sniff, non-empty is the contract.
        _ => {}
    }
}

/// Runs a planned chain one hop at a time through the public dispatcher,
/// returning the final hop's outputs. Intermediate hops must resolve to exactly
/// one file, the same invariant `engines::route_exec::run_chain` enforces.
fn run_planned_chain(source: &Path, chain: &[String], prefs: &AppPreferences) -> Vec<PathBuf> {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut current = vec![source.to_path_buf()];
    for (index, token) in chain.iter().enumerate() {
        let results =
            convert_files(&current, std::slice::from_ref(token), prefs, &cancel, None).unwrap();
        let mut next = Vec::new();
        for result in &results {
            assert!(
                result.error.is_none(),
                "hop {}/{} ({token}) failed: {:?}",
                index + 1,
                chain.len(),
                result.error
            );
            next.extend(result.outputs.iter().map(PathBuf::from));
        }
        assert!(
            !next.is_empty(),
            "hop {}/{} produced no output",
            index + 1,
            chain.len()
        );
        for path in &next {
            assert_result_header(token, path);
        }
        if index + 1 < chain.len() {
            assert_eq!(
                next.len(),
                1,
                "intermediate hop {}/{} must produce exactly one file, got {next:?}",
                index + 1,
                chain.len()
            );
        }
        current = next;
    }
    current
}

fn make_page_png(path: &Path, shade: u8) {
    let mut img = image::RgbImage::new(48, 32);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([shade, (x % 255) as u8, (y % 255) as u8]);
    }
    img.save_with_format(path, image::ImageFormat::Png)
        .expect("save fixture page png");
}

/// A real single-page PDF built by the native bridge from a PNG page, so the
/// chain's intermediate stays a single file.
fn make_single_page_pdf(dir: &Path) -> PathBuf {
    let png = dir.join("page.png");
    make_page_png(&png, 90);
    let pdf = dir.join("page.pdf");
    bridge::convert_pdf_from_images(&pdf, &[png], None).expect("build fixture pdf");
    pdf
}

#[test]
fn wave_a_plans_a_new_chain_and_filters_optional_engines() {
    let caps = capabilities();
    eprintln!("EngineCapabilities on this Mac: {caps:?}");
    let pdf = PathBuf::from("probe.pdf");

    // The direct matrix never offers GIF from a PDF...
    let direct = direct_outputs(std::slice::from_ref(&pdf), &caps);
    assert!(
        !contains_token(&direct, "GIF"),
        "GIF must not be direct: {direct:?}"
    );

    // ...but the planner reaches it through at least one intermediate hop,
    // and the wheel output exposes it.
    let chain = planned_conversion_hops(CHAIN_SOURCE, CHAIN_TARGET, &caps)
        .expect("a planned chain must exist on this Mac");
    eprintln!("planned {CHAIN_SOURCE} -> {CHAIN_TARGET}: {chain:?}");
    assert!(chain.len() >= 2, "not a chain: {chain:?}");
    assert_eq!(chain.last().unwrap(), &CHAIN_TARGET.to_ascii_uppercase());
    assert!(contains_token(
        &outputs(std::slice::from_ref(&pdf), &caps),
        "GIF"
    ));

    // A direct target is not a chain.
    assert_eq!(planned_conversion_hops("pdf", "png", &caps), None);

    // Ghostscript is optional: PDF/A appears only when the engine is complete.
    let mut without_gs = caps;
    without_gs.ghostscript = false;
    assert!(!contains_token(
        &outputs(std::slice::from_ref(&pdf), &without_gs),
        "PDFA"
    ));
    assert_eq!(
        contains_token(&outputs(std::slice::from_ref(&pdf), &caps), "PDFA"),
        caps.ghostscript,
        "PDF/A must follow the detected Ghostscript capability"
    );

    // Mixed selection: PDF and EPUB both reach PDFA, so the intersection keeps
    // it only when Ghostscript is present.
    let mixed = [pdf, PathBuf::from("probe.epub")];
    assert!(!contains_token(&outputs(&mixed, &without_gs), "PDFA"));
    assert_eq!(
        contains_token(&outputs(&mixed, &caps), "PDFA"),
        caps.ghostscript
    );
}

#[test]
fn wave_a_chain_runs_end_to_end_and_keeps_the_original() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let caps = capabilities();

    let pdf = make_single_page_pdf(dir.path());
    let original = fs::read(&pdf).unwrap();

    let chain = planned_conversion_hops(CHAIN_SOURCE, CHAIN_TARGET, &caps)
        .expect("a planned chain must exist on this Mac");
    let finals = run_planned_chain(&pdf, &chain, &prefs);

    assert_eq!(finals.len(), 1, "one page in, one GIF out: {finals:?}");
    assert!(finals[0].starts_with(dir.path()));
    assert_eq!(
        fs::read(&pdf).unwrap(),
        original,
        "the original must be untouched"
    );
    assert_no_residual_staging(dir.path());
}
