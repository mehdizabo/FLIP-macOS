//! Parity ledger against the original FLIP **1.0.4** (Windows, tag `v1.0.4`, 2026-12-08).
//!
//! `original_flip_parity.rs` guards the 0.5.1 tables, where the port is a strict superset. Against
//! 1.0.4 it is not: the original grew whole engines (3D/vector/geo, archives, LibreOffice, Calibre)
//! that the port does not have yet. This test does not pretend otherwise. It rebuilds the original's
//! **direct** conversion edges from its engine constructors and compares what the port offers with a
//! checked-in list of known gaps, `tests/fixtures/flip-1.0.4-gaps.txt`:
//!
//! - a gap that is not in the file is a regression (the port stopped offering something) → fail;
//! - a gap in the file that the port now covers means the file is stale → fail, and the message says
//!   so. Regenerate it with `FLIP_UPDATE_PARITY=1 cargo test --test original_flip_1_0_4_parity`.
//!
//! Limits, on purpose:
//! - Only one-hop edges are listed. The original also chains up to 3 hops through its route planner,
//!   so the real gap is at least this large, never smaller.
//! - Windows-only formats are skipped: JPEG XR (`wdp`, `jxr`).
//! - The port's tokens are compared after mapping extensions to formats (`jpeg` → `JPG`, `pdfa` →
//!   `PDFA`, ...). Outputs the original lists for its own source format are ignored.
//!
//! Sources (upstream `src/Flip/Engines/*.cs`): ImageEngine, PdfEngine, ArchiveEngine,
//! DataSerializationEngine, OfficeOpenXmlEngine, Mesh3DVectorGeoEngine, and in ExternalCliEngines.cs
//! FfmpegEngine, PandocEngine, LibreOfficeEngine, CalibreEngine, LocalAiEngine (Whisper).

use flip_lib::core::policy::{direct_outputs as outputs, EngineCapabilities};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

// ---- Upstream 1.0.4 format lists, copied verbatim ------------------------------------------

const IMAGE_FORMATS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "gif", "tiff", "tif", "ico", "wdp", "jxr",
];

const PDF_TO_IMAGE: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp"];
const PDF_TO_TEXT: &[&str] = &["txt", "md", "html", "json", "docx", "odt", "rtf"];
const IMAGE_TO_PDF: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp"];
const TEXT_TO_PDF: &[&str] = &[
    "txt", "md", "html", "rtf", "docx", "odt", "xlsx", "xlsm", "xltx", "xls", "ods", "csv", "tsv",
    "json", "yaml", "xml",
];

const ARCHIVE_NATIVE_IN: &[&str] = &["zip", "tar", "gz", "tgz", "cbz", "epub"];
const ARCHIVE_EXTENDED_IN: &[&str] = &["7z", "rar"];
/// `7z` is added when the system `tar` (libarchive) exists, which macOS always has.
const ARCHIVE_OUT: &[&str] = &["zip", "tar", "gz", "tgz", "7z"];

const DATA_IN: &[&str] = &[
    "json", "jsonl", "csv", "tsv", "xml", "yaml", "yml", "toml", "ini",
];
const DATA_EXTRA_OUT: &[&str] = &["html", "md"];

const OOXML_DOC_TEXT: &[&str] = &["txt", "md", "html", "docx", "odt", "rtf"];
const OOXML_SHEETS: &[&str] = &["xlsx", "xlsm", "xltx", "xls", "ods"];
const OOXML_SHEET_OUT: &[&str] = &["csv", "tsv", "json", "xml", "yaml", "html", "md"];
const OOXML_TABULAR_TO_XLSX: &[&str] = &["csv", "tsv", "json", "xml", "yaml", "yml"];

const MESH: &[&str] = &["stl", "obj", "ply", "glb", "gltf", "3mf", "dae", "fbx"];
const VECTOR: &[&str] = &["svg", "dxf"];
const MESH_RASTER_OUT: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp"];
const GEO: &[&str] = &["gpx", "kml", "geojson"];

const FF_VIDEO: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "flv", "wmv", "ts", "m2ts", "gif", "m4v", "3gp", "vob",
    "ogv", "mpg", "mpeg", "asf", "f4v", "rmvb", "divx", "xvid", "hevc",
];
const FF_AUDIO: &[&str] = &[
    "mp3", "wav", "flac", "aac", "m4a", "ogg", "opus", "wma", "aiff", "alac", "ac3", "eac3", "dts",
    "mp2", "mka", "amr", "wv", "ra", "voc", "au", "caf",
];
const FF_AUDIO_INPUT_ONLY: &[&str] = &["ape"];
const FF_SUBTITLES: &[&str] = &["srt", "vtt", "ass"];

const PANDOC: &[&str] = &[
    "md", "markdown", "rst", "tex", "typ", "adoc", "org", "ipynb", "html", "htm", "docx", "odt",
    "epub", "rtf", "pptx", "txt",
];

const LIBREOFFICE_IN: &[&str] = &[
    "doc", "docx", "odt", "rtf", "wps", "pages", "xls", "xlsx", "xlsm", "xltx", "xlsb", "ods",
    "csv", "numbers", "ppt", "pptx", "odp", "key", "pub",
];
const LIBREOFFICE_OUT: &[&str] = &[
    "pdf", "docx", "odt", "rtf", "xlsx", "ods", "pptx", "odp", "html", "txt",
];

const CALIBRE_OUT: &[&str] = &[
    "epub", "kepub", "mobi", "azw3", "fb2", "lit", "lrf", "pdb", "pdf", "txt",
];

const WHISPER_IN: &[&str] = &[
    "mp3", "wav", "m4a", "mp4", "mkv", "ogg", "opus", "flac", "aac", "mov", "webm", "avi",
];
const WHISPER_OUT: &[&str] = &["srt", "vtt", "txt", "md"];

/// Formats that only exist on Windows: never expected from the macOS port.
const WINDOWS_ONLY: &[&str] = &["wdp", "jxr"];

const GAPS_FILE: &str = "tests/fixtures/flip-1.0.4-gaps.txt";

// ---- Edge construction, mirroring the upstream constructors -------------------------------

fn cross(edges: &mut Vec<(String, String)>, srcs: &[&str], dsts: &[&str]) {
    for s in srcs {
        for d in dsts {
            if s != d {
                edges.push((s.to_string(), d.to_string()));
            }
        }
    }
}

pub(crate) fn upstream_edges() -> Vec<(String, String)> {
    let mut e = Vec::new();
    // ImageEngine
    cross(&mut e, IMAGE_FORMATS, IMAGE_FORMATS);
    // PdfEngine
    cross(&mut e, &["pdf"], &["pdfa"]);
    cross(&mut e, &["pdf"], PDF_TO_IMAGE);
    cross(&mut e, &["pdf"], PDF_TO_TEXT);
    cross(&mut e, IMAGE_TO_PDF, &["pdf", "pdfa"]);
    cross(&mut e, TEXT_TO_PDF, &["pdf"]);
    let text_to_pdfa: Vec<&str> = TEXT_TO_PDF
        .iter()
        .copied()
        .filter(|s| !matches!(*s, "docx" | "odt" | "rtf"))
        .collect();
    cross(&mut e, &text_to_pdfa, &["pdfa"]);
    // ArchiveEngine
    cross(&mut e, ARCHIVE_NATIVE_IN, ARCHIVE_OUT);
    cross(&mut e, ARCHIVE_EXTENDED_IN, ARCHIVE_OUT);
    // DataSerializationEngine
    let data_out: Vec<&str> = DATA_IN.iter().chain(DATA_EXTRA_OUT).copied().collect();
    cross(&mut e, DATA_IN, &data_out);
    // OfficeOpenXmlEngine
    cross(&mut e, OOXML_DOC_TEXT, OOXML_DOC_TEXT);
    cross(&mut e, &["txt", "md"], &["json", "csv"]);
    cross(&mut e, OOXML_SHEETS, OOXML_SHEET_OUT);
    cross(&mut e, OOXML_TABULAR_TO_XLSX, &["xlsx"]);
    cross(&mut e, &["pptx"], &["txt", "md", "html"]);
    // Mesh3DVectorGeoEngine
    cross(&mut e, MESH, MESH);
    cross(&mut e, MESH, MESH_RASTER_OUT);
    cross(&mut e, MESH, &["gif", "pdf"]);
    cross(&mut e, MESH, VECTOR);
    cross(&mut e, VECTOR, VECTOR);
    cross(&mut e, VECTOR, MESH_RASTER_OUT);
    cross(&mut e, VECTOR, &["pdf"]);
    cross(&mut e, GEO, GEO);
    // FfmpegEngine
    cross(&mut e, FF_VIDEO, FF_VIDEO);
    cross(&mut e, FF_VIDEO, FF_AUDIO);
    let audio_in: Vec<&str> = FF_AUDIO
        .iter()
        .chain(FF_AUDIO_INPUT_ONLY)
        .copied()
        .collect();
    cross(&mut e, &audio_in, FF_AUDIO);
    cross(&mut e, FF_VIDEO, FF_SUBTITLES);
    cross(&mut e, FF_SUBTITLES, FF_SUBTITLES);
    // PandocEngine
    cross(&mut e, PANDOC, PANDOC);
    // LibreOfficeEngine
    cross(&mut e, &["docx"], &["doc"]);
    cross(&mut e, LIBREOFFICE_IN, LIBREOFFICE_OUT);
    // CalibreEngine
    let calibre_in: Vec<&str> = CALIBRE_OUT.iter().chain(&["cbz"]).copied().collect();
    cross(&mut e, &calibre_in, CALIBRE_OUT);
    // LocalAiEngine (Whisper)
    cross(&mut e, WHISPER_IN, WHISPER_OUT);
    e
}

/// Upstream extension → the port's format token.
fn token(ext: &str) -> String {
    match ext {
        "jpeg" => "JPG".into(),
        "tif" => "TIFF".into(),
        "markdown" => "MD".into(),
        "htm" => "HTML".into(),
        "yml" => "YAML".into(),
        "pdfa" => "PDFA".into(),
        other => other.to_ascii_uppercase(),
    }
}

/// Port tokens that satisfy an upstream target. The port's Whisper target is `TRANSCRIBE` (a `.txt`).
pub(crate) fn port_covers(have: &[String], src: &str, dst: &str) -> bool {
    let want = token(dst);
    if have.contains(&want) {
        return true;
    }
    let is_av =
        FF_VIDEO.contains(&src) || FF_AUDIO.contains(&src) || FF_AUDIO_INPUT_ONLY.contains(&src);
    want == "TXT" && is_av && have.iter().any(|h| h == "TRANSCRIBE")
}

fn computed_gaps() -> BTreeMap<String, BTreeSet<String>> {
    let caps = EngineCapabilities::all();
    let mut by_src: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut cache: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (src, dst) in upstream_edges() {
        if WINDOWS_ONLY.contains(&src.as_str()) || WINDOWS_ONLY.contains(&dst.as_str()) {
            continue;
        }
        if token(&src) == token(&dst) {
            continue;
        }
        let have = cache.entry(src.clone()).or_insert_with(|| {
            outputs(
                &[PathBuf::from(format!("/tmp/flip-parity/sample.{src}"))],
                &caps,
            )
        });
        if !port_covers(have, &src, &dst) {
            by_src.entry(src.clone()).or_default().insert(token(&dst));
        }
    }
    by_src
}

fn render(gaps: &BTreeMap<String, BTreeSet<String>>) -> String {
    let total: usize = gaps.values().map(BTreeSet::len).sum();
    let mut out = String::new();
    out.push_str("# Direct conversions FLIP 1.0.4 offers that this port does not (one line per source extension).\n");
    out.push_str("# Generated by tests/original_flip_1_0_4_parity.rs; regenerate with FLIP_UPDATE_PARITY=1.\n");
    out.push_str(&format!(
        "# {} source extensions, {} missing conversions.\n",
        gaps.len(),
        total
    ));
    for (src, dsts) in gaps {
        let list: Vec<&str> = dsts.iter().map(String::as_str).collect();
        out.push_str(&format!("{src}: {}\n", list.join(" ")));
    }
    out
}

fn parse(text: &str) -> BTreeMap<String, BTreeSet<String>> {
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(src, dsts)| {
            (
                src.trim().to_string(),
                dsts.split_whitespace().map(str::to_string).collect(),
            )
        })
        .collect()
}

#[test]
fn gaps_against_flip_1_0_4_match_the_checked_in_ledger() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = root.join(GAPS_FILE);
    let gaps = computed_gaps();

    if std::env::var_os("FLIP_UPDATE_PARITY").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, render(&gaps)).unwrap();
        return;
    }

    let recorded = parse(&std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!("{GAPS_FILE} is missing ({e}); create it with FLIP_UPDATE_PARITY=1")
    }));

    let mut regressions = Vec::new();
    for (src, dsts) in &gaps {
        for d in dsts {
            if !recorded.get(src).is_some_and(|r| r.contains(d)) {
                regressions.push(format!(".{src} → {d}"));
            }
        }
    }
    let mut closed = Vec::new();
    for (src, dsts) in &recorded {
        for d in dsts {
            if !gaps.get(src).is_some_and(|g| g.contains(d)) {
                closed.push(format!(".{src} → {d}"));
            }
        }
    }
    assert!(
        regressions.is_empty(),
        "the port no longer offers conversions it had: {regressions:?}"
    );
    assert!(
        closed.is_empty(),
        "these gaps are now covered, update {GAPS_FILE} with FLIP_UPDATE_PARITY=1: {closed:?}"
    );
}

#[test]
fn the_wave2_formats_close_their_gaps() {
    // Guard for the wave-2 work: these targets must never reappear in the ledger.
    let caps = EngineCapabilities::all();
    let outputs_for = |ext: &str| {
        outputs(
            &[PathBuf::from(format!("/tmp/flip-parity/sample.{ext}"))],
            &caps,
        )
    };

    let mp4 = outputs_for("mp4");
    for covered in [
        "HEVC", "MPEG", "MPG", "DIVX", "XVID", "RMVB", "MD", "FLAC", "OGG", "OPUS", "AAC", "AIFF",
        "ALAC", "CAF", "DTS", "RA", "WMA",
    ] {
        assert!(mp4.contains(&covered.to_string()), "mp4 missing {covered}");
    }
    let wav = outputs_for("wav");
    for covered in ["DTS", "RA", "WMA", "MD"] {
        assert!(wav.contains(&covered.to_string()), "wav missing {covered}");
    }
    for ext in [
        "json", "csv", "yaml", "xml", "toml", "xlsx", "tsv", "jsonl", "ini",
    ] {
        let have = outputs_for(ext);
        for covered in ["TSV", "INI", "JSONL"] {
            if token(ext) != covered {
                assert!(
                    have.contains(&covered.to_string()),
                    "{ext} missing {covered}"
                );
            }
        }
    }
    for ext in ["zip", "tar", "gz", "tgz", "7z", "rar", "cbz"] {
        assert!(
            outputs_for(ext).iter().any(|o| o == "UNZIP"),
            ".{ext} must offer UNZIP"
        );
    }
    for ext in ["png", "jpg", "webp", "bmp"] {
        assert!(
            outputs_for(ext).contains(&"PDFA".to_string()),
            "{ext} missing PDFA with Ghostscript"
        );
    }
    for ext in [
        "hevc", "mpeg", "mpg", "ra", "tsv", "jsonl", "ini", "tar", "gz", "tgz", "7z", "rar", "cbz",
    ] {
        assert!(!outputs_for(ext).is_empty(), ".{ext} must be recognised");
    }
}

#[test]
fn the_new_ffmpeg_containers_and_subtitles_close_their_gaps() {
    // Guard for the wave-1 media work: these must never reappear in the ledger.
    let gaps = computed_gaps();
    for src in [
        "mp4", "mkv", "ac3", "eac3", "wv", "mp2", "au", "voc", "mka", "3gp", "ts", "flv", "vob",
        "srt", "vtt", "ass",
    ] {
        let missing = gaps.get(src).cloned().unwrap_or_default();
        for covered in [
            "AC3", "EAC3", "WV", "MP2", "AU", "VOC", "MKA", "3GP", "TS", "M2TS", "FLV", "F4V",
            "ASF", "VOB", "WMV", "OGV",
        ] {
            if FF_SUBTITLES.contains(&src) {
                continue;
            }
            assert!(
                !missing.contains(covered),
                ".{src} → {covered} must be offered by the port"
            );
        }
        if FF_SUBTITLES.contains(&src) || FF_VIDEO.contains(&src) {
            for sub in ["SRT", "VTT", "ASS"] {
                if token(src) != sub {
                    assert!(
                        !missing.contains(sub),
                        ".{src} → {sub} must be offered by the port"
                    );
                }
            }
        }
    }
}
