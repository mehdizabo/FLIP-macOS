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

/// The optional external engines the port can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EngineAvailability {
    pub pandoc: bool,
    pub ffmpeg: bool,
    pub ghostscript: bool,
    pub whisper: bool,
}

/// One "installing this engine would add these formats" suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineAdvice {
    /// Stable engine id the UI and the preferences use: `pandoc`, `ffmpeg`, `ghostscript`, `whisper`.
    pub engine: &'static str,
    /// Extensions of the current selection this engine would unlock (lowercase, no dot), sorted.
    pub unlocks: Vec<String>,
}

/// Suggestions for a selection, most useful first (most unlocked formats first, then by id).
///
/// `selected_ext` holds the selection's extensions (lowercase, without the dot, deduplicated is
/// fine but not required — the result is deduplicated).
pub fn advice_for(selected_ext: &[String], available: &EngineAvailability) -> Vec<EngineAdvice> {
    let _ = (selected_ext, available);
    Vec::new()
}