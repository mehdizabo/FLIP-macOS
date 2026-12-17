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
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tempfile::tempdir;

/// The chain this Mac can actually run, picked from the real matrix:
/// a PDF renders to a bitmap, then the bitmap becomes a still GIF.
const CHAIN_SOURCE: &str = "pdf";
const CHAIN_TARGET: &str = "gif";

fn capabilities() -> EngineCapabilities {
    detect_tools(Some(&AppPreferences::default())).capabilities()
}

fn contains_token(tokens: &[String], token: &str) -> bool {
    tokens.iter().any(|t| t.eq_ignore_ascii_case(token))
}

fn assert_no_residual_staging(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".flip-job-"),
                "Residual staging directory leaked in {}: {name}",
                dir.display()
            );
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            }
        }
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
/// chain's intermediate stays a single file. `stem` names both fixtures, which
/// lets a batch hold several independent sources in one directory.
fn make_single_page_pdf(dir: &Path, stem: &str, shade: u8) -> PathBuf {
    let png = dir.join(format!("{stem}.png"));
    make_page_png(&png, shade);
    let pdf = dir.join(format!("{stem}.pdf"));
    bridge::convert_pdf_from_images(&pdf, &[png], None).expect("build fixture pdf");
    pdf
}

/// A real multi-page PDF: one bridge page per PNG, so the first hop of a
/// page-rendering chain produces several artifacts instead of one. The page
/// images live in their own subdirectory to keep the batch directory readable.
fn make_multi_page_pdf(dir: &Path, stem: &str, pages: usize) -> PathBuf {
    let pages_dir = dir.join(format!("{stem}-pages"));
    fs::create_dir_all(&pages_dir).unwrap();
    let images: Vec<PathBuf> = (0..pages)
        .map(|page| {
            let png = pages_dir.join(format!("page-{:03}.png", page + 1));
            make_page_png(&png, (40 + page * 60) as u8);
            png
        })
        .collect();
    let pdf = dir.join(format!("{stem}.pdf"));
    bridge::convert_pdf_from_images(&pdf, &images, None).expect("build multi-page fixture pdf");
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

    let pdf = make_single_page_pdf(dir.path(), "page", 90);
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

/// Batch regression: several independent sources, one chained target.
///
/// The dispatcher is source-major: every input yields exactly one result, in
/// input order, and each runs its own planned chain in its own staging job. A
/// batch must not let one source's staging, naming or artifacts leak into
/// another's. This pins that contract only; it does not measure parallel
/// overlap (the scheduler worker owns that proof).
#[test]
fn wave_a_batch_runs_each_independent_chain_and_keeps_every_original() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let caps = capabilities();

    // GIF is a chain target for PDF: the planner is the only route to it.
    let chain = planned_conversion_hops(CHAIN_SOURCE, CHAIN_TARGET, &caps)
        .expect("a planned chain must exist on this Mac");
    assert!(chain.len() >= 2, "not a chain: {chain:?}");
    assert!(!contains_token(
        &direct_outputs(&[PathBuf::from("probe.pdf")], &caps),
        "GIF"
    ));

    let sources: Vec<PathBuf> = ["alpha", "beta", "gamma"]
        .into_iter()
        .zip([30u8, 90, 150])
        .map(|(stem, shade)| make_single_page_pdf(dir.path(), stem, shade))
        .collect();
    let originals: Vec<Vec<u8>> = sources.iter().map(|p| fs::read(p).unwrap()).collect();

    let cancel = Arc::new(AtomicBool::new(false));
    let results = convert_files(
        &sources,
        &[CHAIN_TARGET.to_ascii_uppercase()],
        &prefs,
        &cancel,
        None,
    )
    .expect("batch dispatch");

    // One result per source, in input order (the dispatcher is source-major).
    assert_eq!(results.len(), sources.len(), "batch results: {results:?}");
    for (index, result) in results.iter().enumerate() {
        assert_eq!(result.source, sources[index].to_string_lossy());
        assert_eq!(result.format, "GIF");
        assert!(
            result.error.is_none(),
            "source {index} failed: {:?}",
            result.error
        );
        assert_eq!(
            result.outputs.len(),
            1,
            "one page in, one GIF out: {:?}",
            result.outputs
        );
    }

    let outputs: Vec<PathBuf> = results
        .iter()
        .flat_map(|result| result.outputs.iter().map(PathBuf::from))
        .collect();
    assert_eq!(outputs.len(), sources.len());

    // Every output is a real GIF next to its own source, and no two sources
    // commit to the same path.
    let unique: HashSet<&PathBuf> = outputs.iter().collect();
    assert_eq!(
        unique.len(),
        outputs.len(),
        "outputs must be distinct: {outputs:?}"
    );
    for (index, output) in outputs.iter().enumerate() {
        assert_eq!(output.parent(), sources[index].parent());
        assert_result_header("GIF", output);
    }

    // The batch never touches its inputs: every original survives byte for byte.
    for (index, source) in sources.iter().enumerate() {
        assert_eq!(
            fs::read(source).unwrap(),
            originals[index],
            "{} must be untouched",
            source.display()
        );
    }

    // Every per-source staging job cleaned up after itself.
    assert_no_residual_staging(dir.path());
}

/// Batch failure boundary: one source's chain fails on a refused intermediate
/// while its peers in the same batch still finish and commit.
///
/// A multi-page PDF renders to several artifacts at the first hop, and a chain
/// must never guess which page to feed forward, so that unit errors out. The
/// dispatcher is source-major and failures are per unit, not per batch: the
/// valid sources before and after it must still produce their GIFs, the failed
/// source must publish nothing, and every original must survive byte for byte.
#[test]
fn wave_a_batch_rejects_a_multi_page_intermediate_and_finishes_valid_peers() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();
    let caps = capabilities();

    let chain = planned_conversion_hops(CHAIN_SOURCE, CHAIN_TARGET, &caps)
        .expect("a planned chain must exist on this Mac");
    assert!(chain.len() >= 2, "not a chain: {chain:?}");
    // Premise: the pdf → GIF plan starts by rendering pages. Any other first
    // hop would make a multi-page source single-artifact and this test moot.
    assert!(
        matches!(
            chain[0].as_str(),
            "BMP" | "PNG" | "JPG" | "WEBP" | "HEIC" | "TIFF"
        ),
        "the pdf → GIF chain must start with a page renderer: {chain:?}"
    );

    let first = make_single_page_pdf(dir.path(), "first", 30);
    let multi = make_multi_page_pdf(dir.path(), "multi", 2);
    let last = make_single_page_pdf(dir.path(), "last", 150);
    let sources = vec![first, multi, last];
    let originals: Vec<Vec<u8>> = sources.iter().map(|p| fs::read(p).unwrap()).collect();

    let cancel = Arc::new(AtomicBool::new(false));
    let results = convert_files(
        &sources,
        &[CHAIN_TARGET.to_ascii_uppercase()],
        &prefs,
        &cancel,
        None,
    )
    .expect("a failed unit must not abort the batch");

    assert_eq!(results.len(), sources.len(), "batch results: {results:?}");
    for (index, result) in results.iter().enumerate() {
        assert_eq!(result.source, sources[index].to_string_lossy());
        assert_eq!(result.format, "GIF");
    }

    // The middle source is the multi-page one: refused at its first hop, with
    // the hop and the reason named, and nothing published.
    let failed = &results[1];
    let error = failed
        .error
        .as_deref()
        .expect("a multi-page intermediate must be refused");
    assert!(
        error.contains("Route hop 1/"),
        "error must name the hop: {error}"
    );
    assert!(
        error.contains("multi-artifact intermediate"),
        "error must name the refusal: {error}"
    );
    assert!(
        failed.outputs.is_empty(),
        "nothing may be published: {:?}",
        failed.outputs
    );

    // Both peers finish with exactly one real GIF each, in input order.
    for index in [0, 2] {
        let result = &results[index];
        assert!(
            result.error.is_none(),
            "source {index} failed: {:?}",
            result.error
        );
        assert_eq!(
            result.outputs.len(),
            1,
            "one page in, one GIF out: {:?}",
            result.outputs
        );
        assert_result_header("GIF", Path::new(&result.outputs[0]));
    }

    // Exactly the peers' GIFs exist: the failed chain committed nothing.
    let mut published: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".gif"))
        .collect();
    published.sort();
    assert_eq!(published, vec!["first.gif", "last.gif"]);

    // A failure never touches an input, and no staging job outlives it.
    for (index, source) in sources.iter().enumerate() {
        assert_eq!(
            fs::read(source).unwrap(),
            originals[index],
            "{} must be untouched",
            source.display()
        );
    }
    assert_no_residual_staging(dir.path());
}

/// Batch naming boundary: an existing output is never overwritten.
///
/// A file already sitting at `<stem>.gif` pushes the commit onto Finder-style
/// collision naming (`<stem> 2.gif`), for a chained target too, while a peer
/// without a collision keeps the plain name. The pre-existing file and both
/// originals keep their bytes.
#[test]
fn wave_a_batch_never_overwrites_an_existing_output() {
    let dir = tempdir().unwrap();
    let prefs = AppPreferences::default();

    let alpha = make_single_page_pdf(dir.path(), "alpha", 30);
    let beta = make_single_page_pdf(dir.path(), "beta", 150);
    let originals: Vec<Vec<u8>> = [&alpha, &beta]
        .iter()
        .map(|p| fs::read(p).unwrap())
        .collect();

    let sentinel = dir.path().join("alpha.gif");
    let sentinel_bytes = b"sentinel: not a real gif".to_vec();
    fs::write(&sentinel, &sentinel_bytes).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let results = convert_files(
        &[alpha.clone(), beta.clone()],
        &[CHAIN_TARGET.to_ascii_uppercase()],
        &prefs,
        &cancel,
        None,
    )
    .expect("batch dispatch");

    assert_eq!(results.len(), 2, "batch results: {results:?}");
    for result in &results {
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.outputs.len(), 1, "{:?}", result.outputs);
    }

    let collided = PathBuf::from(&results[0].outputs[0]);
    let plain = PathBuf::from(&results[1].outputs[0]);
    assert_eq!(collided, dir.path().join("alpha 2.gif"));
    assert_eq!(plain, dir.path().join("beta.gif"));
    assert_result_header("GIF", &collided);
    assert_result_header("GIF", &plain);

    // The pre-existing file and both inputs survive untouched.
    assert_eq!(fs::read(&sentinel).unwrap(), sentinel_bytes);
    for (index, source) in [&alpha, &beta].iter().enumerate() {
        assert_eq!(
            fs::read(source).unwrap(),
            originals[index],
            "{} must be untouched",
            source.display()
        );
    }
    assert_no_residual_staging(dir.path());
}
