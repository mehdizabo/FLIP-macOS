use crate::core::preferences::{default_preferred_formats, AppPreferences};
use crate::core::route_planner::{
    canonical_extension, Capabilities, Category, Edge, FormatCatalog, Route, RoutePlanner,
    MAX_ROUTE_HOPS,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(target_os = "macos")]
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::Read;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use thiserror::Error;
use zip::ZipArchive;

pub const MAX_BATCH_FILES: usize = 128;
pub const MAX_REGULAR_FILE_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_MEDIA_FILE_BYTES: u64 = 2048 * 1024 * 1024;
pub const MAX_CONTAINER_ENTRIES: usize = 4096;
pub const MAX_CONTAINER_EXPANDED_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("Select between 1 and 128 files.")]
    InvalidBatchCount,
    #[error("Path is not absolute or local: {0}")]
    InvalidPath(String),
    #[error("File does not exist: {0}")]
    MissingFile(String),
    #[error("Directories cannot be converted directly: {0}")]
    DirectoryNotAllowed(String),
    #[error("Symbolic links and aliases are refused for safety: {0}")]
    SymlinkRefused(String),
    #[error("iCloud file is not downloaded locally: {0}")]
    CloudFileNotDownloaded(String),
    #[error("Network volumes are refused for conversions: {0}")]
    NetworkVolumeRefused(String),
    #[error("File exceeds size limit: {0}")]
    FileTooLarge(String),
    #[error("Container exceeds limit of 4096 internal entries.")]
    ContainerTooManyEntries,
    #[error("Expanded document exceeds 256 MiB safety limit.")]
    ContainerBombDetected,
    #[error("Invalid zip container: {0}")]
    InvalidContainer(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FormatFamily {
    Image,
    Data,
    Audio,
    Video,
    Pdf,
    Document,
    IWork,
    Archive,
    Mesh,
    Vector,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EngineCapabilities {
    pub ffmpeg: bool,
    pub pandoc: bool,
    pub pages: bool,
    pub numbers: bool,
    pub keynote: bool,
    /// Transcription is offered only when whisper binary, model and ffmpeg are all present.
    pub whisper: bool,
    /// PDF/A is offered only when Ghostscript, the native bridge and Ghostscript's sRGB profile are all present.
    pub ghostscript: bool,
}

impl EngineCapabilities {
    pub fn native_only() -> Self {
        Self::default()
    }

    pub fn all() -> Self {
        Self {
            ffmpeg: true,
            pandoc: true,
            pages: true,
            numbers: true,
            keynote: true,
            whisper: true,
            ghostscript: true,
        }
    }
}

pub const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff", "gif", "heic", "heif", "avif", "icns",
    "ico", "svg",
];
pub const DATA_EXTS: &[&str] = &[
    "json", "yaml", "yml", "toml", "xml", "csv", "xlsx", "xlsm", "xltx", "ods", "xls", "tsv",
    "jsonl", "ini",
];
pub const AUDIO_NATIVE_EXTS: &[&str] = &[
    "wav", "aiff", "aif", "m4a", "aac", "alac", "caf", "flac", "mp3",
];
pub const AUDIO_ALL_EXTS: &[&str] = &[
    "mp3", "wav", "flac", "ogg", "m4a", "aac", "wma", "opus", "aiff", "aif", "alac", "caf", "ac3",
    "eac3", "dts", "ape", "wv", "mp2", "amr", "au", "voc", "mka", "ra",
];
pub const AUDIO_FFMPEG_ONLY_EXTS: &[&str] = &[
    "ac3", "eac3", "dts", "ape", "wv", "mp2", "amr", "au", "voc", "mka",
];
pub const VIDEO_NATIVE_EXTS: &[&str] = &["mp4", "mov", "m4v"];
pub const VIDEO_ALL_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "avi", "mov", "wmv", "m4v", "3gp", "3g2", "ts", "m2ts", "mts", "flv",
    "f4v", "asf", "vob", "rm", "rmvb", "ogv", "m2v", "divx", "xvid", "hevc", "mpeg", "mpg",
];
pub const VIDEO_FFMPEG_ONLY_EXTS: &[&str] = &[
    "3gp", "3g2", "ts", "m2ts", "mts", "flv", "f4v", "asf", "vob", "rm", "rmvb", "ogv", "m2v",
    "divx", "xvid", "hevc", "mpeg", "mpg",
];
/// Subtitle text formats: recognised inputs, converted through the same FFmpeg engine.
pub const SUBTITLE_EXTS: &[&str] = &["srt", "vtt", "ass", "ssa"];
pub const DOC_NATIVE_EXTS: &[&str] = &[
    "txt", "md", "markdown", "html", "htm", "docx", "odt", "rtf", "doc", "epub", "fb2", "rst",
];
/// File extensions only readable/writable through Pandoc (LaTeX, Typst, AsciiDoc, Org, Jupyter, PowerPoint).
pub const DOC_PANDOC_ONLY_EXTS: &[&str] = &["tex", "typ", "adoc", "org", "ipynb", "pptx"];
pub const IWORK_EXTS: &[&str] = &["pages", "numbers", "key"];
pub const ARCHIVE_EXTS: &[&str] = &["zip", "tar", "gz", "tgz", "7z", "rar", "cbz"];
pub const GEO_EXTS: &[&str] = &["gpx", "kml", "geojson"];
/// 3D mesh formats (FLIP 1.0.4 parity: 8 formats cross-convert + render).
pub const MESH_EXTS: &[&str] = &["stl", "obj", "ply", "glb", "gltf", "3mf", "dae", "fbx"];
/// Vector formats outside the image family (svg stays in `IMAGE_EXTS`).
pub const VECTOR_EXTS: &[&str] = &["dxf"];

pub fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn canonical_format_for_ext(ext: &str) -> String {
    match ext.to_ascii_lowercase().as_str() {
        "jpeg" => "JPG".to_string(),
        "tif" => "TIFF".to_string(),
        "markdown" => "MD".to_string(),
        "htm" => "HTML".to_string(),
        "yml" => "YAML".to_string(),
        "heif" => "HEIC".to_string(),
        "aif" => "AIFF".to_string(),
        "ssa" => "ASS".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

pub fn family_for_ext(ext: &str) -> Option<FormatFamily> {
    let e = ext.to_ascii_lowercase();
    let es = e.as_str();
    if MESH_EXTS.contains(&es) {
        Some(FormatFamily::Mesh)
    } else if VECTOR_EXTS.contains(&es) {
        Some(FormatFamily::Vector)
    } else if IMAGE_EXTS.contains(&es) {
        Some(FormatFamily::Image)
    } else if DATA_EXTS.contains(&es) || GEO_EXTS.contains(&es) {
        Some(FormatFamily::Data)
    } else if AUDIO_ALL_EXTS.contains(&es) {
        Some(FormatFamily::Audio)
    } else if VIDEO_ALL_EXTS.contains(&es) {
        Some(FormatFamily::Video)
    } else if SUBTITLE_EXTS.contains(&es) {
        Some(FormatFamily::Document)
    } else if es == "pdf" {
        Some(FormatFamily::Pdf)
    } else if DOC_NATIVE_EXTS.contains(&es) || DOC_PANDOC_ONLY_EXTS.contains(&es) {
        Some(FormatFamily::Document)
    } else if IWORK_EXTS.contains(&es) {
        Some(FormatFamily::IWork)
    } else if ARCHIVE_EXTS.contains(&es) {
        Some(FormatFamily::Archive)
    } else {
        None
    }
}

pub fn is_media_ext(ext: &str) -> bool {
    let e = ext.to_ascii_lowercase();
    AUDIO_ALL_EXTS.contains(&e.as_str()) || VIDEO_ALL_EXTS.contains(&e.as_str())
}

pub fn is_subtitle_ext(ext: &str) -> bool {
    let e = ext.to_ascii_lowercase();
    SUBTITLE_EXTS.contains(&e.as_str())
}

/// Subtitle targets offered from a subtitle *or* video source (video subtitle extraction).
fn subtitle_targets() -> Vec<&'static str> {
    vec!["SRT", "VTT", "ASS"]
}

/// Wave-1 extended audio targets (containers with a reliable local FFmpeg encoder).
/// AMR is deliberately absent: this FFmpeg ships no AMR encoder, so it stays read-only.
fn extended_audio_targets() -> Vec<&'static str> {
    vec![
        "AC3", "EAC3", "WV", "MP2", "AU", "VOC", "MKA", "DTS", "RA", "WMA",
    ]
}

/// Wave-1 extended video targets (containers with a reliable local FFmpeg encoder).
fn extended_video_targets() -> Vec<&'static str> {
    vec![
        "3GP", "TS", "M2TS", "FLV", "F4V", "ASF", "VOB", "WMV", "OGV", "RM", "HEVC", "MPEG", "MPG",
        "DIVX", "XVID", "RMVB", "MD",
    ]
}

/// Targets a video-shaped FFmpeg source can reach. Shared by real video extensions and by GIF,
/// which FFmpeg also treats as a video container.
fn ffmpeg_video_targets(caps: &EngineCapabilities) -> Vec<&'static str> {
    let mut out = vec![
        "MP4", "MOV", "GIF", "M4A", "MP3", "WAV", "MKV", "WEBM", "AVI", "M4V",
    ];
    out.extend(extended_video_targets());
    // The audio track can be saved into every audio container the engine knows, as the
    // original FLIP offers from a video source.
    out.extend(["FLAC", "OGG", "OPUS", "AAC", "AIFF", "ALAC", "CAF"]);
    out.extend(extended_audio_targets());
    out.extend(subtitle_targets());
    if caps.whisper {
        out.push("TRANSCRIBE");
    }
    out
}

fn targets_for_single_ext(ext: &str, caps: &EngineCapabilities) -> Vec<&'static str> {
    match ext {
        e if IMAGE_EXTS.contains(&e) => {
            let mut out = vec![
                "PNG",
                "JPG",
                "WEBP",
                "HEIC",
                "PDF",
                "TIFF",
                "GIF",
                "BMP",
                "ICO",
                "ICNS",
                "TXT",
                "REMOVE_BG",
            ];
            // An image can reach PDF/A through an intermediate PDF, so it needs the same
            // Ghostscript capability a PDF source does.
            if caps.ghostscript {
                out.push("PDFA");
            }
            // SVG carries a vector source: DXF is a first-class target of its own.
            if e == "svg" {
                out.push("DXF");
            }
            // GIF is a video container too: FFmpeg converts it to the whole media matrix.
            if e == "gif" && caps.ffmpeg {
                for t in ffmpeg_video_targets(caps) {
                    if !out.contains(&t) {
                        out.push(t);
                    }
                }
            }
            out
        }
        e if GEO_EXTS.contains(&e) => vec!["GPX", "KML", "GEOJSON"],
        e if MESH_EXTS.contains(&e) => vec![
            "STL", "OBJ", "PLY", "GLB", "GLTF", "3MF", "DAE", "FBX", "PNG", "JPG", "WEBP", "BMP",
            "PDF", "GIF", "SVG", "DXF",
        ],
        e if VECTOR_EXTS.contains(&e) => vec!["SVG", "DXF", "PNG", "JPG", "WEBP", "BMP", "PDF"],
        e if DATA_EXTS.contains(&e) => {
            let mut out = vec![
                "JSON", "JSONL", "YAML", "TOML", "XML", "CSV", "TSV", "INI", "XLSX", "TXT", "HTML",
                "MD", "PDF",
            ];
            // PDF/A through an intermediate PDF, same capability as a PDF source.
            if caps.ghostscript {
                out.push("PDFA");
            }
            out
        }
        e if AUDIO_ALL_EXTS.contains(&e) => {
            if caps.ffmpeg {
                let mut out = vec![
                    "MP3", "M4A", "WAV", "FLAC", "AIFF", "ALAC", "CAF", "OGG", "OPUS", "AAC",
                ];
                out.extend(extended_audio_targets());
                out.push("MD");
                if caps.whisper {
                    out.push("TRANSCRIBE");
                    out.push("SRT");
                    out.push("VTT");
                }
                out
            } else if AUDIO_NATIVE_EXTS.contains(&e) {
                let mut out = vec!["M4A", "WAV", "FLAC", "AIFF", "ALAC", "CAF"];
                if caps.whisper {
                    out.push("TRANSCRIBE");
                    out.push("SRT");
                    out.push("VTT");
                }
                out
            } else {
                vec![]
            }
        }
        e if VIDEO_ALL_EXTS.contains(&e) => {
            if caps.ffmpeg {
                ffmpeg_video_targets(caps)
            } else if VIDEO_NATIVE_EXTS.contains(&e) {
                let mut out = vec!["MP4", "MOV", "M4V", "M4A", "WAV", "GIF"];
                if caps.whisper {
                    out.push("TRANSCRIBE");
                }
                out
            } else {
                vec![]
            }
        }
        "pdf" => {
            let mut out = vec![
                "PNG",
                "JPG",
                "WEBP",
                "HEIC",
                "TIFF",
                "BMP",
                "TXT",
                "DOCX",
                "MD",
                "HTML",
                "RTF",
                "ODT",
                "EPUB",
                "FB2",
                "RST",
                "JSON",
                "OPTIMIZE_PDF",
                "STRIP_METADATA",
            ];
            // PDF/A needs Ghostscript, so it is offered only when the capability is complete.
            if caps.ghostscript {
                out.push("PDFA");
            }
            out
        }
        e if DOC_NATIVE_EXTS.contains(&e) => {
            let mut out = vec![
                "PDF", "DOCX", "MD", "HTML", "TXT", "RTF", "ODT", "PNG", "JPG", "WEBP", "HEIC",
                "EPUB", "FB2", "RST",
            ];
            if caps.pandoc {
                out.extend(["ADOC", "IPYNB", "ORG", "TEX", "TYP", "PPTX"]);
            }
            // FLIP 1.0.4: plain text and Markdown become one record per non-empty line.
            if matches!(e, "txt" | "md" | "markdown") {
                out.extend(["JSON", "CSV"]);
            }
            // The .epub file itself is packed, like the ZIP every file gets.
            if e == "epub" {
                out.extend(["TAR", "TGZ", "GZ", "7Z"]);
            }
            // PDF/A through an intermediate PDF, same capability as a PDF source.
            if caps.ghostscript {
                out.push("PDFA");
            }
            out
        }
        e if DOC_PANDOC_ONLY_EXTS.contains(&e) => {
            if caps.pandoc {
                vec![
                    "PDF", "DOCX", "MD", "HTML", "TXT", "RTF", "ODT", "PNG", "JPG", "WEBP", "HEIC",
                    "EPUB", "FB2", "RST", "ADOC", "IPYNB", "ORG", "TEX", "TYP", "PPTX",
                ]
            } else {
                vec![]
            }
        }
        "pages" => {
            let mut out = vec!["PDF"];
            if caps.pages {
                out.extend_from_slice(&["DOCX", "RTF", "TXT", "EPUB"]);
            }
            out
        }
        "numbers" => {
            let mut out = vec!["PDF"];
            if caps.numbers {
                out.extend_from_slice(&["XLSX", "CSV"]);
            }
            out
        }
        "key" => {
            let mut out = vec!["PDF"];
            if caps.keynote {
                out.push("PPTX");
            }
            out
        }
        e if ARCHIVE_EXTS.contains(&e) => {
            let mut out = vec!["UNZIP", "ZIP", "TAR", "TGZ", "GZ", "7Z"];
            // A comic book archive is a folder of page images: it can become a book.
            if e == "cbz" {
                out.extend(["PDF", "EPUB", "TXT"]);
            }
            out
        }
        e if SUBTITLE_EXTS.contains(&e) => {
            if caps.ffmpeg {
                subtitle_targets()
            } else {
                vec![]
            }
        }
        _ => vec![],
    }
}

// ---- Multi-hop planning (Wave A) -----------------------------------------------------------

/// Output tokens that are actions, not file formats: they can never be an
/// intermediate hop of a planned chain (batch, directory and sidecar exporters).
const NON_ROUTABLE_TOKENS: &[&str] = &[
    "ZIP",
    "UNZIP",
    "TAR",
    "TGZ",
    "GZ",
    "7Z",
    "TRANSCRIBE",
    "REMOVE_BG",
    "OPTIMIZE_PDF",
    "STRIP_METADATA",
];

/// Every file extension the policy tables can receive as a source.
fn policy_source_extensions() -> BTreeSet<&'static str> {
    let mut out = BTreeSet::new();
    for table in [
        IMAGE_EXTS,
        DATA_EXTS,
        AUDIO_ALL_EXTS,
        VIDEO_ALL_EXTS,
        SUBTITLE_EXTS,
        DOC_NATIVE_EXTS,
        DOC_PANDOC_ONLY_EXTS,
        IWORK_EXTS,
        ARCHIVE_EXTS,
        GEO_EXTS,
        MESH_EXTS,
        VECTOR_EXTS,
    ] {
        out.extend(table.iter().copied());
    }
    out.insert("pdf");
    out
}

/// The extension a wheel token stands for, when a chain may pass through it.
fn route_node_extension(token: &str) -> Option<String> {
    let upper = token.trim().to_ascii_uppercase();
    if NON_ROUTABLE_TOKENS.contains(&upper.as_str()) {
        return None;
    }
    let ext = upper.to_ascii_lowercase();
    let canonical = canonical_extension(&ext);
    if canonical == "pdfa" || family_for_ext(canonical).is_some() {
        Some(canonical.to_string())
    } else {
        None
    }
}

/// The engine the dispatcher actually runs for one direct policy edge.
///
/// Where the dispatcher chooses the engine internally (a document target that
/// native and Pandoc can both write), the tag stays neutral instead of guessing.
fn engine_for_policy_edge(
    source: &str,
    target_token: &str,
    caps: &EngineCapabilities,
) -> &'static str {
    let target = target_token.to_ascii_uppercase();
    let target_ext = target.to_ascii_lowercase();
    let target_is_media = matches!(
        family_for_ext(&target_ext),
        Some(FormatFamily::Audio | FormatFamily::Video)
    ) || is_subtitle_ext(&target_ext);

    if target == "PDFA" {
        return "ghostscript";
    }
    if IMAGE_EXTS.contains(&source) {
        // GIF is a video container too, and FFmpeg is what turns it into media.
        if source == "gif" && target_is_media {
            return "ffmpeg";
        }
        return "image_builtin";
    }
    if VECTOR_EXTS.contains(&source) {
        return "vector_builtin";
    }
    if GEO_EXTS.contains(&source) {
        return "geo_builtin";
    }
    if DATA_EXTS.contains(&source) {
        return "data_builtin";
    }
    if MESH_EXTS.contains(&source) {
        return "mesh_builtin";
    }
    if AUDIO_ALL_EXTS.contains(&source) || VIDEO_ALL_EXTS.contains(&source) {
        if caps.whisper
            && AUDIO_ALL_EXTS.contains(&source)
            && matches!(target.as_str(), "SRT" | "VTT")
        {
            return "whisper";
        }
        return if caps.ffmpeg {
            "ffmpeg"
        } else {
            "native_audio"
        };
    }
    if SUBTITLE_EXTS.contains(&source) {
        return if caps.ffmpeg {
            "ffmpeg"
        } else {
            "native_audio"
        };
    }
    if source == "pdf" {
        return "pdf_builtin";
    }
    if IWORK_EXTS.contains(&source) {
        return "iwork_bridge";
    }
    if ARCHIVE_EXTS.contains(&source) {
        return "archive_builtin";
    }
    if DOC_NATIVE_EXTS.contains(&source) || DOC_PANDOC_ONLY_EXTS.contains(&source) {
        if matches!(
            target.as_str(),
            "TEX" | "TYP" | "ADOC" | "ORG" | "IPYNB" | "PPTX"
        ) {
            return "pandoc";
        }
        return "document";
    }
    "native"
}

/// [`FormatCatalog`] backed by the policy's own extension tables.
struct PolicyCatalog;

static POLICY_CATALOG: PolicyCatalog = PolicyCatalog;

impl FormatCatalog for PolicyCatalog {
    fn category(&self, extension: &str) -> Option<Category> {
        let ext = extension.to_ascii_lowercase();
        let e = ext.as_str();
        if MESH_EXTS.contains(&e) {
            Some(Category::Model3D)
        } else if VECTOR_EXTS.contains(&e) {
            Some(Category::Cad)
        } else if IMAGE_EXTS.contains(&e) {
            if e == "svg" {
                Some(Category::Vector)
            } else {
                Some(Category::RasterAndRaw)
            }
        } else if DATA_EXTS.contains(&e) {
            Some(Category::DataAndConfig)
        } else if GEO_EXTS.contains(&e) {
            Some(Category::Geospatial)
        } else if AUDIO_ALL_EXTS.contains(&e) {
            Some(Category::Audio)
        } else if VIDEO_ALL_EXTS.contains(&e) {
            Some(Category::Video)
        } else if SUBTITLE_EXTS.contains(&e) {
            Some(Category::Subtitle)
        } else if matches!(e, "pdf" | "pdfa") {
            Some(Category::Pdf)
        } else if e == "pptx" {
            Some(Category::Presentation)
        } else if matches!(
            e,
            "txt"
                | "md"
                | "markdown"
                | "html"
                | "htm"
                | "rst"
                | "tex"
                | "typ"
                | "adoc"
                | "org"
                | "ipynb"
        ) {
            Some(Category::TextAndMarkup)
        } else if DOC_NATIVE_EXTS.contains(&e)
            || DOC_PANDOC_ONLY_EXTS.contains(&e)
            || IWORK_EXTS.contains(&e)
        {
            Some(Category::DocumentAndEmail)
        } else if ARCHIVE_EXTS.contains(&e) {
            Some(Category::ArchiveAndDisk)
        } else {
            None
        }
    }
}

/// The chain graph: only the current direct, capability-filtered targets, with
/// non-executable intermediates dropped. Broadened `outputs` is never an input.
fn policy_route_edges(caps: &EngineCapabilities) -> Vec<Edge> {
    let mut edges = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for source in policy_source_extensions() {
        let probe = format!("probe.{source}");
        for token in direct_outputs(&[probe.as_str()], caps) {
            let Some(target) = route_node_extension(&token) else {
                continue;
            };
            if target == source {
                continue;
            }
            if !seen.insert((source.to_string(), target.clone())) {
                continue;
            }
            let engine = engine_for_policy_edge(source, &token, caps);
            edges.push(Edge::new(source, target, engine, 1));
        }
    }
    edges
}

/// Builds the route graph once per capability set; the planner is then queried per source.
fn planner_for(caps: &EngineCapabilities) -> Arc<RoutePlanner<'static>> {
    static CACHE: OnceLock<Mutex<HashMap<EngineCapabilities, Arc<RoutePlanner<'static>>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(planner) = guard.get(caps) {
        return Arc::clone(planner);
    }
    let edges = policy_route_edges(caps);
    let capabilities = Capabilities::from_edges(&edges);
    let planner = Arc::new(RoutePlanner::new(&edges, &capabilities, &POLICY_CATALOG));
    guard.insert(*caps, Arc::clone(&planner));
    planner
}

/// Plans every route for the given sources from one shared graph.
fn planned_routes(
    extensions: &[String],
    caps: &EngineCapabilities,
) -> BTreeMap<String, BTreeMap<String, Route>> {
    let planner = planner_for(caps);
    extensions
        .iter()
        .map(|ext| (ext.clone(), planner.find_routes(ext, MAX_ROUTE_HOPS)))
        .collect()
}

/// Multi-hop targets of one source, as wheel tokens, cheapest first.
fn chain_targets(routes: &BTreeMap<String, Route>) -> Vec<String> {
    let mut planned: Vec<(usize, u64, String)> = routes
        .values()
        .filter(|route| route.hops.len() >= 2)
        .map(|route| {
            (
                route.hops.len(),
                route.total_cost,
                canonical_format_for_ext(&route.target),
            )
        })
        .collect();
    planned.sort();
    let mut out = Vec::new();
    for (_, _, token) in planned {
        if !out.contains(&token) {
            out.push(token);
        }
    }
    out
}

/// The execution contract for a planned chain: `None` when the target is direct
/// (or unreachable), otherwise the ordered executable target tokens of the
/// cheapest multi-hop plan, final token included.
pub fn planned_conversion_hops(
    source_ext: &str,
    target_format: &str,
    caps: &EngineCapabilities,
) -> Option<Vec<String>> {
    let source = source_ext
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let target = target_format
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let target = canonical_extension(&target).to_string();
    if source.is_empty() || target.is_empty() {
        return None;
    }
    let extensions = [source.clone()];
    let routes = planned_routes(&extensions, caps);
    let route = routes.get(&source)?.get(&target)?;
    if route.hops.len() < 2 {
        return None;
    }
    Some(
        route
            .hops
            .iter()
            .map(|hop| canonical_format_for_ext(&hop.target))
            .collect(),
    )
}

/// Capability-filtered direct targets (the historical `outputs` behaviour).
pub fn direct_outputs<P: AsRef<Path>>(paths: &[P], caps: &EngineCapabilities) -> Vec<String> {
    if paths.is_empty() || paths.len() > MAX_BATCH_FILES {
        return Vec::new();
    }

    if paths.len() == 1 {
        let single = paths[0].as_ref();
        if single.is_dir() {
            let ext = ext_lower(single);
            if IWORK_EXTS.contains(&ext.as_str()) {
                let same = canonical_format_for_ext(&ext);
                return targets_for_single_ext(&ext, caps)
                    .into_iter()
                    .filter(|t| *t != same)
                    .map(String::from)
                    .collect();
            }
            // A plain folder can only be archived, next to the folder itself.
            return vec!["ZIP".to_string()];
        }
        let ext = ext_lower(single);
        let same = canonical_format_for_ext(&ext);
        let mut out: Vec<String> = targets_for_single_ext(&ext, caps)
            .into_iter()
            .filter(|t| *t != same)
            .map(String::from)
            .collect();
        if !ARCHIVE_EXTS.contains(&ext.as_str()) && !out.iter().any(|f| f == "ZIP") {
            out.push("ZIP".to_string());
        }
        return out;
    }

    let mut shared: Option<Vec<String>> = None;
    let mut seen_exts: HashSet<String> = HashSet::new();
    for p in paths {
        if p.as_ref().is_dir() {
            return Vec::new();
        }
        let ext = ext_lower(p.as_ref());
        if !seen_exts.insert(ext.clone()) {
            continue;
        }
        let same = canonical_format_for_ext(&ext);
        let filtered: Vec<String> = targets_for_single_ext(&ext, caps)
            .into_iter()
            .filter(|t| *t != same && *t != "UNZIP")
            .map(String::from)
            .collect();

        shared = match shared {
            None => Some(filtered),
            Some(prev) => {
                let set: HashSet<&str> = filtered.iter().map(String::as_str).collect();
                Some(
                    prev.into_iter()
                        .filter(|fmt| set.contains(fmt.as_str()))
                        .collect(),
                )
            }
        };
    }

    shared.unwrap_or_default()
}

/// Wheel targets: the direct list, in its original order, followed by safe
/// multi-hop targets. A mixed selection keeps a format only when every file
/// reaches it, directly or through a chain.
pub fn outputs<P: AsRef<Path>>(paths: &[P], caps: &EngineCapabilities) -> Vec<String> {
    let direct = direct_outputs(paths, caps);
    if paths.is_empty() || paths.len() > MAX_BATCH_FILES {
        return direct;
    }
    // A lone plain folder is archived as-is; only an iWork package routes like
    // its file extension.
    if paths.len() == 1 {
        let single = paths[0].as_ref();
        if single.is_dir() && !IWORK_EXTS.contains(&ext_lower(single).as_str()) {
            return direct;
        }
    }
    if paths.len() > 1 && paths.iter().any(|p| p.as_ref().is_dir()) {
        return direct;
    }

    let extensions: Vec<String> = paths.iter().map(|p| ext_lower(p.as_ref())).collect();
    let mut unique_extensions: Vec<String> = Vec::new();
    for ext in extensions {
        if !unique_extensions.contains(&ext) {
            unique_extensions.push(ext);
        }
    }
    let routes = planned_routes(&unique_extensions, caps);

    if paths.len() == 1 {
        let mut out = direct;
        for token in chain_targets(&routes[&unique_extensions[0]]) {
            if !out.contains(&token) {
                out.push(token);
            }
        }
        return out;
    }

    let mut intersection: Option<Vec<String>> = None;
    for ext in &unique_extensions {
        let same = canonical_format_for_ext(ext);
        let mut full: Vec<String> = targets_for_single_ext(ext, caps)
            .into_iter()
            .filter(|t| *t != same && *t != "UNZIP")
            .map(String::from)
            .collect();
        for token in chain_targets(&routes[ext]) {
            if !full.contains(&token) {
                full.push(token);
            }
        }
        intersection = Some(match intersection {
            None => full,
            Some(prev) => prev.into_iter().filter(|t| full.contains(t)).collect(),
        });
    }
    intersection.unwrap_or_default()
}

/// One file-type group of a (possibly mixed) selection: every file of a family, with the
/// targets that selection of just those files would offer. Serialized to the frontend as
/// `{ family, label, extensions, count, targets }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileGroup {
    pub family: Option<FormatFamily>,
    pub label: String,
    pub extensions: Vec<String>,
    pub count: usize,
    pub targets: Vec<String>,
}

fn family_group_label(family: Option<FormatFamily>) -> &'static str {
    match family {
        Some(FormatFamily::Image) => "Images",
        Some(FormatFamily::Pdf) => "PDF",
        Some(FormatFamily::Document) => "Documents",
        Some(FormatFamily::Data) => "Data",
        Some(FormatFamily::Audio) => "Audio",
        Some(FormatFamily::Video) => "Video",
        Some(FormatFamily::IWork) => "iWork",
        Some(FormatFamily::Archive) => "Archives",
        Some(FormatFamily::Mesh) => "3D",
        Some(FormatFamily::Vector) => "Vector",
        None => "Other",
    }
}

/// Groups a selection by file family so a mixed selection can be converted one type at a
/// time ("Group by type"). One entry per family present, in first-appearance order; files
/// with an unknown extension form the `None` ("Other") group. Each group's `targets` is
/// exactly `outputs()` for that group's files alone, so the whole-selection intersection
/// (`compatible_formats`) is untouched.
pub fn groups_for_paths<P: AsRef<Path>>(paths: &[P], caps: &EngineCapabilities) -> Vec<FileGroup> {
    if paths.is_empty() || paths.len() > MAX_BATCH_FILES {
        return Vec::new();
    }
    let mut buckets: Vec<(Option<FormatFamily>, Vec<&Path>)> = Vec::new();
    for p in paths {
        let path = p.as_ref();
        let family = family_for_ext(&ext_lower(path));
        match buckets.iter_mut().find(|(fam, _)| *fam == family) {
            Some((_, members)) => members.push(path),
            None => buckets.push((family, vec![path])),
        }
    }
    buckets
        .into_iter()
        .map(|(family, members)| {
            let targets = outputs(&members, caps);
            let mut extensions: Vec<String> = Vec::new();
            for member in &members {
                let ext = ext_lower(member);
                if !ext.is_empty() && !extensions.contains(&ext) {
                    extensions.push(ext);
                }
            }
            extensions.sort();
            FileGroup {
                family,
                label: family_group_label(family).to_string(),
                extensions,
                count: members.len(),
                targets,
            }
        })
        .collect()
}

pub fn batch_actions<P: AsRef<Path>>(paths: &[P]) -> Vec<String> {
    // A single folder is offered ZIP as its per-file format (see `outputs`); the ZIP
    // batch path then archives the whole tree next to the folder.
    if paths.len() == 1 && paths[0].as_ref().is_dir() {
        let ext = ext_lower(paths[0].as_ref());
        if !IWORK_EXTS.contains(&ext.as_str()) {
            return vec!["ZIP".to_string()];
        }
    }
    if paths.len() < 2 || paths.len() > MAX_BATCH_FILES {
        return Vec::new();
    }
    let has_dir = paths.iter().any(|p| p.as_ref().is_dir());
    let exts: Vec<String> = paths.iter().map(|p| ext_lower(p.as_ref())).collect();
    let mut actions = Vec::new();
    if exts.iter().all(|e| IMAGE_EXTS.contains(&e.as_str())) {
        actions.push("COMBINE_PDF".to_string());
        actions.push("ANIMATE_GIF".to_string());
    } else if exts.iter().all(|e| e == "pdf") {
        actions.push("MERGE_PDF".to_string());
    }
    if !has_dir {
        actions.push("ZIP".to_string());
    }
    actions
}

pub fn order_formats(
    outputs: &[String],
    family: Option<FormatFamily>,
    prefs: Option<&AppPreferences>,
) -> Vec<String> {
    let default_map = default_preferred_formats();
    let pref_map = prefs.map(|p| &p.preferred_formats).unwrap_or(&default_map);

    let preferred_list: Vec<&str> = match family {
        Some(FormatFamily::Archive) => vec!["UNZIP", "ZIP"],
        Some(fam) => {
            let key = match fam {
                FormatFamily::Image => "image",
                FormatFamily::Pdf => "pdf",
                FormatFamily::Document | FormatFamily::IWork => "document",
                FormatFamily::Data => "data",
                FormatFamily::Audio => "audio",
                FormatFamily::Video => "video",
                FormatFamily::Mesh => "mesh",
                FormatFamily::Vector => "vector",
                FormatFamily::Archive => unreachable!(),
            };
            pref_map
                .get(key)
                .or_else(|| default_map.get(key))
                .map(|v| v.iter().map(String::as_str).collect())
                .unwrap_or_default()
        }
        None => vec![
            "DOCX",
            "PDF",
            "OPTIMIZE_PDF",
            "PDFA",
            "HTML",
            "MD",
            "TXT",
            "RTF",
            "ODT",
            "EPUB",
            "FB2",
            "RST",
            "JSON",
            "YAML",
            "TOML",
            "XML",
            "CSV",
            "XLSX",
            "PNG",
            "JPG",
            "WEBP",
            "HEIC",
            "REMOVE_BG",
            "TIFF",
            "GIF",
            "BMP",
            "ICO",
            "ICNS",
            "MP4",
            "MOV",
            "M4A",
            "MP3",
            "WAV",
            "FLAC",
            "AIFF",
            "ALAC",
            "CAF",
            "OGG",
            "OPUS",
            "AAC",
            "TRANSCRIBE",
            "MKV",
            "WEBM",
            "AVI",
            "M4V",
            "UNZIP",
            "ZIP",
        ],
    };

    let available: HashSet<&str> = outputs.iter().map(String::as_str).collect();
    let mut ordered: Vec<String> = preferred_list
        .into_iter()
        .filter(|fmt| available.contains(*fmt))
        .map(String::from)
        .collect();
    for fmt in outputs {
        if !ordered.contains(fmt) {
            ordered.push(fmt.clone());
        }
    }
    ordered
}

pub fn availability_message<P: AsRef<Path>>(paths: &[P], caps: &EngineCapabilities) -> String {
    if paths.is_empty() {
        return "Drop local files here".to_string();
    }
    if !outputs(paths, caps).is_empty() || !batch_actions(paths).is_empty() {
        return String::new();
    }

    let format_ext_label = |p: &Path| -> String {
        let ext = ext_lower(p).to_ascii_uppercase();
        if ext.is_empty() {
            "no extension".to_string()
        } else if ext.len() > 18 {
            ext.chars().take(18).collect()
        } else {
            ext
        }
    };

    let mut unsupported: Vec<String> = Vec::new();
    let mut listed: Vec<String> = Vec::new();

    for p in paths {
        let single = [p.as_ref()];
        let label = format_ext_label(p.as_ref());
        if outputs(&single, caps).is_empty()
            && !unsupported.contains(&label)
            && unsupported.len() < 4
        {
            unsupported.push(label.clone());
        }
        if !listed.contains(&label) && listed.len() < 4 {
            listed.push(label);
        }
    }

    let count_line = if paths.len() == 1 {
        "1 file selected".to_string()
    } else {
        format!("{} files selected", paths.len())
    };

    let detail_line = if !unsupported.is_empty() {
        format!("\nUnsupported: {}", unsupported.join(", "))
    } else if !listed.is_empty() {
        format!("\nIncompatible formats: {}", listed.join(", "))
    } else {
        String::new()
    };

    format!("{count_line}{detail_line}\nNo common output format")
}

#[cfg(target_os = "macos")]
fn is_local_filesystem(path: &Path) -> bool {
    let Ok(cstr) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(cstr.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    // MNT_LOCAL (0x00001000 on macOS) indicates a local mount
    if (stat.f_flags & libc::MNT_LOCAL as u32) != 0 {
        return true;
    }
    // Check filesystem type string fallback for APFS/HFS in virtualized mounts
    let fstype = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .to_ascii_lowercase();
    matches!(fstype.as_str(), "apfs" | "hfs" | "tmpfs" | "devfs")
}

#[cfg(not(target_os = "macos"))]
fn is_local_filesystem(_path: &Path) -> bool {
    true
}

#[cfg(target_os = "macos")]
fn is_finder_alias(path: &Path) -> bool {
    let Ok(cstr) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut buf = [0u8; 32];
    let rc = unsafe {
        libc::getxattr(
            cstr.as_ptr(),
            c"com.apple.FinderInfo".as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    // FinderInfo bytes 8..10 are big-endian Finder flags; bit 0x8000 (buf[8] & 0x80) is kIsAlias.
    rc >= 9 && (buf[8] & 0x80) != 0
}

#[cfg(not(target_os = "macos"))]
fn is_finder_alias(_path: &Path) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn is_dataless_icloud(path: &Path, meta: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    const SF_DATALESS: u32 = 0x4000_0000;
    if (meta.st_flags() & SF_DATALESS) != 0 {
        return true;
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name.starts_with('.') && name.ends_with(".icloud") {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "macos"))]
fn is_dataless_icloud(path: &Path, _meta: &fs::Metadata) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with('.') && name.ends_with(".icloud"))
}

pub fn validate_input_files<P: AsRef<Path>>(paths: &[P]) -> Result<Vec<PathBuf>, PolicyError> {
    if paths.is_empty() || paths.len() > MAX_BATCH_FILES {
        return Err(PolicyError::InvalidBatchCount);
    }

    let mut seen = HashSet::new();
    let mut validated = Vec::with_capacity(paths.len());

    for raw in paths {
        let p = raw.as_ref();
        if !p.is_absolute() {
            return Err(PolicyError::InvalidPath(p.display().to_string()));
        }
        let meta = fs::symlink_metadata(p)
            .map_err(|_| PolicyError::MissingFile(p.display().to_string()))?;
        if meta.file_type().is_symlink() {
            return Err(PolicyError::SymlinkRefused(p.display().to_string()));
        }
        let ext = ext_lower(p);
        let is_iwork_package = matches!(ext.as_str(), "pages" | "numbers" | "key");
        // A lone plain folder is a valid input: the engine archives it next to the
        // folder (ZIP format). Folders in larger selections stay refused, as before.
        let is_single_folder = paths.len() == 1 && meta.is_dir() && !is_iwork_package;
        if meta.is_dir() {
            if !is_iwork_package && !is_single_folder {
                return Err(PolicyError::DirectoryNotAllowed(p.display().to_string()));
            }
        } else if !meta.is_file() {
            return Err(PolicyError::InvalidPath(p.display().to_string()));
        }
        if is_finder_alias(p) {
            return Err(PolicyError::SymlinkRefused(p.display().to_string()));
        }
        if is_dataless_icloud(p, &meta) {
            return Err(PolicyError::CloudFileNotDownloaded(p.display().to_string()));
        }
        if !is_local_filesystem(p) {
            return Err(PolicyError::NetworkVolumeRefused(p.display().to_string()));
        }

        let max_bytes = if is_media_ext(&ext) {
            MAX_MEDIA_FILE_BYTES
        } else {
            MAX_REGULAR_FILE_BYTES
        };
        if !meta.is_dir() && meta.len() > max_bytes {
            return Err(PolicyError::FileTooLarge(p.display().to_string()));
        }

        let dedup_key = match (
            p.parent().and_then(|d| fs::canonicalize(d).ok()),
            p.file_name(),
        ) {
            (Some(canon_dir), Some(fname)) => canon_dir.join(fname),
            _ => p.to_path_buf(),
        };
        if seen.insert(dedup_key) {
            validated.push(p.to_path_buf());
        }
    }

    Ok(validated)
}

pub fn validate_container(path: &Path) -> Result<(), PolicyError> {
    let ext = ext_lower(path);
    if !matches!(
        ext.as_str(),
        "docx" | "epub" | "odt" | "xlsx" | "xlsm" | "xltx" | "ods" | "pptx"
    ) {
        return Ok(());
    }
    let file = File::open(path).map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;

    if archive.len() > MAX_CONTAINER_ENTRIES {
        return Err(PolicyError::ContainerTooManyEntries);
    }

    let mut declared_total: u64 = 0;
    let mut actual_total: u64 = 0;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
        let declared = entry.size();
        declared_total = declared_total
            .checked_add(declared)
            .ok_or(PolicyError::ContainerBombDetected)?;
        if declared_total > MAX_CONTAINER_EXPANDED_BYTES {
            return Err(PolicyError::ContainerBombDetected);
        }
        // Also enforce actual decompressed stream total across ALL entries (guards forged zip headers)
        let mut buf = [0u8; 65536];
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
            if n == 0 {
                break;
            }
            actual_total = actual_total
                .checked_add(n as u64)
                .ok_or(PolicyError::ContainerBombDetected)?;
            if actual_total > MAX_CONTAINER_EXPANDED_BYTES {
                return Err(PolicyError::ContainerBombDetected);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;

    #[test]
    fn image_and_batch_intersection_rules() {
        let caps = EngineCapabilities::native_only();
        let png_out = outputs(&["image.png"], &caps);
        assert!(png_out.contains(&"JPG".to_string()));
        assert!(png_out.contains(&"HEIC".to_string()));
        assert!(png_out.contains(&"REMOVE_BG".to_string()));
        assert!(png_out.contains(&"ZIP".to_string()));
        assert!(!png_out.contains(&"PNG".to_string()));

        // Mixed image + audio shares zero per-file formats, while batch ZIP remains available
        assert!(outputs(&["image.png", "audio.mp3"], &EngineCapabilities::all()).is_empty());
        assert_eq!(
            batch_actions(&["image.png", "audio.mp3"]),
            vec!["ZIP".to_string()]
        );
        assert_eq!(
            availability_message(&["image.png", "audio.mp3"], &EngineCapabilities::all()),
            ""
        );

        // Without FFmpeg, unsupported MKV batch still exposes ZIP while per-file intersection is empty
        assert!(outputs(&["image.png", "video.mkv"], &caps).is_empty());
        assert_eq!(
            batch_actions(&["image.png", "video.mkv"]),
            vec!["ZIP".to_string()]
        );

        // A lone folder is archivable: ZIP is offered as its only format.
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("myfolder");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(outputs(&[&folder], &caps), vec!["ZIP".to_string()]);
        assert_eq!(batch_actions(&[&folder]), vec!["ZIP".to_string()]);
        let dir_msg = availability_message(&[&folder], &caps);
        assert!(
            dir_msg.is_empty(),
            "folder archive must be available, got: {dir_msg}"
        );

        // Pure intersection: image + mp4 shares GIF on macOS
        assert_eq!(
            outputs(&["image.png", "video.mp4"], &caps),
            vec!["GIF".to_string()]
        );

        // Supported image batch keeps intersection & exposes COMBINE_PDF + ANIMATE_GIF + ZIP
        let batch = outputs(&["image.png", "image.webp"], &caps);
        assert!(batch.contains(&"JPG".to_string()));
        assert!(batch.contains(&"ICO".to_string()));
        assert!(batch.contains(&"ICNS".to_string()));
        assert!(batch.contains(&"TXT".to_string()));
        assert!(batch.contains(&"REMOVE_BG".to_string()));
        assert!(!batch.contains(&"PNG".to_string()));
        assert!(!batch.contains(&"WEBP".to_string()));
        assert!(!batch.contains(&"ZIP".to_string()));
        assert_eq!(
            batch_actions(&["a.png", "b.jpg"]),
            vec![
                "COMBINE_PDF".to_string(),
                "ANIMATE_GIF".to_string(),
                "ZIP".to_string()
            ]
        );

        // SVG input & ICO self-exclusion rules
        assert_eq!(family_for_ext("svg"), Some(FormatFamily::Image));
        let svg_out = outputs(&["logo.svg"], &caps);
        assert!(!svg_out.contains(&"SVG".to_string()));
        for target in [
            "PNG",
            "JPG",
            "WEBP",
            "HEIC",
            "PDF",
            "BMP",
            "TIFF",
            "GIF",
            "ICO",
            "ICNS",
            "TXT",
            "REMOVE_BG",
            "ZIP",
        ] {
            assert!(
                svg_out.contains(&target.to_string()),
                "SVG missing target {target}"
            );
        }
        let ico_out = outputs(&["favicon.ico"], &caps);
        assert!(!ico_out.contains(&"ICO".to_string()));
        assert!(ico_out.contains(&"PNG".to_string()));
        assert_eq!(
            batch_actions(&["a.svg", "b.png"]),
            vec![
                "COMBINE_PDF".to_string(),
                "ANIMATE_GIF".to_string(),
                "ZIP".to_string()
            ]
        );

        assert_eq!(availability_message(&["image.png"], &caps), "");
    }

    #[test]
    fn groups_split_a_mixed_selection_by_family() {
        let caps = EngineCapabilities::native_only();
        let paths = ["a.png", "b.jpg", "report.pdf", "data.json"];
        let groups = groups_for_paths(&paths, &caps);

        assert_eq!(groups.len(), 3, "{groups:?}");
        let images = &groups[0];
        assert_eq!(images.family, Some(FormatFamily::Image));
        assert_eq!(images.label, "Images");
        assert_eq!(images.count, 2);
        assert_eq!(
            images.extensions,
            vec!["jpg".to_string(), "png".to_string()]
        );
        // The group's targets are the intersection of the two images alone:
        // each file drops its own format, so JPG/PNG are absent but WEBP/ICO stay.
        assert!(images.targets.contains(&"WEBP".to_string()), "{images:?}");
        assert!(images.targets.contains(&"ICO".to_string()), "{images:?}");
        assert!(!images.targets.contains(&"PNG".to_string()), "{images:?}");
        assert!(!images.targets.contains(&"JPG".to_string()), "{images:?}");
        assert!(
            !images.targets.contains(&"OPTIMIZE_PDF".to_string()),
            "{images:?}"
        );

        let pdfs = &groups[1];
        assert_eq!(pdfs.family, Some(FormatFamily::Pdf));
        assert_eq!(pdfs.count, 1);
        assert_eq!(pdfs.extensions, vec!["pdf".to_string()]);
        assert!(
            pdfs.targets.contains(&"OPTIMIZE_PDF".to_string()),
            "{pdfs:?}"
        );
        assert!(pdfs.targets.contains(&"PNG".to_string()), "{pdfs:?}");

        let data = &groups[2];
        assert_eq!(data.family, Some(FormatFamily::Data));
        assert_eq!(data.count, 1);
        assert_eq!(data.extensions, vec!["json".to_string()]);
        assert!(data.targets.contains(&"YAML".to_string()), "{data:?}");
        assert!(!data.targets.contains(&"JSON".to_string()), "{data:?}");

        // The whole-selection intersection is untouched by grouping: images/PDF/data
        // share only TXT (see the mock-policy test for the same expectation).
        assert_eq!(outputs(&paths, &caps), vec!["TXT".to_string()]);

        // Unknown extensions land in the trailing "Other" group.
        let with_unknown = groups_for_paths(&["a.png", "mystery.xyz"], &caps);
        assert_eq!(with_unknown.len(), 2, "{with_unknown:?}");
        assert_eq!(with_unknown[1].family, None);
        assert_eq!(with_unknown[1].label, "Other");
        assert_eq!(with_unknown[1].count, 1);

        // A homogeneous selection is a single group; empty and over-batch inputs group to nothing.
        let homogeneous = groups_for_paths(&["a.png", "b.webp"], &caps);
        assert_eq!(homogeneous.len(), 1, "{homogeneous:?}");
        assert_eq!(homogeneous[0].count, 2);
        assert!(groups_for_paths::<&str>(&[], &caps).is_empty());
        let too_many: Vec<PathBuf> = (0..129)
            .map(|i| PathBuf::from(format!("/tmp/file_{i}.txt")))
            .collect();
        assert!(groups_for_paths(&too_many, &caps).is_empty());
    }

    #[test]
    fn txt_and_document_outputs_with_and_without_pandoc() {
        let native = EngineCapabilities::native_only();
        let with_pd = EngineCapabilities {
            pandoc: true,
            ..Default::default()
        };

        assert!(DOC_NATIVE_EXTS.contains(&"epub"));
        assert!(DOC_NATIVE_EXTS.contains(&"fb2"));
        assert!(DOC_NATIVE_EXTS.contains(&"rst"));
        assert!(!DOC_PANDOC_ONLY_EXTS.contains(&"epub"));
        assert!(!DOC_PANDOC_ONLY_EXTS.contains(&"fb2"));
        assert!(!DOC_PANDOC_ONLY_EXTS.contains(&"rst"));
        // Pandoc-only sources/targets (LaTeX, Typst, AsciiDoc, Org, Jupyter, PowerPoint).
        for ext in ["tex", "typ", "adoc", "org", "ipynb", "pptx"] {
            assert!(
                DOC_PANDOC_ONLY_EXTS.contains(&ext),
                ".{ext} must be a Pandoc-only extension"
            );
            assert!(!DOC_NATIVE_EXTS.contains(&ext), ".{ext} must not be native");
            assert_eq!(
                family_for_ext(ext),
                Some(FormatFamily::Document),
                ".{ext} must be in the Document family"
            );
            // Without Pandoc only ZIP remains; with Pandoc the Pandoc-only targets appear
            // (minus the source's own format).
            let sans = outputs(&[format!("probe.{ext}")], &native);
            assert!(
                sans.iter().all(|o| o == "ZIP"),
                ".{ext} without Pandoc must offer only ZIP, got {sans:?}"
            );
        }

        let txt_native = outputs(&["note.txt"], &native);
        assert!(txt_native.contains(&"PDF".to_string()));
        assert!(txt_native.contains(&"DOCX".to_string()));
        assert!(txt_native.contains(&"PNG".to_string()));
        assert!(txt_native.contains(&"HEIC".to_string()));
        assert!(txt_native.contains(&"EPUB".to_string()));
        assert!(txt_native.contains(&"FB2".to_string()));
        assert!(txt_native.contains(&"RST".to_string()));
        assert!(!txt_native.contains(&"PAGES".to_string()));

        assert!(outputs(&["note.html"], &native).contains(&"EPUB".to_string()));
        assert!(outputs(&["note.html"], &native).contains(&"DOCX".to_string()));
        assert!(outputs(&["note.html"], &native).contains(&"FB2".to_string()));
        assert!(outputs(&["note.html"], &native).contains(&"RST".to_string()));
        assert!(outputs(&["deck.pdf"], &native).contains(&"EPUB".to_string()));
        assert!(outputs(&["deck.pdf"], &native).contains(&"FB2".to_string()));
        assert!(outputs(&["deck.pdf"], &native).contains(&"RST".to_string()));
        assert!(outputs(&["deck.pdf"], &with_pd).contains(&"FB2".to_string()));
        assert!(outputs(&["deck.pdf"], &with_pd).contains(&"RST".to_string()));

        let epub_native = outputs(&["book.epub"], &native);
        assert_eq!(family_for_ext("epub"), Some(FormatFamily::Document));
        for needed in [
            "TXT", "MD", "HTML", "RTF", "DOCX", "ODT", "PDF", "PNG", "JPG", "WEBP", "HEIC", "FB2",
            "RST",
        ] {
            assert!(
                epub_native.contains(&needed.to_string()),
                "EPUB missing native output {needed}"
            );
        }
        assert!(!epub_native.contains(&"EPUB".to_string()));

        let fb2_native = outputs(&["book.fb2"], &native);
        assert_eq!(family_for_ext("fb2"), Some(FormatFamily::Document));
        for needed in [
            "TXT", "MD", "HTML", "RTF", "DOCX", "ODT", "PDF", "PNG", "JPG", "WEBP", "HEIC", "EPUB",
            "RST", "ZIP",
        ] {
            assert!(
                fb2_native.contains(&needed.to_string()),
                "FB2 missing native output {needed}"
            );
        }
        assert!(!fb2_native.contains(&"FB2".to_string()));

        let rst_native = outputs(&["guide.rst"], &native);
        assert_eq!(family_for_ext("rst"), Some(FormatFamily::Document));
        for needed in [
            "TXT", "MD", "HTML", "RTF", "DOCX", "ODT", "PDF", "PNG", "JPG", "WEBP", "HEIC", "EPUB",
            "FB2", "ZIP",
        ] {
            assert!(
                rst_native.contains(&needed.to_string()),
                "RST missing native output {needed}"
            );
        }
        assert!(!rst_native.contains(&"RST".to_string()));
        assert!(!outputs(&["note.txt"], &with_pd).contains(&"PAGES".to_string()));

        let txt_pd = outputs(&["note.txt"], &with_pd);
        assert!(txt_pd.contains(&"EPUB".to_string()));
        assert!(txt_pd.contains(&"FB2".to_string()));
        assert!(txt_pd.contains(&"RST".to_string()));
        assert!(txt_pd.contains(&"ZIP".to_string()));
        // 14 direct targets (PDF, DOCX, MD, HTML, TXT, RTF, ODT, PNG, JPG, WEBP, HEIC, EPUB,
        // FB2, RST) + 6 Pandoc-only targets, minus TXT itself (the source format), plus JSON
        // and CSV (one record per line, FLIP 1.0.4), plus ZIP. = 13 + 6 + 2 + 1 = 22.
        for needed in ["ADOC", "IPYNB", "ORG", "TEX", "TYP", "PPTX", "JSON", "CSV"] {
            assert!(
                txt_pd.contains(&needed.to_string()),
                "TXT with Pandoc missing {needed}: {txt_pd:?}"
            );
        }
        assert_eq!(txt_pd.len(), 22);

        // A Pandoc-only source offers the full document matrix minus its own format.
        let tex_pd = outputs(&["paper.tex"], &with_pd);
        for needed in [
            "PDF", "DOCX", "MD", "HTML", "TXT", "RTF", "ODT", "EPUB", "FB2", "RST", "ADOC",
            "IPYNB", "ORG", "TYP", "PPTX",
        ] {
            assert!(
                tex_pd.contains(&needed.to_string()),
                "TEX with Pandoc missing {needed}: {tex_pd:?}"
            );
        }
        assert!(
            !tex_pd.contains(&"TEX".to_string()),
            "TEX must not target itself: {tex_pd:?}"
        );
        assert_eq!(tex_pd.len(), 20);

        // Order formats preserves set membership
        let ordered = order_formats(&txt_pd, Some(FormatFamily::Document), None);
        let s1: HashSet<_> = ordered.iter().collect();
        let s2: HashSet<_> = txt_pd.iter().collect();
        assert_eq!(s1, s2);
    }

    #[test]
    fn flip_1_0_4_alignment_targets_are_offered_only_where_upstream_has_them() {
        let native = EngineCapabilities::native_only();
        let has = |p: &str, t: &str| outputs(&[p], &native).contains(&t.to_string());
        for src in ["note.txt", "readme.md", "readme.markdown"] {
            assert!(
                has(src, "JSON") && has(src, "CSV"),
                "{src} must offer JSON and CSV"
            );
        }
        assert!(!has("letter.rtf", "JSON") && !has("letter.docx", "CSV"));
        assert!(has("scan.pdf", "BMP") && has("scan.pdf", "JSON"));
        for t in ["TAR", "TGZ", "GZ", "7Z", "ZIP"] {
            assert!(has("book.epub", t), "EPUB must offer {t}");
        }
        assert!(!has("book.epub", "UNZIP"));
        for t in ["PDF", "EPUB", "TXT", "UNZIP"] {
            assert!(has("issue.cbz", t), "CBZ must offer {t}");
        }
        assert!(!has("bundle.zip", "PDF") && !has("bundle.7z", "EPUB"));
    }

    #[test]
    fn data_and_media_policy_rules() {
        let native = EngineCapabilities::native_only();
        let with_ff = EngineCapabilities {
            ffmpeg: true,
            ..Default::default()
        };

        let json_out: HashSet<String> = outputs(&["data.json"], &native).into_iter().collect();
        let expected: HashSet<String> = [
            "YAML", "TOML", "XML", "CSV", "JSONL", "TSV", "INI", "XLSX", "TXT", "HTML", "MD",
            "PDF", "ZIP",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(json_out, expected);

        let xlsx_out: HashSet<String> = outputs(&["sheet.xlsx"], &native).into_iter().collect();
        let xlsx_expected: HashSet<String> = [
            "JSON", "YAML", "TOML", "XML", "CSV", "JSONL", "TSV", "INI", "TXT", "HTML", "MD",
            "PDF", "ZIP",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(xlsx_out, xlsx_expected);
        assert_eq!(family_for_ext("xlsx"), Some(FormatFamily::Data));

        assert!(outputs(&["table.csv"], &native).contains(&"JSON".to_string()));
        assert!(outputs(&["table.csv"], &native).contains(&"XLSX".to_string()));
        assert!(outputs(&["audio.mp3"], &with_ff).contains(&"WAV".to_string()));
        assert!(outputs(&["audio.mp3"], &with_ff).contains(&"CAF".to_string()));
        assert_eq!(outputs(&["audio.ogg"], &native), vec!["ZIP".to_string()]);
        assert_eq!(outputs(&["audio.opus"], &native), vec!["ZIP".to_string()]);

        // Zero-FFmpeg native audio matrix: WAV, AIFF, M4A, AAC, FLAC, CAF -> WAV, AIFF, M4A, ALAC, CAF, FLAC
        for ext in ["wav", "aiff", "m4a", "aac", "flac", "caf"] {
            let file = format!("track.{ext}");
            let out = outputs(&[file.as_str()], &native);
            let same = canonical_format_for_ext(ext);
            for target in ["WAV", "AIFF", "M4A", "ALAC", "CAF", "FLAC"] {
                if target == same {
                    assert!(
                        !out.contains(&target.to_string()),
                        "{file} should not target self {target}"
                    );
                } else {
                    assert!(
                        out.contains(&target.to_string()),
                        "{file} missing native target {target}"
                    );
                }
            }
            for gated in ["MP3", "OGG", "OPUS"] {
                assert!(
                    !out.contains(&gated.to_string()),
                    "{file} unexpectedly exposed {gated} without FFmpeg"
                );
            }
        }

        // PDF and archive policy rules
        let pdf_out = outputs(&["doc.pdf"], &native);
        assert!(pdf_out.contains(&"OPTIMIZE_PDF".to_string()));
        assert!(pdf_out.contains(&"ZIP".to_string()));
        assert_eq!(
            outputs(&["bundle.zip"], &native),
            vec![
                "UNZIP".to_string(),
                "TAR".to_string(),
                "TGZ".to_string(),
                "GZ".to_string(),
                "7Z".to_string()
            ]
        );
        // Every archive source offers repacking to the other archive containers; the
        // same-as-source token is already removed by `outputs()`. RAR/CBZ have no matching
        // token, so they offer all five.
        for ext in ["tar", "tgz", "gz", "7z"] {
            let out = outputs(&[&format!("bundle.{ext}")], &native);
            assert!(out.contains(&"UNZIP".to_string()), "{ext}: {out:?}");
            assert!(
                !out.contains(&canonical_format_for_ext(ext)),
                "{ext} must not offer itself: {out:?}"
            );
            for target in ["ZIP", "TAR", "TGZ", "GZ", "7Z"] {
                if target != canonical_format_for_ext(ext) {
                    assert!(
                        out.contains(&target.to_string()),
                        "{ext} missing {target}: {out:?}"
                    );
                }
            }
        }
        for ext in ["rar", "cbz"] {
            let out = outputs(&[&format!("bundle.{ext}")], &native);
            for target in ["UNZIP", "ZIP", "TAR", "TGZ", "GZ", "7Z"] {
                assert!(
                    out.contains(&target.to_string()),
                    "{ext} missing {target}: {out:?}"
                );
            }
        }
        assert_eq!(batch_actions(&["a.zip", "b.zip"]), vec!["ZIP".to_string()]);
        assert_eq!(
            batch_actions(&["a.pdf", "b.pdf"]),
            vec!["MERGE_PDF".to_string(), "ZIP".to_string()]
        );
        assert!(outputs(&["audio.ogg"], &with_ff).contains(&"WAV".to_string()));

        let mp4_ff: HashSet<String> = outputs(&["clip.mp4"], &with_ff).into_iter().collect();
        for needed in [
            "MOV", "GIF", "M4A", "MP3", "WAV", "MKV", "WEBM", "AVI", "M4V",
        ] {
            assert!(mp4_ff.contains(needed), "missing {needed}");
        }
        assert!(!mp4_ff.contains("MP4"));
    }

    #[test]
    fn transcribe_is_offered_for_media_only_with_whisper() {
        let without = EngineCapabilities {
            ffmpeg: true,
            ..Default::default()
        };
        let with = EngineCapabilities {
            ffmpeg: true,
            whisper: true,
            ..Default::default()
        };

        for ext in ["mp3", "m4a", "mp4", "mkv"] {
            let file = format!("clip.{ext}");
            let off = outputs(&[file.as_str()], &without);
            let on = outputs(&[file.as_str()], &with);
            assert!(
                !off.contains(&"TRANSCRIBE".to_string()),
                "{file} offers TRANSCRIBE without whisper: {off:?}"
            );
            assert!(
                on.contains(&"TRANSCRIBE".to_string()),
                "{file} misses TRANSCRIBE with whisper: {on:?}"
            );
            let is_audio = crate::core::policy::AUDIO_ALL_EXTS.contains(&ext);
            if is_audio {
                // Audio also gains whisper-generated SRT/VTT, and nothing else changes.
                assert!(
                    !off.contains(&"SRT".to_string()),
                    "{file} offers SRT without whisper: {off:?}"
                );
                assert!(
                    !off.contains(&"VTT".to_string()),
                    "{file} offers VTT without whisper: {off:?}"
                );
                assert!(
                    on.contains(&"SRT".to_string()),
                    "{file} misses SRT with whisper: {on:?}"
                );
                assert!(
                    on.contains(&"VTT".to_string()),
                    "{file} misses VTT with whisper: {on:?}"
                );
                let mut base = on.clone();
                base.retain(|f| f != "TRANSCRIBE" && f != "SRT" && f != "VTT");
                assert_eq!(base, off, "{file} changed its other targets");
            } else {
                let mut base = on.clone();
                base.retain(|f| f != "TRANSCRIBE");
                assert_eq!(base, off, "{file} changed its other targets");
            }
        }

        // Every gap-listed audio extension offers SRT and VTT with whisper, and neither without it.
        for ext in ["aac", "flac", "m4a", "mp3", "ogg", "opus", "wav"] {
            let file = format!("clip.{ext}");
            let off = outputs(&[file.as_str()], &without);
            let on = outputs(&[file.as_str()], &with);
            assert!(
                on.contains(&"SRT".to_string()),
                "{file} misses SRT with whisper: {on:?}"
            );
            assert!(
                on.contains(&"VTT".to_string()),
                "{file} misses VTT with whisper: {on:?}"
            );
            assert!(
                !off.contains(&"SRT".to_string()),
                "{file} offers SRT without whisper: {off:?}"
            );
            assert!(
                !off.contains(&"VTT".to_string()),
                "{file} offers VTT without whisper: {off:?}"
            );
        }

        for ext in ["png", "jpg", "txt", "docx", "pdf", "json", "zip"] {
            let file = format!("file.{ext}");
            assert!(
                !outputs(&[file.as_str()], &with).contains(&"TRANSCRIBE".to_string()),
                "{file} must never offer TRANSCRIBE"
            );
        }

        // A mixed selection is an intersection: the image has no TRANSCRIBE, so neither has the job.
        let mixed = outputs(&["clip.mp3", "photo.jpg"], &with);
        assert!(
            !mixed.contains(&"TRANSCRIBE".to_string()),
            "mixed selection offered TRANSCRIBE: {mixed:?}"
        );

        assert!(
            outputs(&["clip.m4a"], &EngineCapabilities::all()).contains(&"TRANSCRIBE".to_string())
        );
    }

    #[test]
    fn transcribe_sits_after_aac_in_the_global_fallback_order() {
        let available = vec![
            "AAC".to_string(),
            "MKV".to_string(),
            "TRANSCRIBE".to_string(),
            "ZIP".to_string(),
        ];
        let ordered = order_formats(&available, None, None);
        let aac = ordered.iter().position(|f| f == "AAC").unwrap();
        let transcribe = ordered.iter().position(|f| f == "TRANSCRIBE").unwrap();
        let mkv = ordered.iter().position(|f| f == "MKV").unwrap();
        assert_eq!(transcribe, aac + 1, "ordered={ordered:?}");
        assert!(transcribe < mkv, "ordered={ordered:?}");
    }

    #[test]
    fn pdfa_is_offered_for_pdf_only_with_ghostscript() {
        let without = EngineCapabilities::native_only();
        let with = EngineCapabilities {
            ghostscript: true,
            ..Default::default()
        };

        let off = outputs(&["report.pdf"], &without);
        let on = outputs(&["report.pdf"], &with);
        assert!(
            !off.contains(&"PDFA".to_string()),
            "PDFA offered without Ghostscript: {off:?}"
        );
        assert!(
            on.contains(&"PDFA".to_string()),
            "PDFA missing with Ghostscript: {on:?}"
        );
        // It sits two slots after OPTIMIZE_PDF (STRIP_METADATA is between them) and changes
        // nothing else once the new token is set aside.
        let optimize = on.iter().position(|f| f == "OPTIMIZE_PDF").unwrap();
        let pdfa = on.iter().position(|f| f == "PDFA").unwrap();
        assert_eq!(on[optimize + 1], "STRIP_METADATA", "on={on:?}");
        assert_eq!(pdfa, optimize + 2, "on={on:?}");
        let mut base = on.clone();
        base.retain(|f| f != "PDFA");
        assert_eq!(base, off, "the other PDF targets changed");

        // Families without a PDF route never offer PDFA, whatever the capabilities. Documents,
        // data tables and images reach it through an intermediate PDF, so they are covered by
        // dedicated assertions below.
        for ext in ["mp3", "m4a", "mp4", "mkv", "zip", "srt", "css"] {
            let file = format!("file.{ext}");
            for caps in [&with, &EngineCapabilities::all()] {
                assert!(
                    !outputs(&[file.as_str()], caps).contains(&"PDFA".to_string()),
                    "{file} must never offer PDFA"
                );
            }
        }
        // Images, data and text documents reach PDF/A through an intermediate PDF.
        for ext in ["png", "jpg", "heic", "json", "csv", "txt", "md", "docx"] {
            let file = format!("file.{ext}");
            assert!(
                !outputs(&[file.as_str()], &without).contains(&"PDFA".to_string()),
                "{file} offered PDFA without Ghostscript"
            );
            assert!(
                outputs(&[file.as_str()], &with).contains(&"PDFA".to_string()),
                "{file} missing PDFA with Ghostscript"
            );
        }
        assert!(outputs(&["slides.pdf"], &EngineCapabilities::all()).contains(&"PDFA".to_string()));
    }

    #[test]
    fn pdfa_follows_optimize_pdf_in_multi_pdf_and_mixed_selections() {
        let with = EngineCapabilities {
            ghostscript: true,
            ..Default::default()
        };

        // Several PDFs share the same targets as one PDF, so OPTIMIZE_PDF and PDFA stay together.
        let two = outputs(&["a.pdf", "b.pdf"], &with);
        assert!(two.contains(&"OPTIMIZE_PDF".to_string()), "{two:?}");
        assert!(two.contains(&"PDFA".to_string()), "{two:?}");
        let two_off = outputs(&["a.pdf", "b.pdf"], &EngineCapabilities::native_only());
        assert!(two_off.contains(&"OPTIMIZE_PDF".to_string()), "{two_off:?}");
        assert!(!two_off.contains(&"PDFA".to_string()), "{two_off:?}");

        // A PDF and an image: STRIP_METADATA is now dropped too, OPTIMIZE_PDF included. PDFA stays,
        // because images reach it too through an intermediate PDF.
        let mixed = outputs(&["a.pdf", "photo.jpg"], &with);
        assert!(
            mixed.contains(&"PDFA".to_string()),
            "mixed selection missing PDFA: {mixed:?}"
        );
        assert!(
            !mixed.contains(&"OPTIMIZE_PDF".to_string()),
            "mixed selection offered OPTIMIZE_PDF: {mixed:?}"
        );
        assert!(
            !mixed.contains(&"STRIP_METADATA".to_string()),
            "mixed selection offered STRIP_METADATA: {mixed:?}"
        );
        let mixed_all = outputs(&["a.pdf", "photo.jpg"], &EngineCapabilities::all());
        assert!(mixed_all.contains(&"PDFA".to_string()), "{mixed_all:?}");
        let mixed_off = outputs(&["a.pdf", "photo.jpg"], &EngineCapabilities::native_only());
        assert!(!mixed_off.contains(&"PDFA".to_string()), "{mixed_off:?}");
    }

    #[test]
    fn pdfa_sits_after_optimize_pdf_in_the_global_fallback_order() {
        let available = vec![
            "HTML".to_string(),
            "PDFA".to_string(),
            "OPTIMIZE_PDF".to_string(),
            "PDF".to_string(),
            "ZIP".to_string(),
        ];
        let ordered = order_formats(&available, None, None);
        let optimize = ordered.iter().position(|f| f == "OPTIMIZE_PDF").unwrap();
        let pdfa = ordered.iter().position(|f| f == "PDFA").unwrap();
        let html = ordered.iter().position(|f| f == "HTML").unwrap();
        assert_eq!(pdfa, optimize + 1, "ordered={ordered:?}");
        assert!(pdfa < html, "ordered={ordered:?}");

        // The PDF family list from the preferences gives the same relative order.
        let from_family = order_formats(&available, Some(FormatFamily::Pdf), None);
        let optimize = from_family
            .iter()
            .position(|f| f == "OPTIMIZE_PDF")
            .unwrap();
        let pdfa = from_family.iter().position(|f| f == "PDFA").unwrap();
        assert_eq!(pdfa, optimize + 1, "from_family={from_family:?}");
    }

    #[test]
    fn strip_metadata_is_offered_for_pdf_only() {
        for caps in [EngineCapabilities::native_only(), EngineCapabilities::all()] {
            assert!(outputs(&["report.pdf"], &caps).contains(&"STRIP_METADATA".to_string()));
            // Several PDFs share the token; a mixed selection drops it (PDF-only).
            assert!(outputs(&["a.pdf", "b.pdf"], &caps).contains(&"STRIP_METADATA".to_string()));
            assert!(
                !outputs(&["a.pdf", "photo.jpg"], &caps).contains(&"STRIP_METADATA".to_string())
            );
            for ext in ["png", "jpg", "txt", "docx", "mp3", "mp4", "zip", "json"] {
                let file = format!("file.{ext}");
                assert!(
                    !outputs(&[file.as_str()], &caps).contains(&"STRIP_METADATA".to_string()),
                    "{file} must never offer STRIP_METADATA"
                );
            }
        }
        // It sits right after OPTIMIZE_PDF without Ghostscript, and still before PDFA with it.
        let off = outputs(&["report.pdf"], &EngineCapabilities::native_only());
        let on = outputs(
            &["report.pdf"],
            &EngineCapabilities {
                ghostscript: true,
                ..Default::default()
            },
        );
        let strip_off = off.iter().position(|f| f == "STRIP_METADATA").unwrap();
        let optimize_off = off.iter().position(|f| f == "OPTIMIZE_PDF").unwrap();
        assert_eq!(strip_off, optimize_off + 1, "off={off:?}");
        let strip_on = on.iter().position(|f| f == "STRIP_METADATA").unwrap();
        let pdfa_on = on.iter().position(|f| f == "PDFA").unwrap();
        assert_eq!(pdfa_on, strip_on + 1, "on={on:?}");
        // With Ghostscript the only change over the native-only list is PDFA itself.
        let mut base = on.clone();
        base.retain(|f| f != "PDFA");
        assert_eq!(base, off, "the other PDF targets changed");
    }

    #[test]
    fn batch_bounds_and_symlinks_rejected() {
        let caps = EngineCapabilities::all();
        let empty: Vec<&str> = Vec::new();
        assert!(outputs(&empty, &caps).is_empty());
        assert!(matches!(
            validate_input_files(&empty),
            Err(PolicyError::InvalidBatchCount)
        ));

        let too_many: Vec<PathBuf> = (0..129)
            .map(|i| PathBuf::from(format!("/tmp/file_{i}.txt")))
            .collect();
        assert!(outputs(&too_many, &caps).is_empty());
        assert!(matches!(
            validate_input_files(&too_many),
            Err(PolicyError::InvalidBatchCount)
        ));

        let dir = tempdir().unwrap();
        let real = dir.path().join("real.txt");
        fs::write(&real, b"hello").unwrap();
        let link = dir.path().join("alias.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(matches!(
            validate_input_files(&[&link]),
            Err(PolicyError::SymlinkRefused(_))
        ));
        // A lone folder validates (it is archived as ZIP); a folder inside a larger
        // selection is still refused.
        assert_eq!(
            validate_input_files(&[dir.path()]).unwrap(),
            vec![dir.path().to_path_buf()]
        );
        assert!(matches!(
            validate_input_files(&[&real, dir.path()]),
            Err(PolicyError::DirectoryNotAllowed(_))
        ));
        assert_eq!(validate_input_files(&[&real]).unwrap(), vec![real]);
    }

    #[test]
    fn container_bomb_over_256mib_rejected() {
        let dir = tempdir().unwrap();
        let bomb_path = dir.path().join("over-limit.docx");
        {
            let file = File::create(&bomb_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file("word/document.xml", opts).unwrap();
            let zeros = vec![0u8; 1024 * 1024];
            for _ in 0..257 {
                zip.write_all(&zeros).unwrap();
            }
            zip.finish().unwrap();
        }
        let res = validate_container(&bomb_path);
        assert_eq!(res, Err(PolicyError::ContainerBombDetected));
    }

    #[test]
    fn finder_alias_icloud_and_multi_entry_bomb_rejected() {
        let dir = tempdir().unwrap();
        let regular = dir.path().join("normal.txt");
        fs::write(&regular, b"hello").unwrap();

        // Deduplicate equivalent relative dot segments
        let dot_path = dir.path().join(".").join("normal.txt");
        let deduped = validate_input_files(&[regular.clone(), dot_path]).unwrap();
        assert_eq!(deduped.len(), 1);

        // .icloud placeholder rejected
        let icloud_stub = dir.path().join(".report.pdf.icloud");
        fs::write(&icloud_stub, b"stub").unwrap();
        assert!(matches!(
            validate_input_files(&[&icloud_stub]),
            Err(PolicyError::CloudFileNotDownloaded(_))
        ));

        // Finder Alias (com.apple.FinderInfo kIsAlias bit 0x80 at byte 8) rejected
        #[cfg(target_os = "macos")]
        {
            let alias_path = dir.path().join("finder_alias.txt");
            fs::write(&alias_path, b"book\0\0\0\0mark\0\0\0\0").unwrap();
            let cstr = std::ffi::CString::new(alias_path.as_os_str().as_bytes()).unwrap();
            let mut finfo = [0u8; 32];
            finfo[0..8].copy_from_slice(b"alisMACS");
            finfo[8] = 0x80;
            let rc = unsafe {
                libc::setxattr(
                    cstr.as_ptr(),
                    c"com.apple.FinderInfo".as_ptr(),
                    finfo.as_ptr() as *const libc::c_void,
                    finfo.len(),
                    0,
                    0,
                )
            };
            assert_eq!(rc, 0);
            assert!(matches!(
                validate_input_files(&[&alias_path]),
                Err(PolicyError::SymlinkRefused(_))
            ));
        }

        // Multi-entry zip totaling > 256 MiB across entries rejected
        let multi_bomb = dir.path().join("multi.docx");
        {
            let file = File::create(&multi_bomb).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            let zeros = vec![0u8; 1024 * 1024];
            for name in ["word/a.xml", "word/b.xml"] {
                zip.start_file(name, opts).unwrap();
                for _ in 0..130 {
                    zip.write_all(&zeros).unwrap();
                }
            }
            zip.finish().unwrap();
        }
        assert_eq!(
            validate_container(&multi_bomb),
            Err(PolicyError::ContainerBombDetected)
        );
    }

    // ---- Wave A: multi-hop planning ------------------------------------------------------

    #[test]
    fn direct_targets_keep_their_order_and_chains_are_appended() {
        for caps in [EngineCapabilities::all(), EngineCapabilities::native_only()] {
            for file in [
                "x.png", "x.docx", "x.epub", "x.pdf", "x.mp3", "x.mp4", "x.dxf", "x.json", "x.cbz",
            ] {
                let direct = direct_outputs(&[file], &caps);
                let full = outputs(&[file], &caps);
                assert!(
                    full.starts_with(&direct),
                    "{file}: {full:?} does not extend {direct:?}"
                );
            }
            // A mixed selection also keeps the direct intersection as its prefix.
            let pair = ["a.docx", "b.epub"];
            let direct = direct_outputs(&pair, &caps);
            let full = outputs(&pair, &caps);
            assert!(
                full.starts_with(&direct),
                "mixed: {full:?} does not extend {direct:?}"
            );
        }
    }

    #[test]
    fn planned_hops_are_multi_hop_executable_tokens_only() {
        let caps = EngineCapabilities::all();
        let hops =
            planned_conversion_hops("docx", "GIF", &caps).expect("docx -> gif is chain-only");
        assert_eq!(hops, vec!["HEIC".to_string(), "GIF".to_string()]);
        assert!(hops.len() >= 2 && hops.len() <= MAX_ROUTE_HOPS);

        // Every token is a real direct target of the step before it.
        let mut previous = "docx".to_string();
        for hop in &hops {
            let token = hop.to_ascii_uppercase();
            let probe = format!("probe.{previous}");
            assert!(
                direct_outputs(&[probe.as_str()], &caps).contains(&token),
                "{token} is not a direct target of {previous}"
            );
            previous = hop.to_ascii_lowercase();
        }

        // Direct targets return no plan: the wheel already has them.
        assert!(direct_outputs(&["x.docx"], &caps).contains(&"PDF".to_string()));
        assert_eq!(planned_conversion_hops("docx", "PDF", &caps), None);
        // Case and dot tolerance.
        assert_eq!(planned_conversion_hops(".DOCX", ".gif", &caps), Some(hops));
    }

    #[test]
    fn planned_hops_respect_family_prunes_and_unreachable_targets() {
        let caps = EngineCapabilities::all();
        // Text never bridges into raster, media never becomes a document, and a
        // raster source never continues past PDF.
        assert_eq!(planned_conversion_hops("txt", "PNG", &caps), None);
        assert_eq!(planned_conversion_hops("mp3", "DOCX", &caps), None);
        assert_eq!(planned_conversion_hops("png", "DOCX", &caps), None);
        assert_eq!(planned_conversion_hops("epub", "MP3", &caps), None);
        assert_eq!(planned_conversion_hops("", "PNG", &caps), None);
        assert_eq!(planned_conversion_hops("docx", "", &caps), None);
    }

    #[test]
    fn chains_follow_engine_capabilities() {
        let with_gs = EngineCapabilities {
            ghostscript: true,
            ..Default::default()
        };
        let no_gs = EngineCapabilities::native_only();
        assert_eq!(
            planned_conversion_hops("pages", "PDFA", &with_gs),
            Some(vec!["PDF".to_string(), "PDFA".to_string()])
        );
        assert_eq!(planned_conversion_hops("pages", "PDFA", &no_gs), None);
        assert!(outputs(&["x.pages"], &with_gs).contains(&"PDFA".to_string()));
        assert!(!outputs(&["x.pages"], &no_gs).contains(&"PDFA".to_string()));

        // Without FFmpeg the native audio bridge fills the gap; with FFmpeg the
        // target is direct, so no plan is returned.
        let no_ffmpeg = EngineCapabilities::native_only();
        let with_ffmpeg = EngineCapabilities {
            ffmpeg: true,
            ..Default::default()
        };
        assert_eq!(
            planned_conversion_hops("mp4", "FLAC", &no_ffmpeg),
            Some(vec!["M4A".to_string(), "FLAC".to_string()])
        );
        assert_eq!(planned_conversion_hops("mp4", "FLAC", &with_ffmpeg), None);
        assert!(outputs(&["x.mp4"], &no_ffmpeg).contains(&"FLAC".to_string()));
    }

    #[test]
    fn mixed_selection_intersects_chain_targets() {
        let caps = EngineCapabilities::all();
        assert!(outputs(&["a.docx"], &caps).contains(&"GIF".to_string()));
        assert!(outputs(&["b.epub"], &caps).contains(&"GIF".to_string()));
        let both = outputs(&["a.docx", "b.epub"], &caps);
        assert!(both.contains(&"GIF".to_string()), "{both:?}");

        // Every target of the intersection is offered by each file alone.
        let docx = outputs(&["a.docx"], &caps);
        let epub = outputs(&["b.epub"], &caps);
        assert!(
            both.iter().all(|t| docx.contains(t) && epub.contains(t)),
            "{both:?}"
        );

        // A chain target only one source reaches does not survive the intersection.
        assert!(!outputs(&["b.mp3"], &caps).contains(&"GIF".to_string()));
        assert!(!outputs(&["a.docx", "b.mp3"], &caps).contains(&"GIF".to_string()));
    }

    #[test]
    fn chain_graph_is_built_from_direct_targets_only() {
        let caps = EngineCapabilities::all();
        let edges = policy_route_edges(&caps);
        let docx_nodes: BTreeSet<&str> = edges
            .iter()
            .filter(|edge| edge.source == "docx")
            .map(|edge| edge.target.as_str())
            .collect();
        let direct_nodes: BTreeSet<String> = direct_outputs(&["x.docx"], &caps)
            .iter()
            .filter_map(|token| route_node_extension(token))
            .collect();
        assert_eq!(
            docx_nodes,
            direct_nodes.iter().map(String::as_str).collect(),
            "the graph must contain exactly the direct targets, never a chain"
        );
        assert!(docx_nodes.contains("pdf"));
        assert!(
            !docx_nodes.contains("gif"),
            "gif is only reached through a chain"
        );
    }

    #[test]
    fn plans_never_pass_through_action_tokens() {
        let caps = EngineCapabilities::all();
        for source in ["docx", "epub", "pdf", "dxf", "mp4", "png", "json", "cbz"] {
            let probe = format!("probe.{source}");
            let direct = direct_outputs(&[probe.as_str()], &caps);
            let full = outputs(&[probe.as_str()], &caps);
            for token in full.into_iter().skip(direct.len()) {
                match planned_conversion_hops(source, &token, &caps) {
                    Some(hops) => {
                        assert!(
                            (2..=MAX_ROUTE_HOPS).contains(&hops.len()),
                            "{source}->{token}: {hops:?}"
                        );
                        for hop in &hops {
                            assert!(
                                !NON_ROUTABLE_TOKENS.contains(&hop.as_str()),
                                "{source}->{token} passes through {hop}: {hops:?}"
                            );
                        }
                    }
                    None => assert!(
                        direct.contains(&token),
                        "{token} appended for {source} without a plan"
                    ),
                }
            }
        }
    }
}
