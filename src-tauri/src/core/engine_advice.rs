//! Which optional engine would add formats to a selection.
//!
//! FLIP 1.0.2 tells the user when a missing engine would unlock formats instead of simply
//! dimming them. This module owns that decision: it is pure (no I/O, no preferences), so the
//! host can call it with the engines it probed and the frontend can show the result once per
//! engine.
//!
//! Only engines the macOS port actually uses are modelled: `pandoc` (the document routes that
//! have no native equivalent), `ffmpeg` (audio/video), `ghostscript` (PDF/A) and `whisper`
//! (offline transcription). OCR goes through Vision and Office documents through AppKit, so
//! `tesseract` and `libreoffice` are deliberately absent.

use crate::core::policy::{AUDIO_ALL_EXTS, DOC_PANDOC_ONLY_EXTS, VIDEO_ALL_EXTS};
use std::collections::BTreeSet;

/// The optional external engines the port can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EngineAvailability {
    pub pandoc: bool,
    pub ffmpeg: bool,
    pub ghostscript: bool,
    pub whisper: bool,
}

/// One "installing this engine would add these formats" suggestion.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineAdvice {
    /// Stable engine id the UI and the preferences use: `pandoc`, `ffmpeg`, `ghostscript`, `whisper`.
    pub engine: String,
    /// Extensions of the current selection this engine would unlock (lowercase, no dot), sorted.
    pub unlocks: Vec<String>,
}

/// The selection's extensions as a normalized set: trimmed, lowercase, no leading dot,
/// deduplicated, empties dropped.
fn normalized_selection(selected_ext: &[String]) -> BTreeSet<String> {
    selected_ext
        .iter()
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect()
}

/// The selected extensions an engine's extension set unlocks, sorted and deduplicated.
fn unlocks_from(selected: &BTreeSet<String>, exts: &[&str]) -> Vec<String> {
    let mut unlocks: Vec<String> = exts
        .iter()
        .filter(|ext| selected.contains(**ext))
        .map(|ext| (*ext).to_string())
        .collect();
    unlocks.sort();
    unlocks.dedup();
    unlocks
}

/// The audio/video family `ffmpeg` converts and `whisper` transcribes offline.
fn media_unlocks(selected: &BTreeSet<String>) -> Vec<String> {
    let mut unlocks: Vec<String> = AUDIO_ALL_EXTS
        .iter()
        .chain(VIDEO_ALL_EXTS.iter())
        .filter(|ext| selected.contains(**ext))
        .map(|ext| (*ext).to_string())
        .collect();
    unlocks.sort();
    unlocks.dedup();
    unlocks
}

fn push_advice(
    advice: &mut Vec<EngineAdvice>,
    engine: &str,
    available: bool,
    unlocks: Vec<String>,
) {
    if !available && !unlocks.is_empty() {
        advice.push(EngineAdvice {
            engine: engine.to_string(),
            unlocks,
        });
    }
}

/// Suggestions for a selection, most useful first (most unlocked formats first, then by id).
///
/// `selected_ext` holds the selection's extensions (lowercase, without the dot, deduplicated is
/// fine but not required — the result is deduplicated).
pub fn advice_for(selected_ext: &[String], available: &EngineAvailability) -> Vec<EngineAdvice> {
    let selected = normalized_selection(selected_ext);
    if selected.is_empty() {
        return Vec::new();
    }

    let mut advice = Vec::new();
    push_advice(
        &mut advice,
        "pandoc",
        available.pandoc,
        unlocks_from(&selected, DOC_PANDOC_ONLY_EXTS),
    );
    let media = media_unlocks(&selected);
    push_advice(&mut advice, "ffmpeg", available.ffmpeg, media.clone());
    // PDF/A is a menu target, not a source format: Ghostscript only "unlocks" a PDF source.
    let ghostscript_unlocks = if selected.contains("pdf") {
        vec!["pdf".to_string()]
    } else {
        Vec::new()
    };
    push_advice(
        &mut advice,
        "ghostscript",
        available.ghostscript,
        ghostscript_unlocks,
    );
    push_advice(&mut advice, "whisper", available.whisper, media);

    advice.sort_by(|a, b| {
        b.unlocks
            .len()
            .cmp(&a.unlocks.len())
            .then_with(|| a.engine.cmp(&b.engine))
    });
    advice
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exts(list: &[&str]) -> Vec<String> {
        list.iter().map(|e| e.to_string()).collect()
    }

    fn expected(engine: &str, unlocks: &[&str]) -> EngineAdvice {
        EngineAdvice {
            engine: engine.to_string(),
            unlocks: exts(unlocks),
        }
    }

    fn all_available() -> EngineAvailability {
        EngineAvailability {
            pandoc: true,
            ffmpeg: true,
            ghostscript: true,
            whisper: true,
        }
    }

    #[test]
    fn mixed_selection_missing_pandoc_and_ffmpeg_ordered_by_unlocks_then_id() {
        // tex/typ need pandoc, mkv/mp3/mp4 are the ffmpeg/whisper media family, pdf needs
        // ghostscript, png is native and unlocks nothing. All engines are missing.
        let selected = exts(&["tex", "typ", "mkv", "mp3", "mp4", "pdf", "png"]);
        let advice = advice_for(&selected, &EngineAvailability::default());
        assert_eq!(
            advice,
            vec![
                expected("ffmpeg", &["mkv", "mp3", "mp4"]),
                expected("whisper", &["mkv", "mp3", "mp4"]),
                expected("pandoc", &["tex", "typ"]),
                expected("ghostscript", &["pdf"]),
            ]
        );
    }

    #[test]
    fn available_engines_are_excluded() {
        let selected = exts(&["tex", "mkv", "pdf"]);
        // Everything installed: nothing to suggest.
        assert!(advice_for(&selected, &all_available()).is_empty());

        // Only ffmpeg installed: no ffmpeg advice, the other missing engines still appear,
        // ordered by unlocks (1 each) then engine id.
        let available = EngineAvailability {
            ffmpeg: true,
            ..Default::default()
        };
        assert_eq!(
            advice_for(&selected, &available),
            vec![
                expected("ghostscript", &["pdf"]),
                expected("pandoc", &["tex"]),
                expected("whisper", &["mkv"]),
            ]
        );
    }

    #[test]
    fn unknown_extensions_unlock_nothing() {
        let selected = exts(&["xyz", "png", ""]);
        assert!(advice_for(&selected, &EngineAvailability::default()).is_empty());
    }

    #[test]
    fn duplicates_and_spelling_variants_are_deduplicated() {
        let selected = exts(&[".TEX", "tex", " Tex ", "MKV", "mkv"]);
        assert_eq!(
            advice_for(&selected, &EngineAvailability::default()),
            vec![
                expected("ffmpeg", &["mkv"]),
                expected("pandoc", &["tex"]),
                expected("whisper", &["mkv"])
            ]
        );
    }

    #[test]
    fn pdf_source_unlocks_ghostscript_only_when_missing() {
        let selected = exts(&["pdf"]);
        assert_eq!(
            advice_for(&selected, &EngineAvailability::default()),
            vec![expected("ghostscript", &["pdf"])]
        );
        let available = EngineAvailability {
            ghostscript: true,
            ..Default::default()
        };
        assert!(advice_for(&selected, &available).is_empty());
    }

    #[test]
    fn empty_selection_yields_no_advice() {
        assert!(advice_for(&[], &EngineAvailability::default()).is_empty());
        assert!(advice_for(&exts(&["", " . "]), &EngineAvailability::default()).is_empty());
    }
}
