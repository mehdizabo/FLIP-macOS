use crate::core::logging::log_event;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecentConversion {
    pub source_name: String,
    pub target_format: String,
    pub output_path: String,
    pub timestamp_utc: String,
}

/// One watch-folder rule: when a new file appears in `folder_path` with an extension in
/// `include_extensions` (empty = all), convert it to `target_extension`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct WatchFolderRule {
    pub id: String,
    pub folder_path: String,
    pub enabled: bool,
    pub include_extensions: Vec<String>,
    pub target_extension: String,
    pub delete_source_to_trash: bool,
}

impl Default for WatchFolderRule {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            folder_path: String::new(),
            enabled: true,
            include_extensions: Vec::new(),
            target_extension: String::new(),
            delete_source_to_trash: false,
        }
    }
}

/// A named conversion preset automatically applied to conversions targeting `target_extension`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Recipe {
    pub id: String,
    pub enabled: bool,
    pub name: String,
    pub target_extension: String,
    pub max_dimension_px: u32,
    pub quality: u8,
    pub strip_metadata: bool,
    pub target_max_megabytes: f64,
}

impl Default for Recipe {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            enabled: true,
            name: String::new(),
            target_extension: String::new(),
            max_dimension_px: 0,
            quality: 0,
            strip_metadata: false,
            target_max_megabytes: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct AppPreferences {
    pub version: u32,
    #[serde(alias = "SoundEnabled")]
    pub sound_enabled: bool,
    pub haptics_enabled: bool,
    #[serde(default = "default_haptic_intensity")]
    pub haptic_intensity: String,
    #[serde(default = "default_aura_enabled")]
    pub aura_enabled: bool,
    pub notifications_enabled: bool,
    #[serde(alias = "Trigger")]
    pub drag_trigger: String,
    pub idle_shortcut: String,
    pub mouse_trigger_button: Option<u8>,
    pub auto_rename_on_create: bool,
    pub open_after_creating: bool,
    pub launch_at_login: bool,
    pub output_subfolder: Option<String>,
    pub fallback_folder: Option<String>,
    pub image_quality: u8,
    pub preserve_exif: bool,
    pub strip_gps_exif: bool,
    pub pdf_dpi: u16,
    pub pdf_page_size: String,
    pub ffmpeg_path: Option<String>,
    pub pandoc_path: Option<String>,
    pub preferred_formats: HashMap<String, Vec<String>>,
    pub new_file_visible_kinds: Vec<String>,
    pub recent_conversions: Vec<RecentConversion>,
    #[serde(default)]
    pub onboarding_completed: bool,
    pub language: String,
    #[serde(default)]
    pub watch_folders: Vec<WatchFolderRule>,
    #[serde(default)]
    pub recipes: Vec<Recipe>,
    #[serde(default)]
    pub hold_to_open_enabled: bool,
    #[serde(default = "default_hold_to_open_ms")]
    pub hold_to_open_ms: u32,
    #[serde(default)]
    pub last_successful_targets: BTreeMap<String, String>,
    #[serde(default)]
    pub dismissed_engine_advice: Vec<String>,
}

#[cfg(target_os = "linux")]
const DEFAULT_IDLE_SHORTCUT: &str = "Alt+Shift+Space";
#[cfg(not(target_os = "linux"))]
const DEFAULT_IDLE_SHORTCUT: &str = "Option+Shift+Space";

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            version: 1,
            sound_enabled: true,
            haptics_enabled: true,
            haptic_intensity: default_haptic_intensity(),
            aura_enabled: true,
            notifications_enabled: true,
            drag_trigger: "Down".to_string(),
            idle_shortcut: DEFAULT_IDLE_SHORTCUT.to_string(),
            mouse_trigger_button: None,
            auto_rename_on_create: true,
            open_after_creating: false,
            launch_at_login: false,
            output_subfolder: None,
            fallback_folder: None,
            image_quality: 92,
            preserve_exif: true,
            strip_gps_exif: false,
            pdf_dpi: 144,
            pdf_page_size: "a4".to_string(),
            ffmpeg_path: None,
            pandoc_path: None,
            preferred_formats: default_preferred_formats(),
            new_file_visible_kinds: default_new_file_kinds(),
            recent_conversions: Vec::new(),
            onboarding_completed: false,
            language: "en".to_string(),
            watch_folders: Vec::new(),
            recipes: Vec::new(),
            hold_to_open_enabled: false,
            hold_to_open_ms: default_hold_to_open_ms(),
            last_successful_targets: BTreeMap::new(),
            dismissed_engine_advice: Vec::new(),
        }
    }
}

pub fn default_hold_to_open_ms() -> u32 {
    3000
}

pub fn default_haptic_intensity() -> String {
    "firm".to_string()
}

pub fn default_aura_enabled() -> bool {
    true
}

fn normalize_source_ext(source_ext: &str) -> String {
    source_ext.trim().trim_start_matches('.').to_lowercase()
}

pub fn default_preferred_formats() -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    map.insert(
        "image".to_string(),
        vec![
            "PNG",
            "JPG",
            "WEBP",
            "HEIC",
            "PDF",
            "REMOVE_BG",
            "TIFF",
            "GIF",
            "BMP",
            "ICO",
            "ICNS",
            "TXT",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "pdf".to_string(),
        vec![
            "PNG",
            "JPG",
            "TXT",
            "DOCX",
            "OPTIMIZE_PDF",
            "PDFA",
            "MD",
            "HTML",
            "RTF",
            "WEBP",
            "HEIC",
            "TIFF",
            "ODT",
            "EPUB",
            "FB2",
            "RST",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "document".to_string(),
        vec![
            "PDF", "DOCX", "MD", "HTML", "TXT", "RTF", "ODT", "PNG", "JPG", "WEBP", "HEIC", "EPUB",
            "FB2", "RST",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "data".to_string(),
        vec![
            "JSON", "YAML", "TOML", "CSV", "XLSX", "XML", "MD", "HTML", "PDF", "TXT",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "audio".to_string(),
        vec![
            "MP3",
            "M4A",
            "WAV",
            "TRANSCRIBE",
            "FLAC",
            "AIFF",
            "ALAC",
            "CAF",
            "OGG",
            "OPUS",
            "AAC",
            "AC3",
            "EAC3",
            "WV",
            "MP2",
            "AU",
            "VOC",
            "MKA",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "video".to_string(),
        vec![
            "MP4",
            "MOV",
            "GIF",
            "TRANSCRIBE",
            "M4A",
            "MP3",
            "WAV",
            "MKV",
            "WEBM",
            "AVI",
            "M4V",
            "3GP",
            "TS",
            "M2TS",
            "FLV",
            "F4V",
            "ASF",
            "VOB",
            "WMV",
            "OGV",
            "RM",
            "SRT",
            "VTT",
            "ASS",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "mesh".to_string(),
        vec![
            "STL", "OBJ", "PLY", "GLB", "GLTF", "3MF", "FBX", "DAE", "PNG", "JPG", "WEBP", "BMP",
            "PDF", "GIF", "SVG", "DXF",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "vector".to_string(),
        vec!["SVG", "DXF", "PNG", "JPG", "WEBP", "BMP", "PDF"]
            .into_iter()
            .map(String::from)
            .collect(),
    );
    map
}

pub fn default_new_file_kinds() -> Vec<String> {
    vec![
        "folder",
        "txt",
        "md",
        "rtf",
        "docx",
        "xlsx",
        "html",
        "clipboard",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

pub fn expand_tilde_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return dirs::home_dir().unwrap_or_else(std::env::temp_dir);
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(rest);
    }
    PathBuf::from(trimmed)
}

impl AppPreferences {
    #[cfg(target_os = "macos")]
    pub fn app_support_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Library")
            .join("Application Support")
            .join("FLIP")
    }

    #[cfg(target_os = "linux")]
    pub fn app_support_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(std::env::temp_dir)
                    .join(".local")
                    .join("share")
            })
            .join("flip")
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn app_support_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Library")
            .join("Application Support")
            .join("FLIP")
    }

    #[cfg(target_os = "linux")]
    pub fn settings_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(std::env::temp_dir)
                    .join(".config")
            })
            .join("flip")
            .join("settings.json")
    }

    #[cfg(not(target_os = "linux"))]
    pub fn settings_path() -> PathBuf {
        Self::app_support_dir().join("settings.json")
    }

    pub fn runtime_dir() -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            dirs::runtime_dir()
                .map(|d| d.join("flip"))
                .unwrap_or_else(|| {
                    let uid = unsafe { libc::geteuid() };
                    std::env::temp_dir().join(format!("flip-{uid}"))
                })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::app_support_dir()
        }
    }

    pub fn templates_dir() -> PathBuf {
        Self::app_support_dir().join("Templates")
    }

    pub fn resolved_fallback_folder(&self) -> PathBuf {
        if let Some(custom) = &self.fallback_folder {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return expand_tilde_path(trimmed);
            }
        }
        dirs::desktop_dir().unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("Desktop")
        })
    }

    pub fn load() -> Self {
        Self::load_from(&Self::settings_path())
    }

    pub fn load_from(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<AppPreferences>(&raw) {
                Ok(mut prefs) => {
                    prefs.sanitize();
                    prefs
                }
                Err(err) => {
                    log_event(
                        "settings.load.error",
                        Some(json!({ "error": err.to_string() })),
                    );
                    Self::default()
                }
            },
            Err(err) => {
                log_event(
                    "settings.load.error",
                    Some(json!({ "error": err.to_string() })),
                );
                Self::default()
            }
        }
    }

    pub fn sanitize(&mut self) {
        self.image_quality = self.image_quality.clamp(10, 100);
        if self.pdf_dpi < 72 || self.pdf_dpi > 600 {
            self.pdf_dpi = 144;
        }
        if !matches!(self.pdf_page_size.to_lowercase().as_str(), "a4" | "letter") {
            self.pdf_page_size = "a4".to_string();
        }
        let lang = self.language.trim().to_ascii_lowercase();
        self.language = if lang == "it" || lang.starts_with("it-") || lang.starts_with("it_") {
            "it".to_string()
        } else {
            "en".to_string()
        };
        self.haptic_intensity = match self.haptic_intensity.trim().to_ascii_lowercase().as_str() {
            "light" | "1" | "subtle" => "light".to_string(),
            "medium" | "2" => "medium".to_string(),
            "firm" | "3" | "default" => "firm".to_string(),
            "strong" | "4" | "5" | "max" => "strong".to_string(),
            _ => "firm".to_string(),
        };
        if self
            .mouse_trigger_button
            .is_some_and(|b| !(2..=5).contains(&b))
        {
            self.mouse_trigger_button = None;
        }
        if self.recent_conversions.len() > 10 {
            self.recent_conversions.truncate(10);
        }
        self.hold_to_open_ms = self.hold_to_open_ms.clamp(1000, 8000);
        for rule in &mut self.watch_folders {
            rule.include_extensions = rule
                .include_extensions
                .iter()
                .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect();
            rule.target_extension = rule
                .target_extension
                .trim()
                .trim_start_matches('.')
                .to_ascii_lowercase();
            rule.folder_path = rule.folder_path.trim().to_string();
        }
        for recipe in &mut self.recipes {
            recipe.target_extension = recipe
                .target_extension
                .trim()
                .trim_start_matches('.')
                .to_ascii_lowercase();
            if recipe.quality > 0 && recipe.quality < 10 {
                recipe.quality = 10;
            }
            recipe.quality = recipe.quality.min(100);
            if recipe.target_max_megabytes.is_nan() || recipe.target_max_megabytes < 0.0 {
                recipe.target_max_megabytes = 0.0;
            }
        }
        for (family, defaults) in default_preferred_formats() {
            let entry = self
                .preferred_formats
                .entry(family)
                .or_insert_with(|| defaults.clone());
            for fmt in defaults {
                if !entry
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&fmt))
                {
                    entry.push(fmt);
                }
            }
        }
    }

    pub fn record_last_target(&mut self, source_ext: &str, target: &str) {
        let key = normalize_source_ext(source_ext);
        let target = target.trim();
        if key.is_empty() || target.is_empty() {
            return;
        }
        self.last_successful_targets.insert(key, target.to_string());
    }

    pub fn last_target_for(&self, source_ext: &str) -> Option<&str> {
        let key = normalize_source_ext(source_ext);
        if key.is_empty() {
            return None;
        }
        self.last_successful_targets.get(&key).map(String::as_str)
    }

    pub fn dismiss_engine_advice(&mut self, engine: &str) {
        let normalized = engine.trim().to_lowercase();
        if normalized.is_empty() {
            return;
        }
        if !self
            .dismissed_engine_advice
            .iter()
            .any(|e| e == &normalized)
        {
            self.dismissed_engine_advice.push(normalized);
            self.dismissed_engine_advice.sort();
        }
    }

    pub fn is_engine_advice_dismissed(&self, engine: &str) -> bool {
        let normalized = engine.trim().to_lowercase();
        self.dismissed_engine_advice
            .iter()
            .any(|e| e == &normalized)
    }

    pub fn recipe_for_format(&self, format: &str) -> Option<&Recipe> {
        let ext = crate::core::naming::format_extension(format);
        self.recipes
            .iter()
            .find(|r| r.enabled && r.target_extension.eq_ignore_ascii_case(&ext))
    }

    pub fn push_recent(&mut self, item: RecentConversion) {
        self.recent_conversions
            .retain(|existing| existing.output_path != item.output_path);
        self.recent_conversions.insert(0, item);
        if self.recent_conversions.len() > 10 {
            self.recent_conversions.truncate(10);
        }
        for (family, defaults) in default_preferred_formats() {
            let entry = self
                .preferred_formats
                .entry(family)
                .or_insert_with(|| defaults.clone());
            for fmt in defaults {
                if !entry
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&fmt))
                {
                    entry.push(fmt);
                }
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::settings_path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = path.with_file_name(format!(
            "{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("settings.json"),
            Uuid::new_v4().simple()
        ));
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let write_res = fs::write(&temp, json);
        if let Err(e) = write_res {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn mute_and_key_roundtrip_including_legacy_aliases() {
        let raw = r#"{"SoundEnabled":false,"Trigger":"Space"}"#;
        let prefs: AppPreferences = serde_json::from_str(raw).unwrap();
        assert!(!prefs.sound_enabled);
        assert_eq!(prefs.drag_trigger, "Space");
        assert!(prefs.auto_rename_on_create);
    }

    #[test]
    fn atomic_save_and_load_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let prefs = AppPreferences {
            sound_enabled: false,
            notifications_enabled: false,
            drag_trigger: "F8".to_string(),
            image_quality: 85,
            ..Default::default()
        };
        prefs.save_to(&path).unwrap();

        let loaded = AppPreferences::load_from(&path);
        assert!(!loaded.sound_enabled);
        assert!(!loaded.notifications_enabled);
        assert_eq!(loaded.drag_trigger, "F8");
        assert_eq!(loaded.image_quality, 85);

        let legacy: AppPreferences = serde_json::from_str(r#"{"soundEnabled":true}"#).unwrap();
        assert!(legacy.notifications_enabled);
    }

    #[test]
    fn corrupt_settings_falls_back_to_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{not valid json").unwrap();
        let loaded = AppPreferences::load_from(&path);
        assert_eq!(loaded.drag_trigger, "Down");
        assert!(loaded.sound_enabled);
    }

    #[test]
    fn sanitize_preserves_custom_order_while_backfilling_new_defaults() {
        let mut prefs = AppPreferences::default();
        prefs.preferred_formats.insert(
            "document".to_string(),
            vec!["EPUB".into(), "MD".into(), "PDF".into()],
        );
        prefs.sanitize();
        let doc = &prefs.preferred_formats["document"];
        assert_eq!(&doc[0..3], &["EPUB", "MD", "PDF"]);
        assert!(doc.contains(&"HEIC".to_string()));
        assert!(prefs.preferred_formats["pdf"].contains(&"TIFF".to_string()));
        assert!(prefs.preferred_formats["pdf"].contains(&"OPTIMIZE_PDF".to_string()));
        assert!(prefs.preferred_formats["image"].contains(&"REMOVE_BG".to_string()));
        assert!(prefs.preferred_formats["image"].contains(&"ICO".to_string()));
        assert!(prefs.preferred_formats["image"].contains(&"ICNS".to_string()));
        assert!(prefs.preferred_formats["image"].contains(&"TXT".to_string()));
        assert!(prefs.preferred_formats["audio"].contains(&"CAF".to_string()));
    }

    #[test]
    fn transcribe_is_fourth_in_the_audio_and_video_preferred_lists() {
        let map = default_preferred_formats();
        assert_eq!(map["audio"][3], "TRANSCRIBE");
        assert_eq!(map["video"][3], "TRANSCRIBE");
        assert_eq!(&map["audio"][0..3], &["MP3", "M4A", "WAV"]);
        assert_eq!(&map["video"][0..3], &["MP4", "MOV", "GIF"]);
    }

    #[test]
    fn pdfa_follows_optimize_pdf_in_the_pdf_preferred_list() {
        let pdf = &default_preferred_formats()["pdf"];
        let optimize = pdf.iter().position(|f| f == "OPTIMIZE_PDF").unwrap();
        let pdfa = pdf.iter().position(|f| f == "PDFA").unwrap();
        assert_eq!(pdfa, optimize + 1, "pdf={pdf:?}");
        assert_eq!(pdf.iter().filter(|f| f.as_str() == "PDFA").count(), 1);
        // No other family lists it.
        for (family, list) in default_preferred_formats() {
            if family != "pdf" {
                assert!(!list.contains(&"PDFA".to_string()), "{family} lists PDFA");
            }
        }
    }

    #[test]
    fn saved_preferences_get_pdfa_appended_after_the_saved_pdf_order() {
        // No migration: a list saved before PDFA existed keeps its order and gets the token backfilled.
        let mut prefs = AppPreferences::default();
        prefs.preferred_formats.insert(
            "pdf".to_string(),
            vec!["TXT".into(), "PNG".into(), "OPTIMIZE_PDF".into()],
        );
        prefs.sanitize();
        let pdf = &prefs.preferred_formats["pdf"];
        assert_eq!(&pdf[0..3], &["TXT", "PNG", "OPTIMIZE_PDF"]);
        let pdfa = pdf.iter().position(|f| f == "PDFA").unwrap();
        assert!(pdfa >= 3, "PDFA must come after the saved order: {pdf:?}");
        assert_eq!(pdf.iter().filter(|f| f.as_str() == "PDFA").count(), 1);

        // Running sanitize again adds nothing.
        let before = pdf.clone();
        prefs.sanitize();
        assert_eq!(prefs.preferred_formats["pdf"], before);

        // The full list as it was saved before PDF/A existed: the token lands last, after RST (no migration).
        let mut old_full = AppPreferences::default();
        old_full.preferred_formats.insert(
            "pdf".to_string(),
            [
                "PNG",
                "JPG",
                "TXT",
                "DOCX",
                "OPTIMIZE_PDF",
                "MD",
                "HTML",
                "RTF",
                "WEBP",
                "HEIC",
                "TIFF",
                "ODT",
                "EPUB",
                "FB2",
                "RST",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        );
        old_full.sanitize();
        let old_pdf = &old_full.preferred_formats["pdf"];
        assert_eq!(
            old_pdf.last().map(String::as_str),
            Some("PDFA"),
            "{old_pdf:?}"
        );
        assert_eq!(old_pdf.len(), 16, "{old_pdf:?}");

        // A list that already has the token keeps it where the user put it.
        let mut custom = AppPreferences::default();
        custom.preferred_formats.insert(
            "pdf".to_string(),
            vec!["PDFA".into(), "OPTIMIZE_PDF".into()],
        );
        custom.sanitize();
        assert_eq!(
            &custom.preferred_formats["pdf"][0..2],
            &["PDFA", "OPTIMIZE_PDF"]
        );
    }

    #[test]
    fn saved_preferences_get_transcribe_appended_at_the_end() {
        // No migration: an older list keeps its order and the new token is backfilled last.
        let mut prefs = AppPreferences::default();
        prefs
            .preferred_formats
            .insert("audio".to_string(), vec!["WAV".into(), "MP3".into()]);
        prefs.sanitize();
        let audio = &prefs.preferred_formats["audio"];
        assert_eq!(&audio[0..2], &["WAV", "MP3"]);
        let transcribe = audio.iter().position(|f| f == "TRANSCRIBE").unwrap();
        assert!(
            transcribe >= 2,
            "TRANSCRIBE must come after the saved order: {audio:?}"
        );
        let aac = audio.iter().position(|f| f == "AAC").unwrap();
        assert!(transcribe < aac, "TRANSCRIBE must precede AAC: {audio:?}");
        // Wave-1 audio defaults are backfilled after the saved order, so MKA is last now.
        assert_eq!(audio.last().map(String::as_str), Some("MKA"));
    }

    #[test]
    fn language_defaults_to_en_and_sanitizes_cleanly() {
        let def = AppPreferences::default();
        assert_eq!(def.language, "en");

        let mut it_prefs = AppPreferences {
            language: " IT ".to_string(),
            ..Default::default()
        };
        it_prefs.sanitize();
        assert_eq!(it_prefs.language, "it");

        let mut bad_prefs = AppPreferences {
            language: "fr-FR".to_string(),
            ..Default::default()
        };
        bad_prefs.sanitize();
        assert_eq!(bad_prefs.language, "en");

        let mut empty_prefs = AppPreferences {
            language: "".to_string(),
            ..Default::default()
        };
        empty_prefs.sanitize();
        assert_eq!(empty_prefs.language, "en");
    }

    #[test]
    fn haptic_intensity_defaults_to_firm_roundtrips_and_sanitizes() {
        let def = AppPreferences::default();
        assert_eq!(def.haptic_intensity, "firm");

        let legacy: AppPreferences = serde_json::from_str(r#"{"soundEnabled":true}"#).unwrap();
        assert_eq!(legacy.haptic_intensity, "firm");

        let cases = [
            ("light", "light"),
            ("1", "light"),
            ("SUBTLE", "light"),
            (" medium ", "medium"),
            ("2", "medium"),
            ("firm", "firm"),
            ("3", "firm"),
            ("default", "firm"),
            ("STRONG", "strong"),
            ("4", "strong"),
            ("5", "strong"),
            ("max", "strong"),
            ("invalid", "firm"),
            ("", "firm"),
        ];
        for (input, expected) in cases {
            let mut prefs = AppPreferences {
                haptic_intensity: input.to_string(),
                ..Default::default()
            };
            prefs.sanitize();
            assert_eq!(prefs.haptic_intensity, expected, "input: {input:?}");
        }

        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let saved = AppPreferences {
            haptic_intensity: "strong".to_string(),
            ..Default::default()
        };
        saved.save_to(&path).unwrap();
        let loaded = AppPreferences::load_from(&path);
        assert_eq!(loaded.haptic_intensity, "strong");
    }

    #[test]
    fn aura_enabled_defaults_to_true_and_roundtrips_json() {
        let def = AppPreferences::default();
        assert!(def.aura_enabled);

        let legacy: AppPreferences = serde_json::from_str(r#"{"soundEnabled":true}"#).unwrap();
        assert!(legacy.aura_enabled);

        let disabled: AppPreferences = serde_json::from_str(r#"{"auraEnabled":false}"#).unwrap();
        assert!(!disabled.aura_enabled);

        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let saved = AppPreferences {
            aura_enabled: false,
            ..Default::default()
        };
        saved.save_to(&path).unwrap();
        let loaded = AppPreferences::load_from(&path);
        assert!(!loaded.aura_enabled);

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""auraEnabled": false"#));
    }

    #[test]
    fn record_and_read_last_target() {
        let mut prefs = AppPreferences::default();
        prefs.record_last_target("jpg", "JPEG");
        assert_eq!(prefs.last_target_for("jpg"), Some("JPEG"));
        assert_eq!(prefs.last_target_for("png"), None);
    }

    #[test]
    fn last_target_normalizes_source_extension() {
        let mut prefs = AppPreferences::default();
        prefs.record_last_target(".JPG", "JPEG");
        assert_eq!(prefs.last_target_for("jpg"), Some("JPEG"));
        assert_eq!(prefs.last_target_for(".JPG"), Some("JPEG"));
        assert_eq!(prefs.last_target_for(" JPG "), Some("JPEG"));
        assert!(prefs.last_successful_targets.contains_key("jpg"));
        assert!(!prefs.last_successful_targets.contains_key(".JPG"));
    }

    #[test]
    fn last_target_ignores_empty_extension_or_target() {
        let mut prefs = AppPreferences::default();
        prefs.record_last_target("", "JPEG");
        prefs.record_last_target(".", "JPEG");
        prefs.record_last_target("jpg", "");
        prefs.record_last_target("jpg", "   ");
        assert!(prefs.last_successful_targets.is_empty());
        assert_eq!(prefs.last_target_for(""), None);
        assert_eq!(prefs.last_target_for("."), None);
    }

    #[test]
    fn last_successful_targets_survive_json_roundtrip() {
        let mut prefs = AppPreferences::default();
        prefs.record_last_target("pdf", "PDFA");
        prefs.record_last_target(".DOCX", "MERGE_PDF");

        let raw = serde_json::to_string(&prefs).unwrap();
        assert!(raw.contains(r#""lastSuccessfulTargets":{"docx":"MERGE_PDF","pdf":"PDFA"}"#));
        let loaded: AppPreferences = serde_json::from_str(&raw).unwrap();
        assert_eq!(loaded.last_target_for("pdf"), Some("PDFA"));
        assert_eq!(loaded.last_target_for("docx"), Some("MERGE_PDF"));
        assert_eq!(
            loaded.last_successful_targets,
            prefs.last_successful_targets
        );
    }

    #[test]
    fn last_successful_targets_default_when_absent_from_old_json() {
        let legacy: AppPreferences =
            serde_json::from_str(r#"{"soundEnabled":true,"version":1}"#).unwrap();
        assert!(legacy.last_successful_targets.is_empty());
        assert_eq!(legacy.last_target_for("jpg"), None);
    }

    #[test]
    fn last_target_preserves_target_token_as_given() {
        let mut prefs = AppPreferences::default();
        prefs.record_last_target("pdf", "PDFA");
        prefs.record_last_target("pdf", "MERGE_PDF");
        assert_eq!(prefs.last_target_for("pdf"), Some("MERGE_PDF"));

        prefs.record_last_target("wav", " MP3 ");
        assert_eq!(prefs.last_target_for("wav"), Some("MP3"));
    }
}
