//! Comic book archives (`.cbz`, a zip of page images) turned into a book: PDF, EPUB or OCR text.

use crate::engines::EngineError;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// `format` is `PDF`, `EPUB` or `TXT`; outputs are written inside `staging_dir`.
pub fn convert(
    _source: &Path,
    format: &str,
    _staging_dir: &Path,
    _cancel: &Arc<AtomicBool>,
    _unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    Err(EngineError::Unsupported(format!("CBZ to {format} is not implemented yet.")))
}
