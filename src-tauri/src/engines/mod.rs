pub mod archive;
pub mod batch_exec;
pub mod bridge;
pub mod comic;
pub mod create_new;
pub mod data;
pub mod document;
pub mod geo;
pub mod image;
pub mod image_tools;
pub mod libreoffice;
pub mod media;
pub mod mesh3d;
pub mod pdf;
pub mod pdfa;
pub mod redact;
pub mod route_exec;
pub mod transcribe;
pub mod vector;

#[cfg(target_os = "linux")]
pub mod audio_linux;
#[cfg(target_os = "linux")]
pub mod bridge_linux;

use crate::core::logging::log_event;
use crate::core::naming::format_extension;
use crate::core::policy::{
    batch_actions, ext_lower, is_media_ext, outputs, validate_container, validate_input_files,
    EngineCapabilities, ARCHIVE_EXTS, AUDIO_ALL_EXTS, GEO_EXTS, IMAGE_EXTS, MESH_EXTS,
};
use crate::core::preferences::{expand_tilde_path, AppPreferences};
use crate::core::staging::JobStaging;
use route_exec::StagingArea;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use thiserror::Error;
use zip::ZipArchive;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("{0}")]
    Policy(#[from] crate::core::policy::PolicyError),
    #[error("{0}")]
    Staging(#[from] crate::core::staging::StagingError),
    #[error("{0}")]
    Bridge(#[from] bridge::BridgeError),
    #[error("Conversion cancelled")]
    Cancelled,
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    ConversionFailed(String),
    #[error("Validation failed for output `{0}`: {1}")]
    ValidationFailed(String, String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl EngineError {
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Bridge(bridge::BridgeError::Cancelled)
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversionResult {
    pub source: String,
    pub format: String,
    pub outputs: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedTools {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub pandoc: Option<PathBuf>,
    pub bridge: Option<PathBuf>,
    pub pages: bool,
    pub numbers: bool,
    pub keynote: bool,
    /// The whisper.cpp command line binary (`whisper-cli`), when installed.
    pub whisper: Option<PathBuf>,
    /// The multilingual `ggml-small.bin` model file, when present in the app support folder.
    pub whisper_model: Option<PathBuf>,
    /// The Ghostscript command line binary (`gs`), when installed; PDF/A needs it.
    pub ghostscript: Option<PathBuf>,
}

impl DetectedTools {
    pub fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            ffmpeg: self.ffmpeg.is_some(),
            pandoc: self.pandoc.is_some(),
            pages: self.pages,
            numbers: self.numbers,
            keynote: self.keynote,
            // Transcription needs all three parts: the binary, the model and ffmpeg.
            whisper: self.whisper.is_some() && self.whisper_model.is_some() && self.ffmpeg.is_some(),
            // PDF/A needs Ghostscript and its sRGB profile (plus the native bridge on macOS;
            // Linux uses pure-Rust lopdf + pdftotext).
            ghostscript: {
                let gs_ok = self
                    .ghostscript
                    .as_deref()
                    .is_some_and(|gs| pdfa::srgb_profile_for(gs).is_some());
                #[cfg(target_os = "linux")]
                {
                    gs_ok
                }
                #[cfg(not(target_os = "linux"))]
                {
                    self.bridge.is_some() && gs_ok
                }
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxDetectedTools {
    pub tesseract: Option<PathBuf>,
    pub pdftoppm: Option<PathBuf>,
    pub pdftotext: Option<PathBuf>,
    pub qpdf: Option<PathBuf>,
    pub soffice: Option<PathBuf>,
    pub magick: Option<PathBuf>,
    pub rembg: Option<PathBuf>,
    pub xclip: Option<PathBuf>,
    pub wl_paste: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
pub fn detect_linux_tools() -> LinuxDetectedTools {
    LinuxDetectedTools {
        tesseract: find_tool(None, "tesseract"),
        pdftoppm: find_tool(None, "pdftoppm"),
        pdftotext: find_tool(None, "pdftotext"),
        qpdf: find_tool(None, "qpdf"),
        soffice: find_tool(None, "soffice").or_else(|| find_tool(None, "libreoffice")),
        magick: find_tool(None, "magick").or_else(|| find_tool(None, "convert")),
        rembg: find_tool(None, "rembg"),
        xclip: find_tool(None, "xclip"),
        wl_paste: find_tool(None, "wl-paste"),
    }
}

pub fn detect_tools(prefs: Option<&AppPreferences>) -> DetectedTools {
    detect_tools_with(prefs, &|key| std::env::var(key).ok())
}

fn env_flag_enabled(raw: Option<&str>) -> bool {
    raw.map(|v| {
        let trimmed = v.trim().to_ascii_lowercase();
        matches!(trimmed.as_str(), "1" | "true" | "yes" | "on")
    })
    .unwrap_or(false)
}

fn override_disables_tool(override_path: Option<&str>) -> bool {
    override_path
        .map(|raw| {
            let trimmed = raw.trim();
            trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("disabled")
        })
        .unwrap_or(false)
}

pub fn detect_tools_with(
    prefs: Option<&AppPreferences>,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> DetectedTools {
    let ffmpeg_override = prefs.and_then(|p| p.ffmpeg_path.as_deref());
    let disable_ffmpeg = env_flag_enabled(get_env("FLIP_DISABLE_FFMPEG").as_deref())
        || override_disables_tool(ffmpeg_override);
    let ffmpeg = if disable_ffmpeg {
        None
    } else {
        find_tool(ffmpeg_override, "ffmpeg")
    };
    let ffprobe = if disable_ffmpeg {
        None
    } else {
        ffmpeg
            .as_ref()
            .and_then(|p| p.parent().map(|dir| dir.join("ffprobe")))
            .filter(|p| p.is_file())
            .or_else(|| find_tool(None, "ffprobe"))
    };

    let pandoc_override = prefs.and_then(|p| p.pandoc_path.as_deref());
    let disable_pandoc = env_flag_enabled(get_env("FLIP_DISABLE_PANDOC").as_deref())
        || override_disables_tool(pandoc_override);
    let pandoc = if disable_pandoc {
        None
    } else {
        find_tool(pandoc_override, "pandoc")
    };
    let bridge = bridge::resolve_bridge_binary().ok();

    // `FLIP_DISABLE_WHISPER=1` hides both the binary and the model, the same way the other flags do.
    let disable_whisper = env_flag_enabled(get_env("FLIP_DISABLE_WHISPER").as_deref());
    let whisper = if disable_whisper {
        None
    } else {
        // Homebrew renamed the binary between whisper.cpp versions, so accept both names.
        find_tool(None, "whisper-cli").or_else(|| find_tool(None, "whisper-cpp"))
    };
    let whisper_model = if disable_whisper {
        None
    } else {
        let model = transcribe::model_path();
        if model.is_file() {
            Some(model)
        } else {
            None
        }
    };

    // `FLIP_DISABLE_GHOSTSCRIPT=1` hides Ghostscript, so PDF/A is not offered (same pattern as Whisper).
    let ghostscript = if env_flag_enabled(get_env("FLIP_DISABLE_GHOSTSCRIPT").as_deref()) {
        None
    } else {
        find_tool(None, "gs")
    };

    #[cfg(target_os = "macos")]
    let (pages, numbers, keynote) = (
        Path::new("/Applications/Pages.app").exists(),
        Path::new("/Applications/Numbers.app").exists(),
        Path::new("/Applications/Keynote.app").exists(),
    );
    #[cfg(not(target_os = "macos"))]
    let (pages, numbers, keynote) = (false, false, false);

    DetectedTools {
        ffmpeg,
        ffprobe,
        pandoc,
        bridge,
        pages,
        numbers,
        keynote,
        whisper,
        whisper_model,
        ghostscript,
    }
}

fn find_tool(override_path: Option<&str>, binary_name: &str) -> Option<PathBuf> {
    if override_disables_tool(override_path) {
        return None;
    }
    if let Some(custom) = override_path {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let p = expand_tilde_path(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    let app_support_tool = AppPreferences::app_support_dir()
        .join("tools")
        .join(binary_name);
    if app_support_tool.is_file() {
        return Some(app_support_tool);
    }

    #[cfg(target_os = "macos")]
    let candidates = vec![
        format!("/opt/homebrew/bin/{binary_name}"),
        format!("/usr/local/bin/{binary_name}"),
        format!("/usr/bin/{binary_name}"),
    ];

    #[cfg(target_os = "linux")]
    let candidates = vec![
        format!("/usr/local/bin/{binary_name}"),
        format!("/usr/bin/{binary_name}"),
        format!("/bin/{binary_name}"),
        format!("/snap/bin/{binary_name}"),
    ];

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let candidates = vec![
        format!("/usr/local/bin/{binary_name}"),
        format!("/usr/bin/{binary_name}"),
    ];

    for candidate in candidates {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(binary_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub type ProgressCallback<'a> = &'a dyn Fn(u8, &str);

static CONVERSION_GATE: OnceLock<Mutex<()>> = OnceLock::new();

fn gate() -> &'static Mutex<()> {
    CONVERSION_GATE.get_or_init(|| Mutex::new(()))
}

pub fn validate_output(path: &Path, format: &str) -> Result<(), EngineError> {
    validate_output_with_mode(path, format, false)
}

pub fn validate_output_with_mode(
    path: &Path,
    format: &str,
    raw_mode: bool,
) -> Result<(), EngineError> {
    let meta = fs::metadata(path).map_err(|e| {
        EngineError::ValidationFailed(path.display().to_string(), e.to_string())
    })?;
    let fmt = format.trim().to_ascii_uppercase();
    if fmt == "UNZIP" {
        if !meta.is_dir() {
            return Err(EngineError::ValidationFailed(
                path.display().to_string(),
                "Unzipped output is not a directory".to_string(),
            ));
        }
        return Ok(());
    }
    if meta.len() == 0 {
        return Err(EngineError::ValidationFailed(
            path.display().to_string(),
            "Output file is empty".to_string(),
        ));
    }

    if raw_mode
        && matches!(
            fmt.as_str(),
            "JSON" | "YAML" | "YML" | "TOML" | "FB2" | "XML" | "RST" | "TXT" | "MD" | "HTML" | "CSV"
        )
    {
        let raw = fs::read_to_string(path).map_err(|e| {
            EngineError::ValidationFailed(path.display().to_string(), e.to_string())
        })?;
        if raw.is_empty() {
            return Err(EngineError::ValidationFailed(
                path.display().to_string(),
                format!("{fmt} output is empty"),
            ));
        }
        return Ok(());
    }

    match fmt.as_str() {
        "PDF" | "OPTIMIZE_PDF" | "STRIP_METADATA" | "PDFA" => {
            use std::io::{Seek, SeekFrom};
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 5];
            let n = f.read(&mut hdr)?;
            if n < 5 || &hdr != b"%PDF-" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Missing %PDF- header".to_string(),
                ));
            }
            let tail_len = meta.len().min(2048);
            f.seek(SeekFrom::End(-(tail_len as i64)))?;
            let mut tail = vec![0u8; tail_len as usize];
            f.read_exact(&mut tail)?;
            if !tail.windows(5).any(|w| w == b"%%EOF") {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Truncated PDF missing %%EOF trailer".to_string(),
                ));
            }
        }
        "PNG" | "REMOVE_BG" | "JPG" | "JPEG" | "WEBP" | "BMP" | "TIFF" | "TIF" | "GIF" => {
            if let Err(e) = ::image::open(path) {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("Image decode failed: {e}"),
                ));
            }
        }
        "ICO" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            if f.read(&mut hdr)? < 4 || hdr != [0x00, 0x00, 0x01, 0x00] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid ICO header".to_string(),
                ));
            }
            if let Err(e) = ::image::open(path) {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("ICO decode failed: {e}"),
                ));
            }
        }
        "ICNS" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            if f.read(&mut hdr)? < 4 || &hdr != b"icns" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid ICNS header".to_string(),
                ));
            }
        }
        "HEIC" | "MP4" | "MOV" | "M4V" | "M4A" | "ALAC" | "3GP" | "3G2" | "F4V" | "HEVC" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 12];
            let n = f.read(&mut hdr)?;
            let valid_box = n >= 8
                && matches!(
                    &hdr[4..8],
                    b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip"
                );
            if !valid_box {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("Invalid {fmt} ISO-BMFF container header"),
                ));
            }
        }
        "WAV" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 12];
            let n = f.read(&mut hdr)?;
            if n < 12 || &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid RIFF WAVE header".to_string(),
                ));
            }
        }
        "AIFF" | "AIF" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 12];
            let n = f.read(&mut hdr)?;
            if n < 12 || &hdr[0..4] != b"FORM" || (&hdr[8..12] != b"AIFF" && &hdr[8..12] != b"AIFC") {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid AIFF header".to_string(),
                ));
            }
        }
        "FLAC" => {
            if meta.len() <= 42 {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "FLAC output contains header only without audio frames".to_string(),
                ));
            }
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            if f.read(&mut hdr)? < 4 || &hdr != b"fLaC" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid FLAC header".to_string(),
                ));
            }
        }
        "CAF" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            if f.read(&mut hdr)? < 4 || &hdr != b"caff" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid Core Audio Format (CAF) header".to_string(),
                ));
            }
        }
        "AAC" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 2];
            if f.read(&mut hdr)? < 2 || hdr[0] != 0xFF || (hdr[1] & 0xF0) != 0xF0 {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid AAC ADTS header".to_string(),
                ));
            }
        }
        "OGG" | "OPUS" | "OGV" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            if f.read(&mut hdr)? < 4 || &hdr != b"OggS" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid Ogg container header".to_string(),
                ));
            }
        }
        "AVI" | "DIVX" | "XVID" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 12];
            let n = f.read(&mut hdr)?;
            if n < 12 || &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"AVI " {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid RIFF AVI header".to_string(),
                ));
            }
        }
        "TS" | "M2TS" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 8];
            let n = f.read(&mut hdr)?;
            // MPEG-TS sync byte 0x47 at 0 (188-byte packets) or 4 (M2TS timecode prefix).
            if n < 8 || !(hdr[0] == 0x47 || hdr[4] == 0x47) {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid MPEG-TS sync byte".to_string(),
                ));
            }
        }
        "FLV" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 3];
            let n = f.read(&mut hdr)?;
            if n < 3 || &hdr != b"FLV" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid FLV header".to_string(),
                ));
            }
        }
        "ASF" | "WMV" | "WMA" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 16];
            let n = f.read(&mut hdr)?;
            // ASF GUID: 30 26 B2 75 8E 66 CF 11 A6 D9 00 AA 00 62 CE 6C
            const ASF_GUID: [u8; 16] = [
                0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62,
                0xCE, 0x6C,
            ];
            if n < 16 || hdr != ASF_GUID {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid ASF/WMV GUID header".to_string(),
                ));
            }
        }
        "VOB" | "MPEG" | "MPG" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            let n = f.read(&mut hdr)?;
            // VOB pack header starts with 0x00 0x00 0x01 0xBA (MPEG program stream).
            if n < 4 || hdr != [0x00, 0x00, 0x01, 0xBA] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid VOB pack header".to_string(),
                ));
            }
        }
        "RM" | "RMVB" | "RA" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            let n = f.read(&mut hdr)?;
            if n < 4 || &hdr != b".RMF" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid RealMedia header".to_string(),
                ));
            }
        }
        "AC3" | "EAC3" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 2];
            let n = f.read(&mut hdr)?;
            if n < 2 || hdr != [0x0B, 0x77] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid AC-3 syncword".to_string(),
                ));
            }
        }
        "DTS" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            let n = f.read(&mut hdr)?;
            // DTS core syncword: 16-bit big-endian, 0x7FFE8001.
            if n < 4 || hdr != [0x7F, 0xFE, 0x80, 0x01] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid DTS core syncword".to_string(),
                ));
            }
        }
        // The metadata report is a Markdown document, so it only has to be readable text.
        "MD" => {
            let raw = fs::read_to_string(path).map_err(|e| {
                EngineError::ValidationFailed(path.display().to_string(), e.to_string())
            })?;
            if raw.trim().is_empty() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "MD output is empty".to_string(),
                ));
            }
        }
        "WV" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            let n = f.read(&mut hdr)?;
            if n < 4 || &hdr != b"wvpk" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid WavPack header".to_string(),
                ));
            }
        }
        "MP2" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 2];
            let n = f.read(&mut hdr)?;
            // MPEG audio frame sync: 11 set bits, then any version except "reserved" (01)
            // and layer II (10), so both MPEG-1 and MPEG-2 LSF Layer II frames pass.
            if n < 2 || hdr[0] != 0xFF || (hdr[1] & 0xE0) != 0xE0 || (hdr[1] >> 3) & 0x3 == 0x1 || (hdr[1] >> 1) & 0x3 != 0x2 {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid MPEG audio frame sync".to_string(),
                ));
            }
        }
        "AU" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            let n = f.read(&mut hdr)?;
            if n < 4 || hdr != [0x2E, 0x73, 0x6E, 0x64] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid AU header".to_string(),
                ));
            }
        }
        "VOC" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 19];
            let n = f.read(&mut hdr)?;
            if n < 19 || &hdr != b"Creative Voice File" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid VOC header".to_string(),
                ));
            }
        }
        "MKA" | "MKV" | "WEBM" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 4];
            if f.read(&mut hdr)? < 4 || hdr != [0x1A, 0x45, 0xDF, 0xA3] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid Matroska/WebM EBML header".to_string(),
                ));
            }
        }
        "DOCX" | "ODT" | "EPUB" | "XLSX" | "PPTX" | "ZIP" => {
            let f = File::open(path)?;
            let mut archive = ZipArchive::new(f).map_err(|e| {
                EngineError::ValidationFailed(path.display().to_string(), e.to_string())
            })?;
            if archive.is_empty() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Empty archive".to_string(),
                ));
            }
            if fmt == "XLSX" && archive.by_name("xl/workbook.xml").is_err() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid XLSX archive missing xl/workbook.xml".to_string(),
                ));
            }
        }
        "TAR" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 512];
            let n = f.read(&mut hdr)?;
            // ustar magic at offset 257 (GNU tar writes "ustar " there too).
            if n < 265 || (&hdr[257..263] != b"ustar\0" && &hdr[257..263] != b"ustar ") {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid TAR ustar magic".to_string(),
                ));
            }
        }
        "TGZ" | "GZ" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 2];
            let n = f.read(&mut hdr)?;
            if n < 2 || hdr != [0x1F, 0x8B] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("Invalid {fmt} gzip header"),
                ));
            }
        }
        "7Z" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 6];
            let n = f.read(&mut hdr)?;
            if n < 6 || hdr != [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C] {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid 7z signature".to_string(),
                ));
            }
        }
        "SRT" | "VTT" | "ASS" => {
            let raw = fs::read_to_string(path).map_err(|e| {
                EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("Subtitle output is not valid text: {e}"),
                )
            })?;
            if raw.trim().is_empty() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Subtitle output is empty".to_string(),
                ));
            }
            let has_timing = match fmt.as_str() {
                "SRT" => raw.contains("-->"),
                "VTT" => raw.starts_with("WEBVTT") || raw.contains("-->"),
                _ => raw.contains("-->") || raw.contains("Dialogue:")
                    || raw.to_ascii_uppercase().contains("[EVENTS]"),
            };
            if !has_timing {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("Subtitle output has no cues: {fmt}"),
                ));
            }
        }
        "TRANSCRIBE" => {
            let raw = fs::read_to_string(path).map_err(|e| {
                EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("Transcript is not valid UTF-8 text: {e}"),
                )
            })?;
            if raw.trim().is_empty() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Transcript is empty".to_string(),
                ));
            }
        }
        "JSON" => {
            let raw = fs::read_to_string(path)?;
            serde_json::from_str::<serde_json::Value>(&raw).map_err(|e| {
                EngineError::ValidationFailed(path.display().to_string(), e.to_string())
            })?;
        }
        "YAML" | "YML" => {
            let raw = fs::read_to_string(path)?;
            serde_yaml::from_str::<serde_yaml::Value>(&raw).map_err(|e| {
                EngineError::ValidationFailed(path.display().to_string(), e.to_string())
            })?;
        }
        "TOML" => {
            let raw = fs::read_to_string(path)?;
            toml::from_str::<toml::Value>(&raw).map_err(|e| {
                EngineError::ValidationFailed(path.display().to_string(), e.to_string())
            })?;
        }
        "FB2" => {
            let raw = fs::read_to_string(path)?;
            if raw.trim().is_empty() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "FB2 output is empty".to_string(),
                ));
            }
            let mut reader = quick_xml::Reader::from_str(&raw);
            let mut buf = Vec::new();
            let mut root_name: Option<String> = None;
            let mut depth: usize = 0;
            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(quick_xml::events::Event::Start(ref e)) => {
                        if depth == 0 && root_name.is_some() {
                            return Err(EngineError::ValidationFailed(
                                path.display().to_string(),
                                "Multiple XML root elements in FB2".to_string(),
                            ));
                        }
                        if root_name.is_none() {
                            root_name = Some(
                                String::from_utf8_lossy(e.local_name().as_ref()).to_string(),
                            );
                        }
                        depth += 1;
                    }
                    Ok(quick_xml::events::Event::Empty(ref e)) => {
                        if depth == 0 && root_name.is_some() {
                            return Err(EngineError::ValidationFailed(
                                path.display().to_string(),
                                "Multiple XML root elements in FB2".to_string(),
                            ));
                        }
                        if root_name.is_none() {
                            root_name = Some(
                                String::from_utf8_lossy(e.local_name().as_ref()).to_string(),
                            );
                        }
                    }
                    Ok(quick_xml::events::Event::End(_)) => {
                        depth = depth.saturating_sub(1);
                    }
                    Ok(quick_xml::events::Event::Eof) => break,
                    Ok(_) => {}
                    Err(e) => {
                        return Err(EngineError::ValidationFailed(
                            path.display().to_string(),
                            e.to_string(),
                        ))
                    }
                }
                buf.clear();
            }
            if depth != 0 {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Truncated FB2 XML with unclosed element".to_string(),
                ));
            }
            if !root_name
                .as_deref()
                .map(|r| r.eq_ignore_ascii_case("FictionBook"))
                .unwrap_or(false)
            {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("Expected <FictionBook> root element, found {root_name:?}"),
                ));
            }
        }
        "RST" => {
            let raw = fs::read_to_string(path)?;
            if raw.trim().is_empty() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "RST output is empty".to_string(),
                ));
            }
        }
        "XML" => {
            let raw = fs::read_to_string(path)?;
            let mut reader = quick_xml::Reader::from_str(&raw);
            let mut buf = Vec::new();
            let mut saw_root = false;
            let mut depth: usize = 0;
            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(quick_xml::events::Event::Start(_)) => {
                        if depth == 0 && saw_root {
                            return Err(EngineError::ValidationFailed(
                                path.display().to_string(),
                                "Multiple XML root elements".to_string(),
                            ));
                        }
                        saw_root = true;
                        depth += 1;
                    }
                    Ok(quick_xml::events::Event::Empty(_)) => {
                        if depth == 0 && saw_root {
                            return Err(EngineError::ValidationFailed(
                                path.display().to_string(),
                                "Multiple XML root elements".to_string(),
                            ));
                        }
                        saw_root = true;
                    }
                    Ok(quick_xml::events::Event::End(_)) => {
                        depth = depth.saturating_sub(1);
                    }
                    Ok(quick_xml::events::Event::Eof) => break,
                    Ok(_) => {}
                    Err(e) => {
                        return Err(EngineError::ValidationFailed(
                            path.display().to_string(),
                            e.to_string(),
                        ))
                    }
                }
                buf.clear();
            }
            if !saw_root || depth != 0 {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Truncated or empty XML document".to_string(),
                ));
            }
        }
        "SVG" => {
            let raw = fs::read_to_string(path)?;
            if !raw.to_ascii_lowercase().contains("<svg") {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "SVG output has no <svg> element".to_string(),
                ));
            }
        }
        "DXF" => {
            let raw = fs::read_to_string(path)?;
            if !raw.contains("SECTION") || !raw.contains("ENTITIES") {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "DXF output has no ENTITIES section".to_string(),
                ));
            }
        }
        "STL" => {
            let bytes = fs::read(path)?;
            let binary_ok = bytes.len() >= 84 && {
                let count =
                    u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
                count > 0 && bytes.len() == 84 + count * 50
            };
            let ascii_ok = bytes.starts_with(b"solid")
                && String::from_utf8_lossy(&bytes).contains("facet");
            if !binary_ok && !ascii_ok {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid STL (neither binary count nor ASCII facets)".to_string(),
                ));
            }
        }
        "OBJ" => {
            let raw = fs::read_to_string(path)?;
            let has_vertex = raw.lines().any(|l| l.starts_with("v "));
            let has_face = raw.lines().any(|l| l.starts_with("f "));
            if !has_vertex || !has_face {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "OBJ output lacks vertices or faces".to_string(),
                ));
            }
        }
        "PLY" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 3];
            if f.read(&mut hdr)? < 3 || &hdr != b"ply" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid PLY header".to_string(),
                ));
            }
        }
        "GLB" => {
            let mut f = File::open(path)?;
            let mut hdr = [0u8; 12];
            if f.read(&mut hdr)? < 12 || &hdr[0..4] != b"glTF" {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid GLB header".to_string(),
                ));
            }
            let version = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            let declared = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as u64;
            if version != 2 || declared != meta.len() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    format!("GLB header mismatch (version {version}, length {declared})"),
                ));
            }
        }
        "GLTF" => {
            let raw = fs::read_to_string(path)?;
            let doc: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
                EngineError::ValidationFailed(path.display().to_string(), e.to_string())
            })?;
            if doc.get("asset").is_none() || doc.get("meshes").is_none() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "glTF JSON lacks asset or meshes".to_string(),
                ));
            }
        }
        "3MF" => {
            let file = File::open(path)?;
            let mut zip = ZipArchive::new(file).map_err(|e| {
                EngineError::ValidationFailed(path.display().to_string(), e.to_string())
            })?;
            if zip.by_name("3D/3dmodel.model").is_err() {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "3MF package lacks 3D/3dmodel.model".to_string(),
                ));
            }
        }
        "DAE" => {
            let raw = fs::read_to_string(path)?;
            if !raw.contains("COLLADA") || !raw.contains("<geometry") {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "DAE output is not a COLLADA document with geometry".to_string(),
                ));
            }
        }
        "FBX" => {
            let bytes = fs::read(path)?;
            let binary_ok = bytes.starts_with(b"Kaydara FBX Binary");
            let ascii_ok = bytes.len() >= 64
                && String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).contains("; FBX");
            if !binary_ok && !ascii_ok {
                return Err(EngineError::ValidationFailed(
                    path.display().to_string(),
                    "Invalid FBX header".to_string(),
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

fn is_unwritable_dir_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    ) || matches!(
        err.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::EROFS)
    )
}

fn probe_dir_writable(dir: &Path) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Not a directory: {}", dir.display()),
        ));
    }
    let meta = fs::metadata(dir)?;
    if meta.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Directory is read-only: {}", dir.display()),
        ));
    }
    let probe = dir.join(format!(".flip-probe-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir(&probe)?;
    let _ = fs::remove_dir(&probe);
    Ok(())
}

fn ensure_writable_dir(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    probe_dir_writable(dir)
}

fn default_downloads_dir() -> PathBuf {
    dirs::download_dir().unwrap_or_else(|| {
        dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Downloads")
    })
}

pub fn resolve_target_dir(source: &Path, prefs: &AppPreferences) -> Result<PathBuf, EngineError> {
    let parent = source.parent().ok_or_else(|| {
        EngineError::ConversionFailed(format!("Source has no parent folder: {}", source.display()))
    })?;
    let subfolder = prefs
        .output_subfolder
        .as_deref()
        .map(|s| s.trim().trim_matches('/'))
        .filter(|s| !s.is_empty() && !s.contains(".."));

    let primary = match subfolder {
        Some(sub) => parent.join(sub),
        None => parent.to_path_buf(),
    };

    let primary_res = if subfolder.is_some() {
        if !primary.exists() {
            probe_dir_writable(parent).and_then(|()| ensure_writable_dir(&primary))
        } else {
            ensure_writable_dir(&primary)
        }
    } else {
        probe_dir_writable(&primary)
    };

    match primary_res {
        Ok(()) => Ok(primary),
        Err(primary_err) if is_unwritable_dir_error(&primary_err) => {
            let fallback = prefs.resolved_fallback_folder();
            if ensure_writable_dir(&fallback).is_ok() {
                log_event(
                    "conversion.target_fallback",
                    Some(json!({
                        "sourceParent": parent.to_string_lossy(),
                        "targetDir": fallback.to_string_lossy(),
                        "reason": primary_err.to_string(),
                    })),
                );
                return Ok(fallback);
            }
            let downloads = default_downloads_dir();
            if downloads != fallback && ensure_writable_dir(&downloads).is_ok() {
                log_event(
                    "conversion.target_fallback",
                    Some(json!({
                        "sourceParent": parent.to_string_lossy(),
                        "targetDir": downloads.to_string_lossy(),
                        "reason": primary_err.to_string(),
                    })),
                );
                return Ok(downloads);
            }
            Err(EngineError::Io(primary_err))
        }
        Err(err) => Err(EngineError::Io(err)),
    }
}

pub fn convert_files(
    paths: &[PathBuf],
    formats: &[String],
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    progress: Option<ProgressCallback<'_>>,
) -> Result<Vec<ConversionResult>, EngineError> {
    convert_files_with_options(paths, formats, prefs, cancel, progress, false)
}

/// [`convert_files_with_options`] plus an explicit video target size (megabytes): when set,
/// video formats are encoded through `media::convert_to_target_size` instead of the recipe's
/// `max size (MB)`. Used by the CLI `--target-size-mb` flag.
#[allow(clippy::too_many_arguments)]
pub fn convert_files_with_target_size(
    paths: &[PathBuf],
    formats: &[String],
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    progress: Option<ProgressCallback<'_>>,
    raw_mode: bool,
    explicit_video_target_mb: Option<f64>,
) -> Result<Vec<ConversionResult>, EngineError> {
    convert_files_inner(
        paths,
        formats,
        prefs,
        cancel,
        progress,
        raw_mode,
        explicit_video_target_mb,
        None,
        None,
    )
}

pub fn convert_files_with_options(
    paths: &[PathBuf],
    formats: &[String],
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    progress: Option<ProgressCallback<'_>>,
    raw_mode: bool,
) -> Result<Vec<ConversionResult>, EngineError> {
    convert_files_inner(
        paths,
        formats,
        prefs,
        cancel,
        progress,
        raw_mode,
        None,
        None,
        None,
    )
}

/// [`convert_files_with_options`] plus the merge page size and orientation chosen in the wheel.
#[allow(clippy::too_many_arguments)]
pub fn convert_files_with_merge_options(
    paths: &[PathBuf],
    formats: &[String],
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    progress: Option<ProgressCallback<'_>>,
    raw_mode: bool,
    merge_page_size: Option<&str>,
    merge_orientation: Option<&str>,
) -> Result<Vec<ConversionResult>, EngineError> {
    convert_files_inner(
        paths,
        formats,
        prefs,
        cancel,
        progress,
        raw_mode,
        None,
        merge_page_size,
        merge_orientation,
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_files_inner(
    paths: &[PathBuf],
    formats: &[String],
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    progress: Option<ProgressCallback<'_>>,
    raw_mode: bool,
    explicit_video_target_mb: Option<f64>,
    merge_page_size: Option<&str>,
    merge_orientation: Option<&str>,
) -> Result<Vec<ConversionResult>, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    let validated = validate_input_files(paths)?;
    let distinct_formats: Vec<String> = {
        let mut seen = Vec::new();
        for f in formats {
            let up = f.trim().trim_start_matches('.').to_ascii_uppercase();
            if !up.is_empty() && !seen.contains(&up) {
                seen.push(up);
            }
        }
        seen
    };
    if distinct_formats.is_empty() {
        return Err(EngineError::Unsupported(
            "Select at least one output format.".to_string(),
        ));
    }

    let _guard = gate()
        .lock()
        .map_err(|_| EngineError::ConversionFailed("Conversion gate poisoned".to_string()))?;

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    let tools = detect_tools(Some(prefs));
    let caps = tools.capabilities();
    let mut results = Vec::new();

    // Handle batch-wide formats first (COMBINE_PDF / ANIMATE_GIF / MERGE_PDF / ZIP).
    // A lone archive asked for ZIP is a per-file repack (tar -> ZIP), not a batch zip of
    // the archive file itself, so it stays on the per-file path below. A lone folder
    // asked for ZIP is the one batch action a folder can take: archive the tree next
    // to the folder.
    let single_archive_zip_repack =
        validated.len() == 1 && ARCHIVE_EXTS.contains(&ext_lower(&validated[0]).as_str());
    let mut per_file_formats = Vec::new();
    for fmt in &distinct_formats {
        if fmt == "COMBINE_PDF"
            || fmt == "ANIMATE_GIF"
            || fmt == "MERGE_PDF"
            || (fmt == "ZIP" && !single_archive_zip_repack)
        {
            if cancel.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            let first = &validated[0];
            let label = format!("{} files → {}", validated.len(), fmt);
            if let Some(cb) = progress {
                cb(15, &label);
            }
            let res = if fmt == "ZIP" {
                run_zip_archive(&validated, first, prefs, cancel)
            } else if fmt == "MERGE_PDF" {
                run_batch_merge_with_options(
                    &validated,
                    fmt,
                    first,
                    prefs,
                    cancel,
                    merge_page_size,
                    merge_orientation,
                )
            } else {
                run_batch_merge(&validated, fmt, first, prefs, cancel)
            };
            match res {
                Ok(committed) => {
                    results.push(ConversionResult {
                        source: first.to_string_lossy().into_owned(),
                        format: fmt.clone(),
                        outputs: committed
                            .into_iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect(),
                        error: None,
                    });
                }
                Err(err) if err.is_cancelled() => return Err(EngineError::Cancelled),
                Err(e) => {
                    results.push(ConversionResult {
                        source: first.to_string_lossy().into_owned(),
                        format: fmt.clone(),
                        outputs: Vec::new(),
                        error: Some(e.to_string()),
                    });
                }
            }
        } else {
            per_file_formats.push(fmt.clone());
        }
    }

    let total_units = (validated.len() * per_file_formats.len()).max(1);

    // Submission order is the historical loop order (source-major, format-minor).
    // Every result is folded back in this order even when units run in parallel
    // and finish out of order.
    let jobs: Vec<(&PathBuf, &String)> = validated
        .iter()
        .flat_map(|source| per_file_formats.iter().map(move |format| (source, format)))
        .collect();
    let unit_labels: Vec<String> = jobs
        .iter()
        .map(|(source, format)| {
            let file_name = source
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file");
            format!("{file_name} → {format}")
        })
        .collect();

    // Batch concurrency: only units whose conversion is audited thread-safe
    // (pure in-process engines, see `batch_exec`) share the bounded pool.
    // Everything else keeps running one at a time. The pool only ever sees
    // per-file units, so the batch-wide actions above (COMBINE_PDF / MERGE_PDF /
    // ANIMATE_GIF / ZIP) stay exclusive.
    let mut parallel_units = Vec::new();
    let mut sequential_units = Vec::new();
    for (index, (source, format)) in jobs.iter().enumerate() {
        if batch_exec::is_parallel_safe_unit(&ext_lower(source), format, &caps, raw_mode) {
            parallel_units.push(index);
        } else {
            sequential_units.push(index);
        }
    }

    let progress_map = std::cell::RefCell::new(batch_exec::AggregateProgress::new(total_units));
    let mut unit_results: Vec<Option<Result<Vec<PathBuf>, EngineError>>> =
        jobs.iter().map(|_| None).collect();

    let max_parallel = batch_exec::default_parallelism(parallel_units.len());
    if parallel_units.len() > 1 && max_parallel > 1 {
        let outcomes = batch_exec::run_ordered(
            &parallel_units,
            max_parallel,
            cancel,
            |index, unit_progress| {
                let (source, format) = jobs[index];
                convert_single_unit_with_target(
                    source,
                    format,
                    prefs,
                    &tools,
                    &caps,
                    cancel,
                    raw_mode,
                    explicit_video_target_mb,
                    unit_progress,
                )
            },
            |event| match event {
                batch_exec::Event::Progress { unit, pct } => {
                    if let Some(mapped) = progress_map.borrow_mut().unit_progress(pct) {
                        if let Some(cb) = progress {
                            cb(mapped, &unit_labels[unit]);
                        }
                    }
                }
                batch_exec::Event::Finished { unit } => {
                    if let Some(mapped) = progress_map.borrow_mut().unit_finished() {
                        if let Some(cb) = progress {
                            cb(mapped, &unit_labels[unit]);
                        }
                    }
                }
            },
        );
        for (slot, outcome) in outcomes.into_iter().enumerate() {
            unit_results[parallel_units[slot]] = outcome;
        }
    } else {
        // Too few audited units to be worth a pool: run everything in order.
        sequential_units.extend(parallel_units);
        sequential_units.sort_unstable();
    }

    for index in sequential_units {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        if let Some(mapped) = progress_map.borrow_mut().unit_started() {
            if let Some(cb) = progress {
                cb(mapped, &unit_labels[index]);
            }
        }

        let (source, format) = jobs[index];
        let outcome = convert_single_unit_with_target(
            source,
            format,
            prefs,
            &tools,
            &caps,
            cancel,
            raw_mode,
            explicit_video_target_mb,
            &|pct| {
                if let Some(mapped) = progress_map.borrow_mut().unit_progress(pct) {
                    if let Some(cb) = progress {
                        cb(mapped, &unit_labels[index]);
                    }
                }
            },
        );
        if matches!(&outcome, Err(err) if err.is_cancelled()) {
            return Err(EngineError::Cancelled);
        }
        if let Some(mapped) = progress_map.borrow_mut().unit_finished() {
            if let Some(cb) = progress {
                cb(mapped, &unit_labels[index]);
            }
        }
        unit_results[index] = Some(outcome);
    }

    // Cancellation is per batch: one cancelled unit stops the whole job and no
    // result of this run is returned, exactly like the sequential loop.
    if cancel.load(Ordering::Relaxed)
        || unit_results
            .iter()
            .flatten()
            .any(|outcome| matches!(outcome, Err(err) if err.is_cancelled()))
    {
        return Err(EngineError::Cancelled);
    }

    for (index, outcome) in unit_results.into_iter().enumerate() {
        let Some(outcome) = outcome else {
            continue;
        };
        let (source, format) = jobs[index];
        match outcome {
            Ok(outputs_vec) => {
                let out_strings: Vec<String> = outputs_vec
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                log_event(
                    "conversion.completed",
                    Some(json!({
                        "source": source.to_string_lossy(),
                        "format": format,
                        "outputs": &out_strings,
                        "rawMode": raw_mode,
                    })),
                );
                results.push(ConversionResult {
                    source: source.to_string_lossy().into_owned(),
                    format: format.clone(),
                    outputs: out_strings,
                    error: None,
                });
            }
            Err(err) if err.is_cancelled() => return Err(EngineError::Cancelled),
            Err(err) => {
                log_event(
                    "conversion.failed",
                    Some(json!({
                        "source": source.to_string_lossy(),
                        "format": format,
                        "error": err.to_string(),
                    })),
                );
                results.push(ConversionResult {
                    source: source.to_string_lossy().into_owned(),
                    format: format.clone(),
                    outputs: Vec::new(),
                    error: Some(err.to_string()),
                });
            }
        }
    }

    Ok(results)
}

fn run_batch_merge(
    sources: &[PathBuf],
    action: &str,
    anchor: &Path,
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<PathBuf>, EngineError> {
    run_batch_merge_with_options(sources, action, anchor, prefs, cancel, None, None)
}

fn run_batch_merge_with_options(
    sources: &[PathBuf],
    action: &str,
    anchor: &Path,
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    merge_page_size: Option<&str>,
    merge_orientation: Option<&str>,
) -> Result<Vec<PathBuf>, EngineError> {
    if !batch_actions(sources).contains(&action.to_string()) {
        return Err(EngineError::Unsupported(format!(
            "Batch action `{action}` is not valid for this file selection."
        )));
    }
    let target_dir = resolve_target_dir(anchor, prefs)?;
    let staging = JobStaging::create(&target_dir)?;

    let (staged_out, target_format) = match action {
        "COMBINE_PDF" => {
            let staged_pdf = staging.staged_path("combined.pdf");
            image::combine_into_pdf(sources, &staged_pdf, staging.dir(), cancel)?;
            (staged_pdf, "PDF")
        }
        "ANIMATE_GIF" => {
            let staged_gif = staging.staged_path("animated.gif");
            image::animate_into_gif(sources, &staged_gif, staging.dir(), cancel)?;
            (staged_gif, "GIF")
        }
        "MERGE_PDF" => {
            let staged_pdf = staging.staged_path("merged.pdf");
            let page_size = merge_page_size
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase());
            let orientation = merge_orientation
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase());
            bridge::convert_pdf_merge(
                &staged_pdf,
                sources,
                page_size.as_deref(),
                orientation.as_deref(),
                Some(cancel),
            )?;
            (staged_pdf, "PDF")
        }
        _ => {
            return Err(EngineError::Unsupported(format!(
                "Unsupported batch action `{action}`."
            )));
        }
    };

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    validate_output(&staged_out, target_format)?;
    let committed = staging.commit_all(&[staged_out], anchor, target_format, false)?;
    staging.cleanup()?;
    Ok(committed)
}

fn run_zip_archive(
    sources: &[PathBuf],
    anchor: &Path,
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<PathBuf>, EngineError> {
    if sources.len() == 1 && sources[0].is_dir() {
        // Folder archive: the whole tree goes into `<Folder>.zip` next to the folder,
        // with a top-level entry named after the folder. `conversion_stem` on a folder
        // path yields the folder name itself (no extension), which is exactly the
        // committed-name stem the staging commit uses below.
        let target_dir = resolve_target_dir(anchor, prefs)?;
        let staging = JobStaging::create(&target_dir)?;
        let staged_zip = staging.staged_path("archive.zip");
        archive::zip_directory(&sources[0], &staged_zip, cancel)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        validate_output(&staged_zip, "ZIP")?;
        let committed = staging.commit_all(&[staged_zip], anchor, "ZIP", false)?;
        staging.cleanup()?;
        return Ok(committed);
    }
    if sources.len() == 1 && ext_lower(&sources[0]) == "zip" {
        return Err(EngineError::Unsupported(
            "Use UNZIP on a single .zip archive.".to_string(),
        ));
    }
    if sources.len() >= 2 && !batch_actions(sources).contains(&"ZIP".to_string()) {
        return Err(EngineError::Unsupported(
            "Batch action `ZIP` is not valid for this file selection.".to_string(),
        ));
    }
    let target_dir = resolve_target_dir(anchor, prefs)?;
    let staging = JobStaging::create(&target_dir)?;
    let staged_zip = staging.staged_path("archive.zip");

    archive::zip_files(sources, &staged_zip, cancel)?;

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    validate_output(&staged_zip, "ZIP")?;
    let committed = staging.commit_all(&[staged_zip], anchor, "ZIP", false)?;
    staging.cleanup()?;
    Ok(committed)
}

pub fn is_raw_text_source_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "md"
            | "markdown"
            | "html"
            | "htm"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "csv"
            | "rst"
            | "fb2"
            | "svg"
    )
}

fn is_raw_text_target_format(format: &str) -> bool {
    matches!(
        format,
        "TXT" | "MD" | "HTML" | "RST" | "CSV" | "JSON" | "YAML" | "YML" | "TOML" | "XML" | "FB2"
    )
}

fn is_raw_rendered_target_format(format: &str) -> bool {
    matches!(
        format,
        "PDF" | "DOCX" | "RTF" | "ODT" | "EPUB" | "PNG" | "JPG" | "WEBP" | "HEIC"
    )
}

fn convert_raw_text_unit(
    source: &Path,
    format: &str,
    staging: &dyn StagingArea,
    prefs: &AppPreferences,
    tools: &DetectedTools,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Option<Vec<PathBuf>>, EngineError> {
    if !is_raw_text_target_format(format) && !is_raw_rendered_target_format(format) {
        return Ok(None);
    }

    let meta = fs::metadata(source)?;
    if meta.len() > document::MAX_HTML_READ_BYTES {
        return Err(EngineError::ConversionFailed(format!(
            "Source file exceeds {} MiB raw text read limit",
            document::MAX_HTML_READ_BYTES / (1024 * 1024)
        )));
    }

    let raw_text = fs::read_to_string(source).map_err(|e| {
        EngineError::ConversionFailed(format!(
            "Raw mode requires valid UTF-8 text source `{}`: {e}",
            source.display()
        ))
    })?;

    if is_raw_text_target_format(format) {
        unit_progress(60);
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        fs::write(&out, raw_text.as_bytes())?;
        return Ok(Some(vec![out]));
    }

    let raw_txt_path = staging.dir().join("raw-source.txt");
    fs::write(&raw_txt_path, raw_text.as_bytes())?;
    let outputs_vec = document::convert(
        &raw_txt_path,
        format,
        staging.dir(),
        prefs,
        tools,
        cancel,
        unit_progress,
    )?;
    Ok(Some(outputs_vec))
}

/// Transcribes one audio or video file; every tool arrives from `DetectedTools`, nothing is searched.
/// `format` is the output token: `TRANSCRIBE` writes plain text, while `SRT`/`VTT` (audio sources
/// only, routed here by `convert_standard_unit`) write whisper's timed subtitle cues.
fn convert_transcribe_unit(
    source: &Path,
    format: &str,
    staging: &dyn StagingArea,
    tools: &DetectedTools,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let whisper_cli = tools.whisper.as_deref().ok_or_else(|| {
        EngineError::Unsupported(
            "Transcribe needs the whisper.cpp command line tool (whisper-cli), which is not installed."
                .to_string(),
        )
    })?;
    let model = tools.whisper_model.as_deref().ok_or_else(|| {
        EngineError::Unsupported(format!(
            "Transcribe needs the model file `{}`, which is missing.",
            transcribe::model_path().display()
        ))
    })?;
    let ffmpeg = tools.ffmpeg.as_deref().ok_or_else(|| {
        EngineError::Unsupported(
            "Transcribe needs FFmpeg to decode the audio, and it is not installed.".to_string(),
        )
    })?;

    let out = staging.staged_path(&format!("output.{}", format_extension(format)));
    let engine_tools = transcribe::TranscribeTools {
        whisper_cli,
        model,
        ffmpeg,
    };
    let transcribe_fmt = match format {
        "SRT" => transcribe::TranscribeFormat::Srt,
        "VTT" => transcribe::TranscribeFormat::Vtt,
        _ => transcribe::TranscribeFormat::Txt,
    };
    transcribe::transcribe_format(
        source,
        &out,
        &engine_tools,
        staging.dir(),
        cancel,
        unit_progress,
        transcribe_fmt,
    )?;
    Ok(vec![out])
}

/// Converts one PDF to PDF/A-2b; both tools arrive from `DetectedTools`, nothing is searched.
fn convert_pdfa_unit(
    source: &Path,
    staging: &dyn StagingArea,
    tools: &DetectedTools,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let ghostscript = tools.ghostscript.as_deref().ok_or_else(|| {
        EngineError::Unsupported(
            "PDF/A needs Ghostscript (gs), which is not installed.".to_string(),
        )
    })?;
    #[cfg(target_os = "linux")]
    let bridge = tools.bridge.as_deref().unwrap_or_else(|| Path::new(""));
    #[cfg(not(target_os = "linux"))]
    let bridge = tools.bridge.as_deref().ok_or_else(|| {
        EngineError::Unsupported(
            "PDF/A needs FLIP's native bridge to read and prepare the PDF, and it was not found."
                .to_string(),
        )
    })?;

    let out = staging.staged_path(&format!("output.{}", format_extension("PDFA")));
    let engine_tools = pdfa::PdfaTools {
        ghostscript,
        bridge,
    };
    unit_progress(35);
    pdfa::convert(source, &out, &engine_tools, staging.dir(), cancel)?;
    Ok(vec![out])
}

/// Video target size for one conversion: an explicit CLI override wins, otherwise the
/// matching recipe's `max size (MB)` for a video target format. `None` keeps today's
/// quality-driven encode. Mirrors how the image branch reads its recipe in
/// `convert_standard_unit`.
fn video_target_mb_for(
    format: &str,
    prefs: &AppPreferences,
    explicit_video_target_mb: Option<f64>,
) -> Option<f64> {
    if let Some(mb) = explicit_video_target_mb {
        return media::is_video_target_format(format).then_some(mb);
    }
    let recipe = prefs.recipe_for_format(format)?;
    (recipe.target_max_megabytes > 0.0 && media::is_video_target_format(format))
        .then_some(recipe.target_max_megabytes)
}

/// Test-only shorthand for the no-explicit-target conversion.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn convert_standard_unit(
    source: &Path,
    ext: &str,
    format: &str,
    staging: &JobStaging,
    prefs: &AppPreferences,
    tools: &DetectedTools,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    convert_standard_unit_with_target(
        source,
        ext,
        format,
        staging,
        prefs,
        tools,
        cancel,
        unit_progress,
        None,
        true,
    )
}

/// `apply_output_recipe` is false for the intermediate hops of a planned chain: the
/// per-format recipe (quality, max size, metadata stripping) describes the requested
/// output, not a bridge format the user never asked for.
#[allow(clippy::too_many_arguments)]
fn convert_standard_unit_with_target(
    source: &Path,
    ext: &str,
    format: &str,
    staging: &dyn StagingArea,
    prefs: &AppPreferences,
    tools: &DetectedTools,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
    explicit_video_target_mb: Option<f64>,
    apply_output_recipe: bool,
) -> Result<Vec<PathBuf>, EngineError> {
    if ext == "svg" && format == "DXF" {
        // SVG stays in the image family, but DXF is a vector target of its own.
        unit_progress(40);
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        vector::svg_to_dxf(source, &out)?;
        return Ok(vec![out]);
    }
    if ext == "dxf" {
        unit_progress(35);
        let out = vector::dxf_convert(source, format, staging.dir(), prefs, cancel, unit_progress)?;
        return Ok(vec![out]);
    }
    if IMAGE_EXTS.contains(&ext) {
        unit_progress(35);
        // GIF is also an FFmpeg video container: media targets go through the media engine.
        if ext == "gif"
            && !matches!(
                format,
                "PNG" | "JPG" | "WEBP" | "HEIC" | "PDF" | "TIFF" | "GIF" | "BMP" | "ICO" | "ICNS"
                    | "TXT" | "REMOVE_BG" | "PDFA"
            )
        {
            if format == "TRANSCRIBE" {
                return convert_transcribe_unit(source, format, staging, tools, cancel, unit_progress);
            }
            let out = staging.staged_path(&format!("output.{}", format_extension(format)));
            let target_mb = if apply_output_recipe {
                video_target_mb_for(format, prefs, explicit_video_target_mb)
            } else {
                None
            };
            if let Some(target_mb) = target_mb {
                media::convert_to_target_size(source, &out, target_mb, tools, cancel, unit_progress)?;
            } else {
                media::convert(source, format, &out, tools, cancel, unit_progress)?;
            }
            return Ok(vec![out]);
        }
        if format == "PDFA" {
            // Ghostscript only reads PDF, so the image becomes a PDF first and that intermediate
            // is what the PDF/A step rewrites inside the same staging folder.
            let intermediate = staging.staged_path("pdfa-source.pdf");
            image::convert(
                source,
                "PDF",
                &intermediate,
                staging.dir(),
                image::ImageEncodeOptions {
                    quality_pct: prefs.image_quality,
                    preserve_exif: prefs.preserve_exif,
                    strip_gps_exif: prefs.strip_gps_exif,
                },
                cancel,
            )?;
            return convert_pdfa_unit(&intermediate, staging, tools, cancel, unit_progress);
        }
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        let recipe = if apply_output_recipe {
            prefs.recipe_for_format(format)
        } else {
            None
        };
        let quality_pct = recipe
            .filter(|r| r.quality >= 10)
            .map(|r| r.quality)
            .unwrap_or(prefs.image_quality);
        let strip_all = recipe.is_some_and(|r| r.strip_metadata);
        image::convert(
            source,
            format,
            &out,
            staging.dir(),
            image::ImageEncodeOptions {
                quality_pct,
                preserve_exif: prefs.preserve_exif && !strip_all,
                strip_gps_exif: prefs.strip_gps_exif || strip_all,
            },
            cancel,
        )?;
        if let Some(r) = recipe {
            image::apply_recipe_limits(&out, format, r, quality_pct, cancel)?;
        }
        Ok(vec![out])
    } else if crate::core::policy::DATA_EXTS.contains(&ext) {
        unit_progress(40);
        if format == "PDFA" {
            // Data reaches PDF through the same table-to-PDF path a PDF export uses; Ghostscript
            // then turns that intermediate into PDF/A inside this staging folder.
            let intermediate = staging.staged_path("pdfa-source.pdf");
            data::convert(source, "PDF", &intermediate, staging.dir(), &prefs.pdf_page_size, cancel)?;
            return convert_pdfa_unit(&intermediate, staging, tools, cancel, unit_progress);
        }
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        data::convert(source, format, &out, staging.dir(), &prefs.pdf_page_size, cancel)?;
        Ok(vec![out])
    } else if crate::core::policy::is_subtitle_ext(ext) {
        // Subtitle files are "documents" for the wheel's grouping, but only FFmpeg converts them.
        unit_progress(35);
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        media::convert(source, format, &out, tools, cancel, unit_progress)?;
        Ok(vec![out])
    } else if is_media_ext(ext) {
        // Audio sources get SRT/VTT from whisper (there is no subtitle track to extract);
        // video sources keep extracting their embedded subtitle track via FFmpeg.
        let audio_whisper_subs = crate::core::policy::AUDIO_ALL_EXTS.contains(&ext)
            && matches!(format, "SRT" | "VTT");
        if format == "TRANSCRIBE" || audio_whisper_subs {
            // The whole job holds the global conversion gate, so a long transcription blocks other
            // conversions until it finishes. That is intentional: one external tool at a time.
            return convert_transcribe_unit(source, format, staging, tools, cancel, unit_progress);
        }
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        let target_mb = if apply_output_recipe {
            video_target_mb_for(format, prefs, explicit_video_target_mb)
        } else {
            None
        };
        if let Some(target_mb) = target_mb {
            media::convert_to_target_size(source, &out, target_mb, tools, cancel, unit_progress)?;
        } else {
            media::convert(source, format, &out, tools, cancel, unit_progress)?;
        }
        Ok(vec![out])
    } else if ext == "pdf" {
        if format == "PDFA" {
            // The whole job holds the global conversion gate, so a long PDF/A conversion blocks other
            // conversions until it finishes. That is intentional: one external tool at a time.
            return convert_pdfa_unit(source, staging, tools, cancel, unit_progress);
        }
        pdf::convert(source, format, staging.dir(), prefs, tools, cancel, unit_progress)
    } else if ext == "cbz" && matches!(format, "PDF" | "EPUB" | "TXT") {
        comic::convert(source, format, staging.dir(), cancel, unit_progress)
    } else if ARCHIVE_EXTS.contains(&ext) {
        unit_progress(35);
        if format == "UNZIP" {
            let extract_dir = staging.staged_path("extracted");
            archive::extract_archive(source, &extract_dir, cancel)?;
            Ok(vec![extract_dir])
        } else {
            let out = staging.staged_path(&format!("output.{}", format_extension(format)));
            archive::repack_archive(source, format, &out, staging.dir(), cancel)?;
            Ok(vec![out])
        }
    } else if GEO_EXTS.contains(&ext) {
        unit_progress(40);
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        geo::convert(source, format, &out)?;
        Ok(vec![out])
    } else if MESH_EXTS.contains(&ext) {
        unit_progress(35);
        mesh3d::convert(source, ext, format, staging.dir(), prefs, cancel, unit_progress)
    } else if ext == "epub" && matches!(format, "TAR" | "TGZ" | "GZ" | "7Z") {
        unit_progress(35);
        let out = staging.staged_path(&format!("output.{}", format_extension(format)));
        archive::pack_single_file(source, format, &out, cancel)?;
        Ok(vec![out])
    } else {
        // Text documents reach PDF/A through an intermediate PDF; the sub-folder keeps the
        // intermediate PDF from colliding with the PDF/A output name inside the staging dir.
        if format == "PDFA" {
            let sub = staging.staged_path("pdfa-doc");
            std::fs::create_dir_all(&sub)?;
            let pdf_outputs = document::convert(source, "PDF", &sub, prefs, tools, cancel, unit_progress)?;
            let pdf_path = pdf_outputs.first().cloned().ok_or_else(|| {
                EngineError::ConversionFailed("Document produced no PDF for PDF/A".to_string())
            })?;
            return convert_pdfa_unit(&pdf_path, staging, tools, cancel, unit_progress);
        }
        document::convert(source, format, staging.dir(), prefs, tools, cancel, unit_progress)
    }
}

/// Image tools keep the source's format, so the output format is resolved from the source and the
/// result is committed under a descriptive suffix (`photo-crop-9x16.jpg`), never over the original.
fn convert_image_tool_unit(
    source: &Path,
    tool: image_tools::ImageTool,
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let ext = ext_lower(source);
    if !image_tools::tools_for_ext(&ext).contains(&tool.token()) {
        return Err(EngineError::Unsupported(format!(
            "Tool unavailable: .{ext} → {}",
            tool.token()
        )));
    }

    validate_container(source)?;
    let target_dir = resolve_target_dir(source, prefs)?;
    let staging = JobStaging::create(&target_dir)?;
    let out_format = tool.output_format(&ext);
    let staged = staging.staged_path(&format!("output.{}", format_extension(out_format)));

    unit_progress(35);
    image_tools::apply(tool, source, &staged, staging.dir(), prefs.image_quality, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    validate_output(&staged, out_format)?;
    let committed = staging.commit_one(&staged, source, Some(tool.suffix()), out_format)?;
    staging.cleanup()?;
    Ok(vec![committed])
}

/// Audio in, a 1920×480 transparent PNG of the waveform out, committed as `track-waveform.png`.
fn convert_waveform_png_unit(
    source: &Path,
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let ext = ext_lower(source);
    if !AUDIO_ALL_EXTS.contains(&ext.as_str()) {
        return Err(EngineError::Unsupported(format!(
            "Tool unavailable: .{ext} → WAVEFORM_PNG"
        )));
    }

    validate_container(source)?;
    let target_dir = resolve_target_dir(source, prefs)?;
    let staging = JobStaging::create(&target_dir)?;
    let staged = staging.staged_path("output.png");

    unit_progress(35);
    bridge::waveform_png(source, &staged, 1920, 480, Some(cancel))?;
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    validate_output(&staged, "PNG")?;
    let committed = staging.commit_one(&staged, source, Some("-waveform"), "PNG")?;
    staging.cleanup()?;
    Ok(vec![committed])
}

/// Test-only shorthand for the no-explicit-target conversion.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn convert_single_unit(
    source: &Path,
    format: &str,
    prefs: &AppPreferences,
    tools: &DetectedTools,
    caps: &EngineCapabilities,
    cancel: &Arc<AtomicBool>,
    raw_mode: bool,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    convert_single_unit_with_target(
        source,
        format,
        prefs,
        tools,
        caps,
        cancel,
        raw_mode,
        None,
        unit_progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_single_unit_with_target(
    source: &Path,
    format: &str,
    prefs: &AppPreferences,
    tools: &DetectedTools,
    caps: &EngineCapabilities,
    cancel: &Arc<AtomicBool>,
    raw_mode: bool,
    explicit_video_target_mb: Option<f64>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    if let Some(tool) = image_tools::ImageTool::parse(format) {
        return convert_image_tool_unit(source, tool, prefs, cancel, unit_progress);
    }
    // The waveform quick tool is the audio counterpart of the image tools: it never touches the
    // source, it draws the peaks into a transparent PNG beside it.
    if format == "WAVEFORM_PNG" {
        return convert_waveform_png_unit(source, prefs, cancel, unit_progress);
    }

    let available = outputs(&[source], caps);
    if !available.contains(&format.to_string()) {
        return Err(EngineError::Unsupported(format!(
            "Conversion unavailable: .{} → {}",
            ext_lower(source),
            format
        )));
    }

    validate_container(source)?;

    let ext = ext_lower(source);
    let target_dir = resolve_target_dir(source, prefs)?;
    let staging = JobStaging::create(&target_dir)?;

    // Wave A: when the policy planner registered a multi-hop route for this
    // source/target pair, run it atomically through the same per-unit dispatcher
    // instead of the direct engine table. Raw mode and direct targets keep the
    // historical path unchanged, and the chain never re-enters the public
    // dispatch entry point (whose conversion gate this job already holds).
    let planned_chain = if raw_mode {
        None
    } else {
        crate::core::policy::planned_conversion_hops(&ext, format, caps)
    };

    let staged_outputs: Vec<PathBuf> = if let Some(planned) = planned_chain.filter(|c| c.len() > 1) {
        route_exec::run_chain(
            source,
            &planned,
            &staging,
            cancel,
            unit_progress,
            |hop_source, hop_format, hop_staging, hop_progress, position| {
                convert_standard_unit_with_target(
                    hop_source,
                    &ext_lower(hop_source),
                    hop_format,
                    hop_staging,
                    prefs,
                    tools,
                    cancel,
                    hop_progress,
                    if position.is_final() {
                        explicit_video_target_mb
                    } else {
                        None
                    },
                    // Intermediate bridge formats never get the requested
                    // output's recipe (quality, max size, metadata stripping).
                    position.is_final(),
                )
            },
        )?
    } else if raw_mode && is_raw_text_source_ext(&ext) {
        if let Some(raw_outputs) = convert_raw_text_unit(
            source,
            format,
            &staging,
            prefs,
            tools,
            cancel,
            unit_progress,
        )? {
            raw_outputs
        } else {
            convert_standard_unit_with_target(
                source,
                &ext,
                format,
                &staging,
                prefs,
                tools,
                cancel,
                unit_progress,
                explicit_video_target_mb,
                true,
            )?
        }
    } else {
        convert_standard_unit_with_target(
            source,
            &ext,
            format,
            &staging,
            prefs,
            tools,
            cancel,
            unit_progress,
            explicit_video_target_mb,
            true,
        )?
    };

    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    if staged_outputs.is_empty() {
        return Err(EngineError::ConversionFailed(
            "Engine produced zero output files".to_string(),
        ));
    }

    for staged in &staged_outputs {
        validate_output_with_mode(staged, format, raw_mode)?;
    }

    let is_multipage = staged_outputs.len() > 1
        || ((ext == "pdf"
            || crate::core::policy::DOC_NATIVE_EXTS.contains(&ext.as_str())
            || crate::core::policy::DOC_PANDOC_ONLY_EXTS.contains(&ext.as_str()))
            && matches!(format, "PNG" | "JPG" | "WEBP" | "HEIC" | "TIFF"));

    // STRIP_METADATA produces a PDF, but `naming::format_extension` lives outside this
    // worker's owned files and maps the token to `.strip_metadata` by lowercasing. Commit
    // it as `PDF` so the result is `report 2.pdf`, never `report.strip_metadata`, and the
    // original is never overwritten (the staging commit refuses existing names).
    let commit_format = if format == "STRIP_METADATA" { "PDF" } else { format };
    let committed = staging.commit_all(&staged_outputs, source, commit_format, is_multipage)?;
    staging.cleanup()?;
    Ok(committed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_input_is_archived_next_to_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        // Dotted folder name: the zip must be `My.Folder.zip`, not `My.zip`.
        let folder = dir.path().join("My.Folder");
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::write(folder.join("notes.txt"), b"folder notes").unwrap();
        fs::write(folder.join("sub/data.txt"), b"nested data").unwrap();

        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let results = convert_files_with_options(
            std::slice::from_ref(&folder),
            &["ZIP".to_string()],
            &prefs,
            &cancel,
            None,
            false,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        let result = &results[0];
        assert!(result.error.is_none(), "folder archive failed: {:?}", result.error);
        let expected = dir.path().join("My.Folder.zip");
        assert_eq!(result.outputs, vec![expected.to_string_lossy().into_owned()]);
        assert!(expected.is_file());

        // And the archive really holds the tree under a top-level entry named after
        // the folder.
        let extract = dir.path().join("extracted");
        archive::unzip_archive(&expected, &extract, &cancel).unwrap();
        assert_eq!(
            fs::read(extract.join("My.Folder/notes.txt")).unwrap(),
            b"folder notes"
        );
        assert_eq!(
            fs::read(extract.join("My.Folder/sub/data.txt")).unwrap(),
            b"nested data"
        );

        // A second run never overwrites: it lands on the ` 2` collision name.
        let again = convert_files_with_options(
            &[folder],
            &["ZIP".to_string()],
            &prefs,
            &cancel,
            None,
            false,
        )
        .unwrap();
        assert!(again[0].error.is_none());
        assert_eq!(
            again[0].outputs,
            vec![dir.path().join("My.Folder 2.zip").to_string_lossy().into_owned()]
        );
    }

    #[test]
    fn every_extended_media_and_subtitle_output_is_checked_by_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.bin");
        std::fs::write(&junk, b"this is not a media file at all, just text").unwrap();
        // Control: a format with no header check accepts the same file, so a failure below is real.
        assert!(validate_output(&junk, "NO_SUCH_FORMAT").is_ok());
        for fmt in [
            "AC3", "EAC3", "WV", "MP2", "AU", "VOC", "MKA", "3GP", "TS", "M2TS", "FLV", "F4V", "ASF",
            "WMV", "VOB", "OGV", "RM", "SRT", "VTT", "ASS",
        ] {
            assert!(
                validate_output(&junk, fmt).is_err(),
                "{fmt}: a junk file must fail the output check"
            );
        }
    }

    #[test]
    fn archive_repack_outputs_are_checked_by_their_headers() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.bin");
        std::fs::write(&junk, b"this is not an archive at all, just text padding padding padding").unwrap();
        for fmt in ["TAR", "TGZ", "GZ", "7Z"] {
            assert!(
                validate_output(&junk, fmt).is_err(),
                "{fmt}: a junk file must fail the output check"
            );
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let src = dir.path().join("payload.txt");
        std::fs::write(&src, b"payload").unwrap();

        let tar = dir.path().join("payload.tar");
        archive::tar_files(std::slice::from_ref(&src), &tar, &cancel).unwrap();
        assert!(validate_output(&tar, "TAR").is_ok());

        let tgz = dir.path().join("payload.tgz");
        archive::tgz_files(std::slice::from_ref(&src), &tgz, &cancel).unwrap();
        assert!(validate_output(&tgz, "TGZ").is_ok());

        let gz = dir.path().join("payload.txt.gz");
        archive::gz_file(std::slice::from_ref(&src), &gz, &cancel).unwrap();
        assert!(validate_output(&gz, "GZ").is_ok());

        let sevenz = dir.path().join("payload.7z");
        sevenz_rust::compress_to_path(&src, &sevenz).unwrap();
        assert!(validate_output(&sevenz, "7Z").is_ok());
        assert!(validate_output(&tar, "ZIP").is_err(), "a tar must not pass as ZIP");
    }

    #[test]
    fn unwritable_dir_error_classifies_readonly_and_permission_codes() {
        assert!(is_unwritable_dir_error(&std::io::Error::from_raw_os_error(
            libc::EROFS
        )));
        assert!(is_unwritable_dir_error(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(is_unwritable_dir_error(&std::io::Error::from_raw_os_error(
            libc::EPERM
        )));
        assert!(is_unwritable_dir_error(&std::io::Error::new(
            std::io::ErrorKind::ReadOnlyFilesystem,
            "rofs"
        )));
        assert!(!is_unwritable_dir_error(&std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing"
        )));
    }

    #[test]
    fn detect_tools_with_honors_env_disable_flags() {
        let disabled = detect_tools_with(None, &|key| match key {
            "FLIP_DISABLE_FFMPEG" => Some("1".to_string()),
            "FLIP_DISABLE_PANDOC" => Some("true".to_string()),
            _ => None,
        });
        assert!(disabled.ffmpeg.is_none());
        assert!(disabled.ffprobe.is_none());
        assert!(disabled.pandoc.is_none());

        let only_ffmpeg_flag_zero = detect_tools_with(None, &|key| match key {
            "FLIP_DISABLE_FFMPEG" => Some("0".to_string()),
            _ => None,
        });
        // "0" does not forcibly disable an installed ffmpeg
        assert_eq!(
            only_ffmpeg_flag_zero.ffmpeg.is_some(),
            find_tool(None, "ffmpeg").is_some()
        );
    }

    #[test]
    fn detect_tools_with_honors_none_and_disabled_path_overrides() {
        let prefs = AppPreferences {
            ffmpeg_path: Some("none".to_string()),
            pandoc_path: Some(" DISABLED ".to_string()),
            ..Default::default()
        };
        let tools = detect_tools_with(Some(&prefs), &|_| None);
        assert!(tools.ffmpeg.is_none());
        assert!(tools.ffprobe.is_none());
        assert!(tools.pandoc.is_none());
        assert!(find_tool(Some("none"), "ffmpeg").is_none());
        assert!(find_tool(Some("disabled"), "pandoc").is_none());
    }

    #[test]
    fn detect_tools_with_honors_whisper_disable_flag() {
        let disabled = detect_tools_with(None, &|key| match key {
            "FLIP_DISABLE_WHISPER" => Some("1".to_string()),
            _ => None,
        });
        assert!(disabled.whisper.is_none());
        assert!(disabled.whisper_model.is_none());

        // Without the flag the result mirrors what this machine actually has.
        let enabled = detect_tools_with(None, &|_| None);
        let expected_binary =
            find_tool(None, "whisper-cli").or_else(|| find_tool(None, "whisper-cpp"));
        assert_eq!(enabled.whisper.is_some(), expected_binary.is_some());
        assert_eq!(enabled.whisper_model.is_some(), transcribe::model_path().is_file());
    }

    #[test]
    fn whisper_capability_needs_binary_model_and_ffmpeg() {
        let base = DetectedTools {
            ffmpeg: Some(PathBuf::from("/opt/homebrew/bin/ffmpeg")),
            ffprobe: None,
            pandoc: None,
            bridge: None,
            pages: false,
            numbers: false,
            keynote: false,
            whisper: Some(PathBuf::from("/opt/homebrew/bin/whisper-cli")),
            whisper_model: Some(PathBuf::from("/tmp/ggml-small.bin")),
            ghostscript: None,
        };
        assert!(base.capabilities().whisper);

        let mut no_binary = base.clone();
        no_binary.whisper = None;
        assert!(!no_binary.capabilities().whisper);

        let mut no_model = base.clone();
        no_model.whisper_model = None;
        assert!(!no_model.capabilities().whisper);

        let mut no_ffmpeg = base.clone();
        no_ffmpeg.ffmpeg = None;
        assert!(!no_ffmpeg.capabilities().whisper);
    }

    #[test]
    fn convert_single_unit_routes_transcribe_through_fake_tools() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fakes = dir.path().join("fakes");
        fs::create_dir(&fakes).unwrap();

        // Fake ffmpeg: decoding writes a stub file to its last argument; `volumedetect` reports
        // a loud enough peak and writes nothing.
        let ffmpeg = fakes.join("ffmpeg");
        fs::write(
            &ffmpeg,
            "#!/bin/sh\ncase \"$*\" in\n  *volumedetect*)\n    printf '[Parsed_volumedetect_0 @ 0x0] max_volume: -12.0 dB\\n' >&2\n    exit 0 ;;\nesac\nfor last do :; done\nprintf 'RIFFfake' > \"$last\"\n",
        )
        .unwrap();
        fs::set_permissions(&ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

        // Fake whisper-cli: writes the transcript next to the `-of` prefix.
        let whisper = fakes.join("whisper-cli");
        fs::write(
            &whisper,
            "#!/bin/sh\nprefix=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -of) prefix=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\nprintf 'Hello from the fake whisper.\\n' > \"$prefix.txt\"\n",
        )
        .unwrap();
        fs::set_permissions(&whisper, fs::Permissions::from_mode(0o755)).unwrap();

        let model = fakes.join("ggml-small.bin");
        fs::write(&model, b"fake-model-bytes").unwrap();

        let source = dir.path().join("meeting.m4a");
        fs::write(&source, b"fake audio bytes").unwrap();

        let tools = DetectedTools {
            ffmpeg: Some(ffmpeg),
            ffprobe: None,
            pandoc: None,
            bridge: None,
            pages: false,
            numbers: false,
            keynote: false,
            whisper: Some(whisper),
            whisper_model: Some(model),
            ghostscript: None,
        };
        let caps = tools.capabilities();
        assert!(caps.whisper);

        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let outputs_vec = convert_single_unit(
            &source,
            "TRANSCRIBE",
            &prefs,
            &tools,
            &caps,
            &cancel,
            false,
            &|_| {},
        )
        .unwrap();
        assert_eq!(outputs_vec.len(), 1);
        assert_eq!(
            outputs_vec[0].file_name().and_then(|n| n.to_str()),
            Some("meeting.txt")
        );
        assert_eq!(
            fs::read_to_string(&outputs_vec[0]).unwrap(),
            "Hello from the fake whisper.\n"
        );
        assert!(validate_output(&outputs_vec[0], "TRANSCRIBE").is_ok());

        // A missing model must be a clean Unsupported error, never a panic.
        let mut without_model = tools.clone();
        without_model.whisper_model = None;
        let staging = JobStaging::create(dir.path()).unwrap();
        let err = convert_standard_unit(
            &source,
            "m4a",
            "TRANSCRIBE",
            &staging,
            &prefs,
            &without_model,
            &cancel,
            &|_| {},
        )
        .unwrap_err();
        assert!(matches!(err, EngineError::Unsupported(_)), "{err}");
        staging.cleanup().unwrap();
    }

    #[test]
    fn validate_output_checks_transcribe_utf8_and_non_blank() {
        let dir = tempfile::tempdir().unwrap();

        let good = dir.path().join("good.txt");
        fs::write(&good, "Ciao, questo è un transcript.\n").unwrap();
        assert!(validate_output(&good, "TRANSCRIBE").is_ok());

        let blank = dir.path().join("blank.txt");
        fs::write(&blank, "  \n\t\n").unwrap();
        let blank_err = validate_output(&blank, "TRANSCRIBE").unwrap_err();
        assert!(blank_err.to_string().contains("Transcript is empty"), "{blank_err}");

        let empty = dir.path().join("empty.txt");
        fs::write(&empty, b"").unwrap();
        assert!(validate_output(&empty, "TRANSCRIBE").is_err());

        let invalid = dir.path().join("invalid.txt");
        fs::write(&invalid, [0xFF, 0xFE, 0x00, 0x41]).unwrap();
        let invalid_err = validate_output(&invalid, "TRANSCRIBE").unwrap_err();
        assert!(
            invalid_err.to_string().contains("not valid UTF-8"),
            "{invalid_err}"
        );
    }

    #[test]
    fn detect_tools_with_honors_ghostscript_disable_flag() {
        let disabled = detect_tools_with(None, &|key| match key {
            "FLIP_DISABLE_GHOSTSCRIPT" => Some("1".to_string()),
            _ => None,
        });
        assert!(disabled.ghostscript.is_none());
        assert!(!disabled.capabilities().ghostscript);

        // `0` does not disable anything: the result mirrors what this machine actually has.
        let expected = find_tool(None, "gs");
        for value in [None, Some("0")] {
            let enabled = detect_tools_with(None, &|key| match key {
                "FLIP_DISABLE_GHOSTSCRIPT" => value.map(String::from),
                _ => None,
            });
            assert_eq!(enabled.ghostscript, expected, "flag value {value:?}");
        }
    }

    /// Builds `<root>/bin/gs` (a stub) and, when `with_profile` is true, the flat sRGB layout next to it.
    fn fake_ghostscript_install(root: &Path, with_profile: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(root.join("bin")).unwrap();
        let gs = root.join("bin").join("gs");
        fs::write(&gs, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&gs, fs::Permissions::from_mode(0o755)).unwrap();
        if with_profile {
            let icc = root.join("share").join("ghostscript").join("iccprofiles");
            fs::create_dir_all(&icc).unwrap();
            fs::write(icc.join("srgb.icc"), b"fake icc").unwrap();
        }
        gs
    }

    fn pdfa_test_tools(gs: Option<PathBuf>, bridge: Option<PathBuf>) -> DetectedTools {
        DetectedTools {
            ffmpeg: None,
            ffprobe: None,
            pandoc: None,
            bridge,
            pages: false,
            numbers: false,
            keynote: false,
            whisper: None,
            whisper_model: None,
            ghostscript: gs,
        }
    }

    #[test]
    fn ghostscript_capability_needs_gs_bridge_and_srgb_profile() {
        let dir = tempfile::tempdir().unwrap();
        let complete = fake_ghostscript_install(&dir.path().join("complete"), true);
        let no_profile = fake_ghostscript_install(&dir.path().join("no-profile"), false);
        let bridge = dir.path().join("flip-macos-bridge");
        fs::write(&bridge, b"stub").unwrap();

        let all_three = pdfa_test_tools(Some(complete.clone()), Some(bridge.clone()));
        assert!(all_three.capabilities().ghostscript);
        // Nothing else turns on with it.
        assert!(!all_three.capabilities().whisper);
        assert!(!all_three.capabilities().ffmpeg);

        // gs present, bridge present, but the profile is missing: not offered.
        let without_profile = pdfa_test_tools(Some(no_profile), Some(bridge.clone()));
        assert!(!without_profile.capabilities().ghostscript);

        // gs and profile present, but no bridge: not offered on macOS; offered on Linux (pure-Rust lopdf).
        let without_bridge = pdfa_test_tools(Some(complete), None);
        #[cfg(not(target_os = "linux"))]
        assert!(!without_bridge.capabilities().ghostscript);
        #[cfg(target_os = "linux")]
        assert!(without_bridge.capabilities().ghostscript);

        // Bridge present, but no gs at all: not offered.
        let without_gs = pdfa_test_tools(None, Some(bridge));
        assert!(!without_gs.capabilities().ghostscript);

        // A gs path that does not exist cannot produce a profile either.
        let missing_gs = pdfa_test_tools(
            Some(dir.path().join("nowhere").join("bin").join("gs")),
            Some(dir.path().join("flip-macos-bridge")),
        );
        assert!(!missing_gs.capabilities().ghostscript);
    }

    #[test]
    fn ghostscript_capability_follows_a_symlinked_gs_to_its_real_install() {
        // Homebrew puts a symlink in /opt/homebrew/bin; the profile lives next to the real binary.
        let dir = tempfile::tempdir().unwrap();
        let real = fake_ghostscript_install(&dir.path().join("Cellar").join("ghostscript"), true);
        let links = dir.path().join("bin");
        fs::create_dir(&links).unwrap();
        let link = links.join("gs");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let bridge = dir.path().join("flip-macos-bridge");
        fs::write(&bridge, b"stub").unwrap();

        assert!(pdfa_test_tools(Some(link), Some(bridge)).capabilities().ghostscript);
    }

    #[test]
    fn validate_output_checks_pdfa_like_a_pdf() {
        let dir = tempfile::tempdir().unwrap();

        let good = dir.path().join("good.pdf");
        fs::write(&good, "%PDF-1.7\nbody\n%%EOF\n").unwrap();
        assert!(validate_output(&good, "PDFA").is_ok());
        assert!(validate_output(&good, "OPTIMIZE_PDF").is_ok());

        let no_header = dir.path().join("no-header.pdf");
        fs::write(&no_header, "hello world, not a pdf\n%%EOF\n").unwrap();
        let err = validate_output(&no_header, "PDFA").unwrap_err();
        assert!(err.to_string().contains("Missing %PDF- header"), "{err}");

        let truncated = dir.path().join("truncated.pdf");
        fs::write(&truncated, "%PDF-1.7\nbody without a trailer\n").unwrap();
        let err = validate_output(&truncated, "PDFA").unwrap_err();
        assert!(err.to_string().contains("missing %%EOF"), "{err}");

        let empty = dir.path().join("empty.pdf");
        fs::write(&empty, b"").unwrap();
        assert!(validate_output(&empty, "PDFA").is_err());
    }

    #[test]
    fn convert_single_unit_routes_pdfa_through_fake_tools() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let tool_dir = tempfile::tempdir().unwrap();

        // Fake Ghostscript: writes a tiny PDF to the file named by `-sOutputFile=` (`%%` is a literal `%`).
        let gs = fake_ghostscript_install(&tool_dir.path().join("gs-install"), true);
        fs::write(
            &gs,
            r##"#!/bin/sh
outfile=
for a in "$@"; do
  case "$a" in
    -sOutputFile=*) outfile=${a#-sOutputFile=} ;;
  esac
done
real=$(printf '%s' "$outfile" | sed 's/%%/%/g')
printf '%%PDF-1.7 fake pdfa output\n%%%%EOF\n' > "$real"
"##,
        )
        .unwrap();

        // Fake bridge: the staged output reads as PDF/A-2b, the source does not; nothing to mark printable.
        let bridge = tool_dir.path().join("flip-macos-bridge");
        fs::write(
            &bridge,
            r##"#!/bin/sh
case "$1" in
  pdf-printable) echo '{"ok":true,"annotations":0,"changed":0,"written":false}' ;;
  pdfa-inspect)
    case "$2" in
      */pdfa-out.pdf) echo '{"ok":true,"pages":2,"characters":900,"locked":false,"outputIntent":true,"part":2,"conformance":"B"}' ;;
      *) echo '{"ok":true,"pages":2,"characters":1000,"locked":false,"outputIntent":false,"part":null,"conformance":null}' ;;
    esac ;;
  *) echo '{"ok":false,"error":"unknown command"}'; exit 1 ;;
esac
"##,
        )
        .unwrap();
        fs::set_permissions(&bridge, fs::Permissions::from_mode(0o755)).unwrap();

        let source = home.path().join("report.pdf");
        let original = b"%PDF-1.7 original bytes\n%%EOF\n";
        fs::write(&source, original).unwrap();

        let tools = pdfa_test_tools(Some(gs), Some(bridge));
        let caps = tools.capabilities();
        assert!(caps.ghostscript);
        assert!(outputs(&[&source], &caps).contains(&"PDFA".to_string()));

        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let outputs_vec = convert_single_unit(
            &source,
            "PDFA",
            &prefs,
            &tools,
            &caps,
            &cancel,
            false,
            &|_| {},
        )
        .unwrap();
        assert_eq!(outputs_vec.len(), 1);
        assert_eq!(
            outputs_vec[0].file_name().and_then(|n| n.to_str()),
            Some("report 2.pdf")
        );
        assert_eq!(outputs_vec[0].parent(), Some(home.path()));
        assert_eq!(
            fs::read_to_string(&outputs_vec[0]).unwrap(),
            "%PDF-1.7 fake pdfa output\n%%EOF\n"
        );
        assert!(validate_output(&outputs_vec[0], "PDFA").is_ok());
        // The original stays as it was, and no staging folder is left behind.
        assert_eq!(fs::read(&source).unwrap(), original);
        let mut names: Vec<String> = fs::read_dir(home.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["report 2.pdf".to_string(), "report.pdf".to_string()]);

        // Without the capability the token is refused before any tool runs.
        let off = pdfa_test_tools(None, None).capabilities();
        let err = convert_single_unit(&source, "PDFA", &prefs, &tools, &off, &cancel, false, &|_| {})
            .unwrap_err();
        assert!(matches!(err, EngineError::Unsupported(_)), "{err}");

        // A missing tool must be a clean Unsupported error, never a panic.
        let staging = JobStaging::create(home.path()).unwrap();
        let broken_cases: Vec<DetectedTools> = {
            #[cfg(target_os = "linux")]
            {
                vec![pdfa_test_tools(None, tools.bridge.clone())]
            }
            #[cfg(not(target_os = "linux"))]
            {
                vec![
                    pdfa_test_tools(None, tools.bridge.clone()),
                    pdfa_test_tools(tools.ghostscript.clone(), None),
                ]
            }
        };
        for broken in broken_cases {
            let err = convert_standard_unit(
                &source,
                "pdf",
                "PDFA",
                &staging,
                &prefs,
                &broken,
                &cancel,
                &|_| {},
            )
            .unwrap_err();
            assert!(matches!(err, EngineError::Unsupported(_)), "{err}");
        }
        staging.cleanup().unwrap();
    }

    /// Builds a minimal two-page PDF carrying document info, catalog XMP and a
    /// Text annotation author, with correct xref offsets so PDFKit can open it.
    fn synthetic_pdf_with_metadata() -> Vec<u8> {
        fn stream(content: &[u8], extra: &str) -> Vec<u8> {
            let mut body = format!("<< /Length {} {}>>\nstream\n", content.len(), extra)
                .into_bytes();
            body.extend_from_slice(content);
            body.extend_from_slice(b"\nendstream");
            body
        }
        let xmp: &[u8] = b"<x:xmpmeta>SECRET_XMP_TITLE_MARKER</x:xmpmeta>";
        let jpeg: [u8; 8] = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0xFF, 0xD9];
        let mut image_obj: Vec<u8> = format!(
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 \
             /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            jpeg.len()
        )
        .into_bytes();
        image_obj.extend_from_slice(&jpeg);
        image_obj.extend_from_slice(b"\nendstream");
        let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R /Metadata 9 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
              /Resources << /Font << /F1 6 0 R >> /XObject << /Im1 10 0 R >> >> \
              /Contents 5 0 R /Annots [7 0 R 8 0 R] /Metadata 11 0 R >>"
                .to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
              /Resources << /Font << /F1 6 0 R >> >> /Contents 5 0 R >>"
                .to_vec(),
            stream(
                b"BT /F1 24 Tf 72 720 Td (HelloStripTest) Tj ET\nq 100 0 0 100 100 100 cm /Im1 Do Q",
                "",
            ),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            b"<< /Type /Annot /Subtype /Text /Rect [100 700 120 720] \
              /Contents (Secret comment body) /T (SECRET_ANNOT_AUTHOR) \
              /NM (SECRET_ANNOT_NAME) /Open false >>"
                .to_vec(),
            b"<< /Type /Annot /Subtype /Link /Rect [72 680 320 710] /Border [0 0 0] \
              /A << /S /URI /URI (https://example.com/strip-test) >> >>"
                .to_vec(),
            stream(xmp, "/Type /Metadata /Subtype /XML"),
            image_obj,
            stream(
                b"<x:xmpmeta>SECRET_PAGE_XMP_MARKER</x:xmpmeta>",
                "/Type /Metadata /Subtype /XML",
            ),
            b"<< /Title (SECRET_DOC_TITLE_MARKER) /Author (SECRET_DOC_AUTHOR_MARKER) \
              /Subject (SECRET_DOC_SUBJECT) /Keywords (SECRET_DOC_KEYWORDS) \
              /Creator (SECRET_DOC_CREATOR) /Producer (SECRET_DOC_PRODUCER) \
              /CreationDate (D:20200101000000Z) /ModDate (D:20210101000000Z) \
              /Trapped /False >>"
                .to_vec(),
        ];
        let mut out: Vec<u8> = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
        let mut offsets: Vec<usize> = Vec::with_capacity(objects.len());
        for (index, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_offset = out.len();
        let size = objects.len() + 1;
        out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
        for offset in &offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {size} /Root 1 0 R /Info 12 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn strip_metadata_strips_info_and_annotation_authors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let source_bytes = synthetic_pdf_with_metadata();
        // Fixture sanity: the markers really are in the source before any engine runs.
        for marker in [
            &b"SECRET_DOC_TITLE_MARKER"[..],
            &b"SECRET_ANNOT_AUTHOR"[..],
            &b"SECRET_XMP_TITLE_MARKER"[..],
            &b"https://example.com/strip-test"[..],
            &b"HelloStripTest"[..],
        ] {
            assert!(
                source_bytes
                    .windows(marker.len())
                    .any(|window| window == marker),
                "fixture must contain {marker:?}"
            );
        }

        // Fake bridge: `strip-metadata <in> <out>` writes a stripped two-page PDF
        // (no document info, no annotation author, no XMP) to the output path.
        // The output is assembled by removing the marker-bearing objects from the
        // fixture shape: a fresh minimal PDF with the same page count and text.
        let bridge = dir.path().join("flip-macos-bridge");
        fs::write(
            &bridge,
            r##"#!/bin/sh
case "$1" in
  strip-metadata)
    out="$3"
    printf '%%PDF-1.7 fake stripped output\n%%%%EOF\n' > "$out"
    echo '{"ok":true,"pages":2,"catalogXMP":false,"pageXMP":0,"annotationsCleared":1,"images":1,"gpsImages":0,"gpsRemoved":0,"gpsKept":0}'
    ;;
  *) echo '{"ok":false,"error":"unknown command"}'; exit 1 ;;
esac
"##,
        )
        .unwrap();
        fs::set_permissions(&bridge, fs::Permissions::from_mode(0o755)).unwrap();

        let tools = pdfa_test_tools(None, Some(bridge));
        let caps = tools.capabilities();
        assert!(outputs(&[&dir.path().join("report.pdf")], &caps)
            .contains(&"STRIP_METADATA".to_string()));

        let source = dir.path().join("report.pdf");
        fs::write(&source, &source_bytes).unwrap();
        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let outputs_vec = convert_single_unit(
            &source,
            "STRIP_METADATA",
            &prefs,
            &tools,
            &caps,
            &cancel,
            false,
            &|_| {},
        )
        .unwrap();
        assert_eq!(outputs_vec.len(), 1);
        assert_eq!(
            outputs_vec[0].file_name().and_then(|n| n.to_str()),
            Some("report 2.pdf"),
            "stripped output must commit as a .pdf and never overwrite the original"
        );
        let stripped = fs::read(&outputs_vec[0]).unwrap();
        // Still parses as a PDF by the same header check every PDF output uses.
        assert!(validate_output(&outputs_vec[0], "STRIP_METADATA").is_ok());
        assert!(stripped.starts_with(b"%PDF-"));
        // Document info, annotation author and XMP markers are gone.
        for marker in [
            &b"SECRET_DOC_TITLE_MARKER"[..],
            &b"SECRET_DOC_AUTHOR_MARKER"[..],
            &b"SECRET_ANNOT_AUTHOR"[..],
            &b"SECRET_ANNOT_NAME"[..],
            &b"SECRET_XMP_TITLE_MARKER"[..],
            &b"SECRET_PAGE_XMP_MARKER"[..],
        ] {
            assert!(
                !stripped.windows(marker.len()).any(|window| window == marker),
                "stripped output still contains {marker:?}"
            );
        }
        // The original is untouched.
        assert_eq!(fs::read(&source).unwrap(), source_bytes);
    }

    #[test]
    fn strip_metadata_end_to_end_with_real_bridge_strips_markers() {
        // Exercises the real Swift bridge when it has been built (native-bridge/build.sh).
        // Skips cleanly when the binary is absent, mirroring the OCR fixture test.
        let bridge = crate::engines::bridge::resolve_bridge_binary();
        let Ok(_bridge) = bridge else {
            eprintln!("skipping: native bridge not built");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("meta.pdf");
        fs::write(&source, synthetic_pdf_with_metadata()).unwrap();
        let out = dir.path().join("stripped.pdf");
        let cancel = Arc::new(AtomicBool::new(false));
        let value = crate::engines::bridge::strip_pdf_metadata(&source, &out, Some(&cancel))
            .expect("strip-metadata via real bridge");
        assert_eq!(value["ok"].as_bool(), Some(true), "{value}");
        assert_eq!(value["pages"].as_u64(), Some(2), "{value}");
        assert_eq!(value["catalogXMP"].as_bool(), Some(false), "{value}");
        assert_eq!(value["pageXMP"].as_u64(), Some(0), "{value}");
        assert_eq!(value["annotationsCleared"].as_u64(), Some(1), "{value}");
        assert!(validate_output(&out, "STRIP_METADATA").is_ok());
        let stripped = fs::read(&out).unwrap();
        for marker in [
            &b"SECRET_DOC_TITLE_MARKER"[..],
            &b"SECRET_DOC_AUTHOR_MARKER"[..],
            &b"SECRET_ANNOT_AUTHOR"[..],
            &b"SECRET_ANNOT_NAME"[..],
            &b"SECRET_XMP_TITLE_MARKER"[..],
            &b"SECRET_PAGE_XMP_MARKER"[..],
        ] {
            assert!(
                !stripped.windows(marker.len()).any(|window| window == marker),
                "real stripped output still contains {marker:?}"
            );
        }
        // Text and the link destination survive the copy.
        assert!(
            stripped
                .windows(b"https://example.com/strip-test".len())
                .any(|window| window == b"https://example.com/strip-test"),
            "link URI must survive stripping"
        );
        // Page count preserved (two /Page objects, zero /Pages kid miscounts aside).
        let page_count = stripped.windows(6).filter(|w| *w == b"/Count").count();
        assert!(page_count >= 1, "stripped PDF must still declare pages");
        // Original untouched.
        assert!(fs::read(&source).unwrap()
            .windows(b"SECRET_DOC_TITLE_MARKER".len())
            .any(|window| window == b"SECRET_DOC_TITLE_MARKER"));
    }

    #[test]
    fn validate_output_checks_fb2_xml_and_rst_non_empty() {
        let dir = tempfile::tempdir().unwrap();

        let valid_fb2 = dir.path().join("valid.fb2");
        fs::write(
            &valid_fb2,
            r#"<?xml version="1.0" encoding="UTF-8"?><FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0"><body><section><p>Hi</p></section></body></FictionBook>"#,
        )
        .unwrap();
        assert!(validate_output(&valid_fb2, "FB2").is_ok());

        let wrong_root_fb2 = dir.path().join("wrong.fb2");
        fs::write(&wrong_root_fb2, "<html/>").unwrap();
        assert!(validate_output(&wrong_root_fb2, "FB2").is_err());

        let malformed_fb2 = dir.path().join("bad.fb2");
        fs::write(&malformed_fb2, "<FictionBook><body></FictionBook>").unwrap();
        assert!(validate_output(&malformed_fb2, "FB2").is_err());

        let truncated_fb2 = dir.path().join("truncated.fb2");
        fs::write(&truncated_fb2, "<FictionBook><body><section><p>unclosed").unwrap();
        assert!(validate_output(&truncated_fb2, "FB2").is_err());

        let multiroot_fb2 = dir.path().join("multiroot.fb2");
        fs::write(&multiroot_fb2, "<FictionBook/> <extra/>").unwrap();
        assert!(validate_output(&multiroot_fb2, "FB2").is_err());

        let valid_rst = dir.path().join("valid.rst");
        fs::write(&valid_rst, "Title\n=====\n\nBody\n").unwrap();
        assert!(validate_output(&valid_rst, "RST").is_ok());

        let blank_rst = dir.path().join("blank.rst");
        fs::write(&blank_rst, "   \n\t\n").unwrap();
        assert!(validate_output(&blank_rst, "RST").is_err());

        // ICO validation checks 00 00 01 00 magic header and decodability
        let valid_ico = dir.path().join("valid.ico");
        let img = ::image::DynamicImage::ImageRgba8(::image::ImageBuffer::from_pixel(
            16,
            16,
            ::image::Rgba([255, 0, 0, 255]),
        ));
        img.save_with_format(&valid_ico, ::image::ImageFormat::Ico)
            .unwrap();
        assert!(validate_output(&valid_ico, "ICO").is_ok());

        let bad_ico = dir.path().join("bad.ico");
        fs::write(&bad_ico, b"PNG\x00not-an-ico").unwrap();
        assert!(validate_output(&bad_ico, "ICO").is_err());
    }

    #[test]
    fn recipe_selects_the_video_target_size_path() {
        use std::os::unix::fs::PermissionsExt;

        // A video recipe with `max size (MB)` set must route through
        // `media::convert_to_target_size`: the fake ffmpeg records its argv, the fake
        // ffprobe reports a 100 s duration, and the staged output gets a real MP4 box.
        let dir = tempfile::tempdir().unwrap();
        let fakes = dir.path().join("fakes");
        fs::create_dir(&fakes).unwrap();
        let log = dir.path().join("ffmpeg.log");
        let ffmpeg = fakes.join("ffmpeg");
        fs::write(
            &ffmpeg,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nfor last do :; done\nprintf '\\x00\\x00\\x00\\x18ftypmp42' > \"$last\"\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();
        let ffprobe = fakes.join("ffprobe");
        fs::write(&ffprobe, "#!/bin/sh\nprintf '100.000000\\n'\n").unwrap();
        fs::set_permissions(&ffprobe, fs::Permissions::from_mode(0o755)).unwrap();

        let source = dir.path().join("clip.mov");
        fs::write(&source, b"fake video bytes").unwrap();
        let tools = DetectedTools {
            ffmpeg: Some(ffmpeg),
            ffprobe: Some(ffprobe),
            pandoc: None,
            bridge: None,
            pages: false,
            numbers: false,
            keynote: false,
            whisper: None,
            whisper_model: None,
            ghostscript: None,
        };
        let caps = tools.capabilities();
        assert!(caps.ffmpeg);
        assert!(outputs(&[&source], &caps).contains(&"MP4".to_string()));

        let mut prefs = AppPreferences {
            recipes: vec![crate::core::preferences::Recipe {
                target_extension: "mp4".to_string(),
                enabled: true,
                target_max_megabytes: 10.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let cancel = Arc::new(AtomicBool::new(false));

        // Recipe present: the target-size path runs (`-b:v` + `-maxrate`/`-bufsize`, no `-crf`).
        let out = convert_single_unit(&source, "MP4", &prefs, &tools, &caps, &cancel, false, &|_| {})
            .unwrap();
        assert_eq!(out.len(), 1);
        let argv = fs::read_to_string(&log).unwrap();
        assert!(argv.contains("-b:v"), "argv: {argv}");
        assert!(argv.contains("-maxrate"), "argv: {argv}");
        assert!(argv.contains("-bufsize"), "argv: {argv}");
        assert!(!argv.contains("-crf"), "argv: {argv}");
        // 100 s, 10 MB, MP4's 160 kbit/s audio: (77_600_000 - 16_000_000) / 100 = 616_000.
        assert!(argv.contains("616000"), "argv: {argv}");
        assert!(validate_output(&out[0], "MP4").is_ok());

        // No recipe: the plain quality path runs (no rate constraints).
        prefs.recipes.clear();
        fs::write(&log, b"").unwrap();
        let _ = convert_single_unit(&source, "MP4", &prefs, &tools, &caps, &cancel, false, &|_| {})
            .unwrap();
        let argv = fs::read_to_string(&log).unwrap();
        assert!(!argv.contains("-maxrate"), "argv: {argv}");
        assert!(argv.contains("-crf"), "argv: {argv}");

        // An explicit CLI override wins over the recipe (10 MB planned with 616 kbit/s above;
        // 20 MB at 100 s plans (155_200_000 - 16_000_000) / 100 = 1_392_000).
        prefs.recipes = vec![crate::core::preferences::Recipe {
            target_extension: "mp4".to_string(),
            enabled: true,
            target_max_megabytes: 10.0,
            ..Default::default()
        }];
        fs::write(&log, b"").unwrap();
        let out = convert_single_unit_with_target(
            &source,
            "MP4",
            &prefs,
            &tools,
            &caps,
            &cancel,
            false,
            Some(20.0),
            &|_| {},
        )
        .unwrap();
        assert!(validate_output(&out[0], "MP4").is_ok());
        let argv = fs::read_to_string(&log).unwrap();
        assert!(argv.contains("1392000"), "argv: {argv}");

        // A disabled recipe, or a non-video format, never takes the video path.
        let disabled = AppPreferences {
            recipes: vec![crate::core::preferences::Recipe {
                target_extension: "mp4".to_string(),
                enabled: false,
                target_max_megabytes: 10.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(video_target_mb_for("MP4", &disabled, None), None);
        assert_eq!(video_target_mb_for("JPG", &prefs, Some(20.0)), None);
        assert_eq!(video_target_mb_for("MP3", &prefs, Some(20.0)), None);
        assert_eq!(video_target_mb_for("MP4", &prefs, None), Some(10.0));
    }

    /// A route the policy planner registered as a chain really runs through the
    /// per-unit dispatcher, hop by hop, and is committed once under the usual
    /// naming rules. `pdf -> GIF` plans as `BMP -> GIF` with the installed engines.
    #[test]
    fn planned_chain_runs_through_the_unit_dispatcher_and_commits_once() {
        if bridge::resolve_bridge_binary().is_err() {
            eprintln!("SKIP: native bridge not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        // One-page PDF seed (image -> PDF is native), so the first hop produces a
        // single BMP and the multi-artifact intermediate rule is not tripped.
        let seed_dir = dir.path().join("seed");
        fs::create_dir_all(&seed_dir).unwrap();
        let seed_png = seed_dir.join("seed.png");
        ::image::RgbaImage::from_pixel(8, 8, ::image::Rgba([10, 20, 30, 255]))
            .save(&seed_png)
            .unwrap();
        let source = dir.path().join("sample.pdf");
        image::convert(
            &seed_png,
            "PDF",
            &source,
            &seed_dir,
            image::ImageEncodeOptions {
                quality_pct: 90,
                preserve_exif: false,
                strip_gps_exif: false,
            },
            &cancel,
        )
        .unwrap();
        let original = fs::read(&source).unwrap();

        let prefs = AppPreferences::default();
        let tools = detect_tools(Some(&prefs));
        let caps = tools.capabilities();
        let Some(planned) = crate::core::policy::planned_conversion_hops("pdf", "GIF", &caps)
        else {
            eprintln!("SKIP: pdf -> GIF is not a planned chain with the installed engines");
            return;
        };
        assert!(
            planned.len() >= 2,
            "planned hops must be a chain, not a direct edge: {planned:?}"
        );

        let outputs = convert_single_unit(
            &source,
            "GIF",
            &prefs,
            &tools,
            &caps,
            &cancel,
            false,
            &|_| {},
        )
        .unwrap();

        assert_eq!(outputs.len(), 1, "a one-page PDF must yield one GIF: {outputs:?}");
        assert_eq!(
            outputs[0].file_name().and_then(|n| n.to_str()),
            Some("sample.gif")
        );
        assert!(validate_output(&outputs[0], "GIF").is_ok());
        assert_eq!(fs::read(&source).unwrap(), original, "the original must be untouched");
        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["sample.gif", "sample.pdf"], "one commit, no staging left");
    }

    /// Parallel chains end to end: a batch of pure in-process data units runs
    /// through the bounded pool and still returns one result per unit in
    /// submission order, with every output committed and no staging left.
    #[test]
    fn parallel_data_units_keep_submission_order_and_commit_every_output() {
        let dir = tempfile::tempdir().unwrap();
        let inputs: Vec<PathBuf> = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("table-{i}.json"));
                fs::write(&path, format!("{{\"row\": {i}, \"name\": \"n{i}\"}}")).unwrap();
                path
            })
            .collect();
        let formats = vec!["CSV".to_string(), "YAML".to_string()];
        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(false));

        let results =
            convert_files_with_options(&inputs, &formats, &prefs, &cancel, None, false).unwrap();

        assert_eq!(results.len(), inputs.len() * formats.len());
        for (index, result) in results.iter().enumerate() {
            assert_eq!(
                result.source,
                inputs[index / formats.len()].to_string_lossy()
            );
            assert_eq!(result.format, formats[index % formats.len()]);
            assert!(result.error.is_none(), "{result:?}");
            assert!(!result.outputs.is_empty());
            for output in &result.outputs {
                assert!(
                    Path::new(output).is_file(),
                    "missing committed output {output}"
                );
            }
        }
        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "table-0.csv",
                "table-0.json",
                "table-0.yaml",
                "table-1.csv",
                "table-1.json",
                "table-1.yaml",
                "table-2.csv",
                "table-2.json",
                "table-2.yaml",
            ],
            "every unit commits exactly one output and no staging leaks"
        );
    }

    /// A batch cancelled before it starts never launches a unit.
    #[test]
    fn cancelled_batch_returns_cancelled_without_results() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("table.json");
        fs::write(&input, "{\"a\": 1}").unwrap();
        let prefs = AppPreferences::default();
        let cancel = Arc::new(AtomicBool::new(true));

        let result = convert_files_with_options(
            &[input],
            &["CSV".to_string()],
            &prefs,
            &cancel,
            None,
            false,
        );
        assert!(matches!(result, Err(EngineError::Cancelled)));
    }
}
