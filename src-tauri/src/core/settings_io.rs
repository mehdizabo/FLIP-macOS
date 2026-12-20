use crate::core::preferences::AppPreferences;
use serde_json::{json, Value};

pub const SETTINGS_FORMAT: u32 = 1;
const MAX_IMPORT_SIZE: usize = 1024 * 1024; // 1 MiB

#[derive(Debug, Clone)]
pub enum SettingsIoError {
    FileTooLarge,
    InvalidJson(String),
    WrongApp,
    WrongFormat,
    MissingPreferences,
    SerializationError(String),
}

impl std::fmt::Display for SettingsIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsIoError::FileTooLarge => write!(f, "Settings file exceeds 1 MiB limit"),
            SettingsIoError::InvalidJson(msg) => write!(f, "Invalid JSON: {}", msg),
            SettingsIoError::WrongApp => write!(f, "Export is not from FLIP application"),
            SettingsIoError::WrongFormat => write!(f, "Export format version is not supported"),
            SettingsIoError::MissingPreferences => write!(f, "Export missing 'preferences' field"),
            SettingsIoError::SerializationError(msg) => write!(f, "Serialization failed: {}", msg),
        }
    }
}

impl std::error::Error for SettingsIoError {}

/// Export preferences as indented JSON within a standard envelope.
pub fn export_settings(prefs: &AppPreferences) -> Result<String, SettingsIoError> {
    let envelope = json!({
        "app": "flip",
        "format": SETTINGS_FORMAT,
        "preferences": prefs
    });

    serde_json::to_string_pretty(&envelope)
        .map_err(|e| SettingsIoError::SerializationError(e.to_string()))
}

/// Import settings with validation and merge rules.
/// Keeps machine-specific paths, disables imported watch folders, deduplicates engine advice.
pub fn import_settings(
    raw: &str,
    current: &AppPreferences,
) -> Result<AppPreferences, SettingsIoError> {
    // Size check
    if raw.len() > MAX_IMPORT_SIZE {
        return Err(SettingsIoError::FileTooLarge);
    }

    // Parse JSON
    let envelope: Value =
        serde_json::from_str(raw).map_err(|e| SettingsIoError::InvalidJson(e.to_string()))?;

    // Validate app field
    if envelope
        .get("app")
        .and_then(|v| v.as_str())
        .map(|s| s != "flip")
        .unwrap_or(true)
    {
        return Err(SettingsIoError::WrongApp);
    }

    // Validate format field
    if envelope
        .get("format")
        .and_then(|v| v.as_u64())
        .map(|n| n != SETTINGS_FORMAT as u64)
        .unwrap_or(true)
    {
        return Err(SettingsIoError::WrongFormat);
    }

    // Extract preferences field
    let prefs_value = envelope
        .get("preferences")
        .ok_or(SettingsIoError::MissingPreferences)?;

    // Deserialize imported preferences
    let mut imported: AppPreferences = serde_json::from_value(prefs_value.clone())
        .map_err(|e| SettingsIoError::InvalidJson(e.to_string()))?;

    // Apply merge rules:

    // 1. Keep machine-specific paths from current
    imported.ffmpeg_path = current.ffmpeg_path.clone();
    imported.pandoc_path = current.pandoc_path.clone();

    // 2. Keep recent conversions from current
    imported.recent_conversions = current.recent_conversions.clone();

    // 3. Keep last_successful_targets from current
    imported.last_successful_targets = current.last_successful_targets.clone();

    // 4. Disable all imported watch folders
    for rule in &mut imported.watch_folders {
        rule.enabled = false;
    }

    // 5. Keep version from current
    imported.version = current.version;

    // 6. Normalize and deduplicate dismissed_engine_advice
    let advice_set: std::collections::HashSet<String> = imported
        .dismissed_engine_advice
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    imported.dismissed_engine_advice = advice_set.into_iter().collect();
    imported.dismissed_engine_advice.sort();

    Ok(imported)
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use crate::core::preferences::RecentConversion;

    #[test]
    fn export_produces_valid_envelope() {
        let prefs = AppPreferences::default();
        let json_str = export_settings(&prefs).unwrap();
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["app"], "flip");
        assert_eq!(parsed["format"], SETTINGS_FORMAT);
        assert!(parsed["preferences"].is_object());
    }

    #[test]
    fn export_import_roundtrip() {
        let original = AppPreferences {
            sound_enabled: false,
            notifications_enabled: false,
            image_quality: 75,
            ..AppPreferences::default()
        };

        let exported = export_settings(&original).unwrap();
        let reimported = import_settings(&exported, &AppPreferences::default()).unwrap();

        assert!(!reimported.sound_enabled);
        assert!(!reimported.notifications_enabled);
        assert_eq!(reimported.image_quality, 75);
    }

    #[test]
    fn import_keeps_current_ffmpeg_path() {
        let mut current = AppPreferences::default();
        current.ffmpeg_path = Some("/usr/local/bin/ffmpeg".to_string());

        let mut imported = AppPreferences::default();
        imported.ffmpeg_path = Some("/different/path/ffmpeg".to_string());

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &current).unwrap();

        assert_eq!(
            result.ffmpeg_path,
            Some("/usr/local/bin/ffmpeg".to_string())
        );
    }

    #[test]
    fn import_keeps_current_pandoc_path() {
        let mut current = AppPreferences::default();
        current.pandoc_path = Some("/opt/pandoc".to_string());

        let mut imported = AppPreferences::default();
        imported.pandoc_path = Some("/imported/pandoc".to_string());

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &current).unwrap();

        assert_eq!(result.pandoc_path, Some("/opt/pandoc".to_string()));
    }

    #[test]
    fn import_keeps_current_recent_conversions() {
        let mut current = AppPreferences::default();
        current.recent_conversions = vec![RecentConversion {
            source_name: "file.pdf".to_string(),
            target_format: "PNG".to_string(),
            output_path: "/out/file.png".to_string(),
            timestamp_utc: "2026-01-01T00:00:00Z".to_string(),
        }];

        let mut imported = AppPreferences::default();
        imported.recent_conversions = vec![RecentConversion {
            source_name: "other.jpg".to_string(),
            target_format: "WEBP".to_string(),
            output_path: "/out/other.webp".to_string(),
            timestamp_utc: "2026-01-02T00:00:00Z".to_string(),
        }];

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &current).unwrap();

        assert_eq!(result.recent_conversions.len(), 1);
        assert_eq!(result.recent_conversions[0].source_name, "file.pdf");
    }

    #[test]
    fn import_keeps_current_last_successful_targets() {
        let mut current = AppPreferences::default();
        current
            .last_successful_targets
            .insert("jpg".to_string(), "JPEG".to_string());

        let mut imported = AppPreferences::default();
        imported
            .last_successful_targets
            .insert("pdf".to_string(), "PDFA".to_string());

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &current).unwrap();

        assert_eq!(
            result
                .last_successful_targets
                .get("jpg")
                .map(|s| s.as_str()),
            Some("JPEG")
        );
        assert!(!result.last_successful_targets.contains_key("pdf"));
    }

    #[test]
    fn import_disables_imported_watch_folders() {
        let current = AppPreferences::default();

        let mut imported = AppPreferences::default();
        imported.watch_folders = vec![crate::core::preferences::WatchFolderRule {
            id: "rule1".to_string(),
            folder_path: "/imported/folder".to_string(),
            enabled: true,
            include_extensions: vec!["jpg".to_string()],
            target_extension: "png".to_string(),
            delete_source_to_trash: false,
        }];

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &current).unwrap();

        assert_eq!(result.watch_folders.len(), 1);
        assert!(!result.watch_folders[0].enabled);
    }

    #[test]
    fn import_keeps_current_version() {
        let mut current = AppPreferences::default();
        current.version = 42;

        let mut imported = AppPreferences::default();
        imported.version = 1;

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &current).unwrap();

        assert_eq!(result.version, 42);
    }

    #[test]
    fn import_error_file_too_large() {
        let huge = "x".repeat(MAX_IMPORT_SIZE + 1);
        let err = import_settings(&huge, &AppPreferences::default());
        assert!(matches!(err, Err(SettingsIoError::FileTooLarge)));
    }

    #[test]
    fn import_error_invalid_json() {
        let err = import_settings("{not valid}", &AppPreferences::default());
        assert!(matches!(err, Err(SettingsIoError::InvalidJson(_))));
    }

    #[test]
    fn import_error_wrong_app() {
        let json_str = r#"{"app":"other","format":1,"preferences":{}}"#;
        let err = import_settings(json_str, &AppPreferences::default());
        assert!(matches!(err, Err(SettingsIoError::WrongApp)));
    }

    #[test]
    fn import_error_wrong_format() {
        let json_str = r#"{"app":"flip","format":99,"preferences":{}}"#;
        let err = import_settings(json_str, &AppPreferences::default());
        assert!(matches!(err, Err(SettingsIoError::WrongFormat)));
    }

    #[test]
    fn import_error_missing_preferences() {
        let json_str = r#"{"app":"flip","format":1}"#;
        let err = import_settings(json_str, &AppPreferences::default());
        assert!(matches!(err, Err(SettingsIoError::MissingPreferences)));
    }

    #[test]
    fn import_normalizes_dismissed_engine_advice() {
        let mut imported = AppPreferences::default();
        imported.dismissed_engine_advice = vec![
            "FFmpeg".to_string(),
            "ffmpeg".to_string(),
            "  Pandoc  ".to_string(),
            "pandoc".to_string(),
        ];

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &AppPreferences::default()).unwrap();

        assert_eq!(result.dismissed_engine_advice.len(), 2);
        assert!(result
            .dismissed_engine_advice
            .contains(&"ffmpeg".to_string()));
        assert!(result
            .dismissed_engine_advice
            .contains(&"pandoc".to_string()));
    }

    #[test]
    fn import_filters_empty_engine_advice_strings() {
        let mut imported = AppPreferences::default();
        imported.dismissed_engine_advice = vec![
            "ffmpeg".to_string(),
            "   ".to_string(),
            "".to_string(),
            "pandoc".to_string(),
        ];

        let exported = export_settings(&imported).unwrap();
        let result = import_settings(&exported, &AppPreferences::default()).unwrap();

        assert_eq!(result.dismissed_engine_advice.len(), 2);
    }
}
