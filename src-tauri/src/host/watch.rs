//! Watch folders: a polling service that converts new files appearing in watched folders.
//!
//! Polling (instead of FSEvents) keeps the implementation dependency-free and testable; the
//! folder listing is cheap and the service waits until a file's size and mtime stay unchanged
//! between two consecutive polls before converting, so partially written copies are skipped.

use crate::core::policy::canonical_format_for_ext;
use crate::core::preferences::{AppPreferences, WatchFolderRule};
use crate::engines::bridge;
use crate::engines::convert_files;
use crate::host::commands::record_recent_conversion;
use crate::host::HostState;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tauri::AppHandle;

/// True when `path` should be converted under `rule`: the rule is enabled and complete, the file
/// is a regular non-hidden file inside the watched folder, its extension matches the include list
/// (an empty list means every extension), and it is not already of the target extension.
pub fn matches_rule(rule: &WatchFolderRule, path: &Path) -> bool {
    if !rule.enabled || rule.folder_path.trim().is_empty() || rule.target_extension.trim().is_empty()
    {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ext.is_empty() {
        return false;
    }
    let target = rule.target_extension.to_ascii_lowercase();
    if ext == target {
        return false;
    }
    rule.include_extensions.is_empty()
        || rule
            .include_extensions
            .iter()
            .any(|inc| inc.eq_ignore_ascii_case(&ext))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

fn fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    Some(FileFingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

/// One scan tick across all enabled rules; returns the files whose fingerprint is stable since
/// the previous tick (ready to be converted). Uses `seen` as the cross-tick memory.
/// No filesystem writes happen here — pure bookkeeping given the directory listings.
fn ready_files(
    prefs: &AppPreferences,
    seen: &mut HashMap<PathBuf, FileFingerprint>,
    generated: &[String],
) -> Vec<(PathBuf, String)> {
    let mut ready: Vec<(PathBuf, String)> = Vec::new();
    let mut still_candidates: HashMap<PathBuf, FileFingerprint> = HashMap::new();

    for rule in &prefs.watch_folders {
        if !rule.enabled || rule.folder_path.trim().is_empty() || rule.target_extension.trim().is_empty()
        {
            continue;
        }
        let folder = crate::core::preferences::expand_tilde_path(&rule.folder_path);
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !matches_rule(rule, &path) {
                continue;
            }
            let path_str = path.to_string_lossy().into_owned();
            if generated.iter().any(|g| g == &path_str) {
                continue;
            }
            let Some(fp) = fingerprint(&path) else {
                continue;
            };
            if seen.get(&path) == Some(&fp) {
                ready.push((path.clone(), rule.target_extension.clone()));
            } else {
                still_candidates.insert(path, fp);
            }
        }
    }

    *seen = still_candidates;
    ready
}

/// Starts the watch-folder polling thread. Runs until `HostState::shutting_down` is set.
pub fn start_watch_folders(app: AppHandle, state: Arc<HostState>) {
    std::thread::spawn(move || {
        let mut seen: HashMap<PathBuf, FileFingerprint> = HashMap::new();
        while !state.shutting_down.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(900));
            if state.shutting_down.load(Ordering::Relaxed) {
                return;
            }
            let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
            let generated = state
                .watch_generated
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let ready = ready_files(&prefs, &mut seen, &generated);
            for (path, target_ext) in ready {
                run_watch_conversion(&app, &state, &path, &target_ext);
            }
        }
    });
}

fn run_watch_conversion(app: &AppHandle, state: &Arc<HostState>, path: &Path, target_ext: &str) {
    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let format = canonical_format_for_ext(target_ext);
    let cancel = Arc::new(AtomicBool::new(false));
    let source = path.to_path_buf();
    let outcome = convert_files(
        std::slice::from_ref(&source),
        std::slice::from_ref(&format),
        &prefs,
        &cancel,
        None,
    );
    let results = match outcome {
        Ok(results) => results,
        Err(err) => {
            crate::core::logging::log_event(
                "watchfolder.convert.error",
                Some(json!({ "source": source.display().to_string(), "error": err.to_string() })),
            );
            return;
        }
    };
    let success = results.iter().any(|r| r.error.is_none());
    if success {
        record_recent_conversion(app, state, &results);
        let outputs: Vec<String> = results
            .iter()
            .filter(|r| r.error.is_none())
            .flat_map(|r| r.outputs.iter().cloned())
            .collect();
        if let Ok(mut guard) = state.watch_generated.lock() {
            for out in &outputs {
                guard.push(out.clone());
            }
            if guard.len() > 512 {
                let excess = guard.len() - 512;
                guard.drain(0..excess);
            }
        }
        if let Ok(mut guard) = state.last_outputs.lock() {
            *guard = outputs.clone();
        }
        crate::core::logging::log_event(
            "watchfolder.converted",
            Some(json!({
                "source": source.display().to_string(),
                "format": format,
                "outputs": &outputs,
            })),
        );
        if prefs
            .watch_folders
            .iter()
            .any(|r| r.delete_source_to_trash)
        {
            let src_str = source.to_string_lossy().into_owned();
            if let Ok(val) = bridge::trash_paths(std::slice::from_ref(&src_str)) {
                let trashed = val
                    .get("trashed")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if !trashed.is_empty() {
                    if let Ok(mut guard) = state.last_trashed_originals.lock() {
                        guard.push(json!({ "trashed": trashed, "original": src_str }));
                    }
                }
            }
        }
    } else {
        crate::core::logging::log_event(
            "watchfolder.convert.failed",
            Some(json!({
                "source": source.display().to_string(),
                "errors": results.iter().filter_map(|r| r.error.clone()).collect::<Vec<_>>(),
            })),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn rule_with(path: &Path, target: &str, includes: &[&str]) -> WatchFolderRule {
        WatchFolderRule {
            id: "r1".into(),
            folder_path: path.to_string_lossy().into_owned(),
            enabled: true,
            include_extensions: includes.iter().map(|s| s.to_string()).collect(),
            target_extension: target.to_string(),
            delete_source_to_trash: false,
        }
    }

    #[test]
    fn matches_rule_requires_enabled_and_matching_extension() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("photo.png");
        fs::write(&file, b"x").unwrap();

        let rule = rule_with(dir.path(), "jpg", &["png"]);
        assert!(matches_rule(&rule, &file));

        let mut disabled = rule.clone();
        disabled.enabled = false;
        assert!(!matches_rule(&disabled, &file));

        // Same extension as the target is never reconverted.
        let same_target = rule_with(dir.path(), "png", &[]);
        assert!(!matches_rule(&same_target, &file));

        // Include list filters other extensions out.
        let only_jpg = rule_with(dir.path(), "webp", &["jpg"]);
        assert!(!matches_rule(&only_jpg, &file));

        // Hidden files and directories are skipped.
        let hidden = dir.path().join(".hidden.png");
        fs::write(&hidden, b"x").unwrap();
        assert!(!matches_rule(&rule, &hidden));
        assert!(!matches_rule(&rule, dir.path()));
    }

    #[test]
    fn ready_files_waits_for_a_stable_fingerprint() {
        let dir = tempdir().unwrap();
        let mut prefs = AppPreferences::default();
        prefs.watch_folders.push(rule_with(dir.path(), "jpg", &["png"]));
        let file = dir.path().join("photo.png");
        fs::write(&file, b"first").unwrap();

        let mut seen = HashMap::new();
        // First tick: fingerprint recorded, not ready yet.
        let first = ready_files(&prefs, &mut seen, &[]);
        assert!(first.is_empty());

        // Second tick with the same file: now ready.
        let second = ready_files(&prefs, &mut seen, &[]);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].0, file);
        assert_eq!(second[0].1, "jpg");

        // A file already produced by the watcher is ignored.
        let generated = vec![file.to_string_lossy().into_owned()];
        let _ = ready_files(&prefs, &mut seen, &[]);
        let third = ready_files(&prefs, &mut seen, &generated);
        assert!(third.is_empty());
    }
}
