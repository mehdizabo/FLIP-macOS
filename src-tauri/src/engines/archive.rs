use crate::core::naming::{clamp_filename_bytes, MAX_FILENAME_BYTES};
use crate::core::policy::{
    PolicyError, MAX_BATCH_FILES, MAX_CONTAINER_ENTRIES, MAX_CONTAINER_EXPANDED_BYTES,
};
use crate::engines::EngineError;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use sevenz_rust::{Password, SevenZReader};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const ZIP_COPY_CHUNK_BYTES: usize = 64 * 1024;
const ZIP64_THRESHOLD_BYTES: u64 = 3_500_000_000;

const S_IFMT: u32 = 0o170000;
const S_IFLNK: u32 = 0o120000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;

const CANCEL_IO_SENTINEL: &str = "flip:operation:cancelled";

pub fn unique_zip_entry_name(source: &Path, used_lower: &mut HashSet<String>) -> String {
    let raw_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\'))
        .unwrap_or("file");

    if used_lower.insert(raw_name.to_ascii_lowercase()) {
        return raw_name.to_string();
    }

    let (stem, dot_ext) = match raw_name.rfind('.') {
        Some(idx) if idx > 0 => (&raw_name[..idx], &raw_name[idx..]),
        _ => (raw_name, ""),
    };

    for counter in 2..=crate::core::naming::MAX_COLLISION_ATTEMPTS {
        let candidate = clamp_filename_bytes(
            stem,
            &format!(" ({counter})"),
            dot_ext,
            MAX_FILENAME_BYTES,
        );
        if used_lower.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }

    format!("{raw_name}_{}", used_lower.len() + 1)
}

/// Validates the source selection shared by every archive writer (ZIP, TAR, TGZ, GZ):
/// non-empty bounded batch, no symlinks, no directories, regular readable files only.
fn validate_archive_sources(sources: &[PathBuf]) -> Result<u64, EngineError> {
    if sources.is_empty() || sources.len() > MAX_BATCH_FILES {
        return Err(PolicyError::InvalidBatchCount.into());
    }

    let mut total_input_bytes: u64 = 0;
    for src in sources {
        let meta = fs::symlink_metadata(src)
            .map_err(|_| PolicyError::MissingFile(src.display().to_string()))?;
        if meta.file_type().is_symlink() {
            return Err(PolicyError::SymlinkRefused(src.display().to_string()).into());
        }
        if meta.is_dir() {
            return Err(PolicyError::DirectoryNotAllowed(src.display().to_string()).into());
        }
        if !meta.is_file() {
            return Err(PolicyError::InvalidPath(src.display().to_string()).into());
        }
        total_input_bytes = total_input_bytes.saturating_add(meta.len());
    }
    Ok(total_input_bytes)
}

/// Wraps a reader so copy loops stop promptly when the job is cancelled.
struct CancelReader<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
}

impl<'a, R: Read> CancelReader<'a, R> {
    fn new(inner: R, cancel: &'a AtomicBool) -> Self {
        Self { inner, cancel }
    }
}

impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, CANCEL_IO_SENTINEL));
        }
        self.inner.read(buf)
    }
}

fn is_cancel_io(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Interrupted && err.to_string().contains(CANCEL_IO_SENTINEL)
}

pub fn zip_files(
    sources: &[PathBuf],
    output_zip: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    let total_input_bytes = validate_archive_sources(sources)?;

    let use_zip64 = total_input_bytes >= ZIP64_THRESHOLD_BYTES;
    let out_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output_zip)?;
    let mut writer = ZipWriter::new(out_file);
    let mut used_lower: HashSet<String> = HashSet::with_capacity(sources.len());
    let mut buf = vec![0u8; ZIP_COPY_CHUNK_BYTES];

    for src in sources {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let meta = fs::symlink_metadata(src)?;
        let mode = meta.permissions().mode();
        let safe_mode = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
        let entry_name = unique_zip_entry_name(src, &mut used_lower);

        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(safe_mode)
            .large_file(use_zip64);

        writer
            .start_file(&entry_name, opts)
            .map_err(|e| EngineError::ConversionFailed(format!("Failed to add `{entry_name}` to zip: {e}")))?;

        let mut in_f = File::open(src)?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            let n = in_f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
    }

    let finished = writer
        .finish()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to finalize zip archive: {e}")))?;
    finished.sync_all()?;
    Ok(())
}

fn write_tar_entries<W: Write>(
    sources: &[PathBuf],
    writer: W,
    cancel: &Arc<AtomicBool>,
) -> Result<W, EngineError> {
    let mut builder = tar::Builder::new(writer);
    let mut used_lower: HashSet<String> = HashSet::with_capacity(sources.len());

    for src in sources {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let meta = fs::symlink_metadata(src)?;
        let mode = meta.permissions().mode();
        let safe_mode = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
        let entry_name = unique_zip_entry_name(src, &mut used_lower);
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(meta.len());
        header.set_mode(safe_mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(mtime);

        let reader = CancelReader::new(File::open(src)?, cancel);
        builder
            .append_data(&mut header, &entry_name, reader)
            .map_err(|e| {
                if is_cancel_io(&e) {
                    EngineError::Cancelled
                } else {
                    EngineError::ConversionFailed(format!(
                        "Failed to add `{entry_name}` to tar archive: {e}"
                    ))
                }
            })?;
    }

    builder.into_inner().map_err(EngineError::Io)
}

/// Writes a plain (uncompressed) TAR archive from one or more files.
pub fn tar_files(
    sources: &[PathBuf],
    output_tar: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    validate_archive_sources(sources)?;
    let out_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output_tar)?;
    let finished = write_tar_entries(sources, out_file, cancel)?;
    finished.sync_all()?;
    Ok(())
}

/// Writes a gzip-compressed TAR (`.tgz`) archive from one or more files.
pub fn tgz_files(
    sources: &[PathBuf],
    output_tgz: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    validate_archive_sources(sources)?;
    let out_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output_tgz)?;
    let encoder = GzEncoder::new(out_file, Compression::default());
    let finished = write_tar_entries(sources, encoder, cancel)?;
    let file = finished
        .finish()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to finalize tgz archive: {e}")))?;
    file.sync_all()?;
    Ok(())
}

/// Compresses a single file into a `.gz` stream. GZ is not a multi-file container:
/// selections with more than one file are refused before any output is created.
pub fn gz_file(
    sources: &[PathBuf],
    output_gz: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    if sources.is_empty() || sources.len() > MAX_BATCH_FILES {
        return Err(PolicyError::InvalidBatchCount.into());
    }
    if sources.len() != 1 {
        return Err(EngineError::Unsupported(
            "GZ compresses a single file only: select exactly one file (use TAR or TGZ for multiple files)."
                .to_string(),
        ));
    }
    validate_archive_sources(sources)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    let src = &sources[0];
    let out_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output_gz)?;
    let mut encoder = GzEncoder::new(out_file, Compression::default());
    let mut reader = CancelReader::new(File::open(src)?, cancel);
    io::copy(&mut reader, &mut encoder).map_err(|e| {
        if is_cancel_io(&e) {
            EngineError::Cancelled
        } else {
            EngineError::Io(e)
        }
    })?;
    let file = encoder
        .finish()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to finalize gz stream: {e}")))?;
    file.sync_all()?;
    Ok(())
}

fn validate_safe_zip_relative_path(raw: &str) -> Result<PathBuf, PolicyError> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(PolicyError::InvalidContainer(format!(
            "Unsafe path inside zip archive: `{raw}`"
        )));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => {
                if seg.is_empty() {
                    return Err(PolicyError::InvalidContainer(format!(
                        "Empty path segment inside zip archive: `{raw}`"
                    )));
                }
                out.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PolicyError::InvalidContainer(format!(
                    "Zip-slip path traversal rejected: `{raw}`"
                )));
            }
        }
    }
    Ok(out)
}

/// Shared entry-name guard for TAR/TGZ/GZ/7Z/RAR: rejects absolute paths, backslashes,
/// NUL bytes and any `..` component so extraction can never escape the destination folder.
fn validate_safe_archive_relative_path(raw: &str, label: &str) -> Result<PathBuf, PolicyError> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(PolicyError::InvalidContainer(format!(
            "Unsafe path inside {label}: `{raw}`"
        )));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => {
                if seg.is_empty() {
                    return Err(PolicyError::InvalidContainer(format!(
                        "Empty path segment inside {label}: `{raw}`"
                    )));
                }
                out.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PolicyError::InvalidContainer(format!(
                    "Path traversal rejected inside {label}: `{raw}`"
                )));
            }
        }
    }
    Ok(out)
}

#[derive(Default)]
struct ExtractionBudget {
    declared: u64,
    actual: u64,
}

impl ExtractionBudget {
    fn new() -> Self {
        Self::default()
    }

    fn add_declared(&mut self, size: u64) -> Result<(), PolicyError> {
        self.declared = self
            .declared
            .checked_add(size)
            .ok_or(PolicyError::ContainerBombDetected)?;
        if self.declared > MAX_CONTAINER_EXPANDED_BYTES {
            return Err(PolicyError::ContainerBombDetected);
        }
        Ok(())
    }

    fn add_actual(&mut self, n: u64) -> Result<(), PolicyError> {
        self.actual = self
            .actual
            .checked_add(n)
            .ok_or(PolicyError::ContainerBombDetected)?;
        if self.actual > MAX_CONTAINER_EXPANDED_BYTES {
            return Err(PolicyError::ContainerBombDetected);
        }
        Ok(())
    }

    fn remaining(&self) -> u64 {
        MAX_CONTAINER_EXPANDED_BYTES.saturating_sub(self.actual)
    }
}

fn create_extraction_file(
    dest: &Path,
    raw_name: &str,
    label: &str,
) -> Result<File, EngineError> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dest)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                EngineError::Policy(PolicyError::InvalidContainer(format!(
                    "Duplicate entry path in {label}: `{raw_name}`"
                )))
            } else {
                EngineError::Io(e)
            }
        })
}

pub fn unzip_archive(
    zip_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    fs::create_dir(extract_dir)?;

    let file = File::open(zip_path).map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;

    if archive.is_empty() {
        return Err(PolicyError::InvalidContainer("Zip archive contains no entries.".into()).into());
    }
    if archive.len() > MAX_CONTAINER_ENTRIES {
        return Err(PolicyError::ContainerTooManyEntries.into());
    }

    let mut declared_total: u64 = 0;
    let mut actual_total: u64 = 0;

    for i in 0..archive.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }

        let mut entry = archive
            .by_index(i)
            .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;

        if entry.is_symlink() {
            return Err(PolicyError::InvalidContainer(format!(
                "Refusing symlink entry inside archive: `{}`",
                entry.name()
            ))
            .into());
        }
        if let Some(mode) = entry.unix_mode() {
            let ftype = mode & S_IFMT;
            if ftype == S_IFLNK || (ftype != 0 && ftype != S_IFREG && ftype != S_IFDIR) {
                return Err(PolicyError::InvalidContainer(format!(
                    "Refusing unsafe entry mode inside archive: `{}`",
                    entry.name()
                ))
                .into());
            }
        }

        let raw_name = entry.name().to_string();
        if entry.enclosed_name().is_none() {
            return Err(PolicyError::InvalidContainer(format!(
                "Zip-slip traversal rejected: `{raw_name}`"
            ))
            .into());
        }
        let rel = validate_safe_zip_relative_path(&raw_name)?;

        declared_total = declared_total
            .checked_add(entry.size())
            .ok_or(PolicyError::ContainerBombDetected)?;
        if declared_total > MAX_CONTAINER_EXPANDED_BYTES {
            return Err(PolicyError::ContainerBombDetected.into());
        }

        if rel.as_os_str().is_empty() {
            if entry.is_dir() {
                continue;
            }
            return Err(PolicyError::InvalidContainer(format!(
                "Empty file entry path inside zip archive: `{raw_name}`"
            ))
            .into());
        }

        let dest = extract_dir.join(&rel);
        let is_dir_entry = entry.is_dir()
            || raw_name.ends_with('/')
            || entry.unix_mode().is_some_and(|m| (m & S_IFMT) == S_IFDIR);
        if is_dir_entry {
            fs::create_dir_all(&dest)?;
            continue;
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut out_f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&dest)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    EngineError::Policy(PolicyError::InvalidContainer(format!(
                        "Duplicate entry path in zip archive: `{raw_name}`"
                    )))
                } else {
                    EngineError::Io(e)
                }
            })?;

        let remaining = MAX_CONTAINER_EXPANDED_BYTES.saturating_sub(actual_total);
        let mut limited = (&mut entry).take(remaining + 1);
        let copied = io::copy(&mut limited, &mut out_f)
            .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;

        actual_total = actual_total
            .checked_add(copied)
            .ok_or(PolicyError::ContainerBombDetected)?;
        if actual_total > MAX_CONTAINER_EXPANDED_BYTES {
            return Err(PolicyError::ContainerBombDetected.into());
        }

        if let Some(mode) = entry.unix_mode() {
            if (mode & 0o111) != 0 {
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
            }
        }
    }

    Ok(extract_dir.to_path_buf())
}

fn extract_tar_reader<R: Read>(
    reader: R,
    extract_dir: &Path,
    label: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);

    let entries = archive
        .entries()
        .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    let mut budget = ExtractionBudget::new();
    let mut entry_count = 0usize;

    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let mut entry = entry.map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
        entry_count += 1;
        if entry_count > MAX_CONTAINER_ENTRIES {
            return Err(PolicyError::ContainerTooManyEntries.into());
        }

        let entry_type = entry.header().entry_type();
        let raw_bytes = entry.path_bytes();
        let raw_name = std::str::from_utf8(&raw_bytes)
            .map_err(|_| {
                PolicyError::InvalidContainer(format!("Non-UTF-8 entry path inside {label}"))
            })?
            .to_string();

        // Only regular files and directories are allowed: links and special files are refused.
        if !entry_type.is_file() && !entry_type.is_dir() {
            return Err(PolicyError::InvalidContainer(format!(
                "Refusing unsafe entry type inside {label}: `{raw_name}`"
            ))
            .into());
        }

        let rel = validate_safe_archive_relative_path(&raw_name, label)?;
        budget.add_declared(entry.size())?;

        let is_dir_entry = entry_type.is_dir() || raw_name.ends_with('/');
        if rel.as_os_str().is_empty() {
            if is_dir_entry {
                continue;
            }
            return Err(PolicyError::InvalidContainer(format!(
                "Empty file entry path inside {label}: `{raw_name}`"
            ))
            .into());
        }

        let dest = extract_dir.join(&rel);
        if is_dir_entry {
            fs::create_dir_all(&dest)?;
            continue;
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut out_f = create_extraction_file(&dest, &raw_name, label)?;
        let remaining = budget.remaining();
        let mut limited = (&mut entry).take(remaining + 1);
        let copied = io::copy(&mut limited, &mut out_f)
            .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
        budget.add_actual(copied)?;

        if let Ok(mode) = entry.header().mode() {
            if (mode & 0o111) != 0 {
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
            }
        }
    }

    if entry_count == 0 {
        return Err(PolicyError::InvalidContainer(format!("{label} contains no entries.")).into());
    }
    Ok(())
}

/// Extracts a plain TAR archive into `extract_dir` (created fresh, never overwritten).
pub fn untar_archive(
    tar_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    fs::create_dir(extract_dir)?;
    let file = File::open(tar_path).map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    extract_tar_reader(file, extract_dir, "tar archive", cancel)?;
    Ok(extract_dir.to_path_buf())
}

/// Extracts a gzip-compressed TAR (`.tgz`/`.tar.gz`) into `extract_dir`.
pub fn untgz_archive(
    tgz_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    fs::create_dir(extract_dir)?;
    let file = File::open(tgz_path).map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    let decoder = GzDecoder::new(file);
    extract_tar_reader(decoder, extract_dir, "tgz archive", cancel)?;
    Ok(extract_dir.to_path_buf())
}

fn gz_entry_name(gz_path: &Path) -> String {
    let raw = gz_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("extracted");
    let lower = raw.to_ascii_lowercase();
    let stripped = if lower.ends_with(".gz") && raw.len() > 3 {
        &raw[..raw.len() - 3]
    } else if lower.ends_with(".gzip") && raw.len() > 5 {
        &raw[..raw.len() - 5]
    } else {
        raw
    };
    let trimmed = stripped.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "extracted".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Decompresses a single-file `.gz` stream into `extract_dir`, naming the file after the
/// archive without its `.gz` suffix (e.g. `notes.txt.gz` -> `notes.txt`).
pub fn gunzip_archive(
    gz_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    fs::create_dir(extract_dir)?;
    let file = File::open(gz_path).map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    let decoder = GzDecoder::new(file);

    let raw_name = gz_entry_name(gz_path);
    let rel = validate_safe_archive_relative_path(&raw_name, "gzip stream")?;
    if rel.as_os_str().is_empty() {
        return Err(PolicyError::InvalidContainer(format!(
            "Empty file entry path inside gzip stream: `{raw_name}`"
        ))
        .into());
    }

    let dest = extract_dir.join(&rel);
    let mut out_f = create_extraction_file(&dest, &raw_name, "gzip stream")?;
    let mut limited = decoder.take(MAX_CONTAINER_EXPANDED_BYTES + 1);
    let copied = io::copy(&mut limited, &mut out_f)
        .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    if copied > MAX_CONTAINER_EXPANDED_BYTES {
        return Err(PolicyError::ContainerBombDetected.into());
    }
    Ok(extract_dir.to_path_buf())
}

/// Extracts a `.7z` archive using the read-only `sevenz-rust` decoder, with the same guards
/// as UNZIP: validated relative paths, no links, 4096 entries, 256 MiB expanded, no overwrite.
pub fn unsevenz_archive(
    sevenz_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    fs::create_dir(extract_dir)?;

    let mut reader = SevenZReader::open(sevenz_path, Password::empty())
        .map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;
    let mut budget = ExtractionBudget::new();
    let mut entry_count = 0usize;
    let mut failure: Option<EngineError> = None;

    let outcome = reader.for_each_entries(|entry, stream| {
        if cancel.load(Ordering::Relaxed) {
            failure = Some(EngineError::Cancelled);
            return Ok(false);
        }
        entry_count += 1;
        if entry_count > MAX_CONTAINER_ENTRIES {
            failure = Some(PolicyError::ContainerTooManyEntries.into());
            return Ok(false);
        }

        let raw_name = entry.name().to_string();
        let attrs = entry.windows_attributes();
        let unix_mode = (attrs >> 16) & 0xFFFF;
        let reparse_point = (attrs & 0x400) != 0;
        if entry.is_anti_item()
            || reparse_point
            || (unix_mode & S_IFMT) == S_IFLNK
        {
            failure = Some(
                PolicyError::InvalidContainer(format!(
                    "Refusing unsafe entry inside 7z archive: `{raw_name}`"
                ))
                .into(),
            );
            return Ok(false);
        }

        let rel = match validate_safe_archive_relative_path(&raw_name, "7z archive") {
            Ok(rel) => rel,
            Err(e) => {
                failure = Some(EngineError::Policy(e));
                return Ok(false);
            }
        };
        if let Err(e) = budget.add_declared(entry.size()) {
            failure = Some(e.into());
            return Ok(false);
        }

        let is_dir_entry = entry.is_directory() || raw_name.ends_with('/');
        if rel.as_os_str().is_empty() {
            if is_dir_entry {
                return Ok(true);
            }
            failure = Some(
                PolicyError::InvalidContainer(format!(
                    "Empty file entry path inside 7z archive: `{raw_name}`"
                ))
                .into(),
            );
            return Ok(false);
        }

        let dest = extract_dir.join(&rel);
        if is_dir_entry {
            if let Err(e) = fs::create_dir_all(&dest) {
                failure = Some(EngineError::Io(e));
                return Ok(false);
            }
            return Ok(true);
        }

        if let Some(parent) = dest.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                failure = Some(EngineError::Io(e));
                return Ok(false);
            }
        }
        let mut out_f = match create_extraction_file(&dest, &raw_name, "7z archive") {
            Ok(f) => f,
            Err(e) => {
                failure = Some(e);
                return Ok(false);
            }
        };

        let remaining = budget.remaining();
        let mut limited = stream.take(remaining + 1);
        let copied = match io::copy(&mut limited, &mut out_f) {
            Ok(n) => n,
            Err(e) => {
                failure = Some(PolicyError::InvalidContainer(e.to_string()).into());
                return Ok(false);
            }
        };
        if let Err(e) = budget.add_actual(copied) {
            failure = Some(e.into());
            return Ok(false);
        }

        if (unix_mode & 0o111) != 0 {
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
        }
        Ok(true)
    });

    if let Some(err) = failure {
        return Err(err);
    }
    outcome.map_err(|e| PolicyError::InvalidContainer(e.to_string()))?;

    if entry_count == 0 {
        return Err(PolicyError::InvalidContainer("7z archive contains no entries.".into()).into());
    }
    Ok(extract_dir.to_path_buf())
}

fn find_system_binary(names: &[&str]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_var));
    }
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        dirs.push(PathBuf::from(extra));
    }
    for name in names {
        for dir in &dirs {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn verify_extracted_tree(root: &Path, label: &str) -> Result<(), EngineError> {
    let mut stack = vec![root.to_path_buf()];
    let mut entries = 0usize;
    let mut total: u64 = 0;

    while let Some(dir) = stack.pop() {
        for item in fs::read_dir(&dir)? {
            let item = item?;
            let path = item.path();
            entries += 1;
            if entries > MAX_CONTAINER_ENTRIES {
                return Err(PolicyError::ContainerTooManyEntries.into());
            }
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(PolicyError::InvalidContainer(format!(
                    "Refusing symlink entry inside {label}: `{}`",
                    path.display()
                ))
                .into());
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                total = total
                    .checked_add(meta.len())
                    .ok_or(PolicyError::ContainerBombDetected)?;
                if total > MAX_CONTAINER_EXPANDED_BYTES {
                    return Err(PolicyError::ContainerBombDetected.into());
                }
            } else {
                return Err(PolicyError::InvalidContainer(format!(
                    "Refusing unsafe entry inside {label}: `{}`",
                    path.display()
                ))
                .into());
            }
        }
    }
    Ok(())
}

fn extract_with_unrar(
    bin: &Path,
    rar_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    let listing = Command::new(bin)
        .arg("lb")
        .arg("-p-")
        .arg("--")
        .arg(rar_path)
        .output()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to run unrar: {e}")))?;
    if !listing.status.success() {
        return Err(PolicyError::InvalidContainer(format!(
            "unrar failed to list `{}`: {}",
            rar_path.display(),
            String::from_utf8_lossy(&listing.stderr).trim()
        ))
        .into());
    }
    let text = String::from_utf8_lossy(&listing.stdout);
    let mut count = 0usize;
    for line in text.lines() {
        let raw = line.trim_end_matches('\r');
        if raw.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_CONTAINER_ENTRIES {
            return Err(PolicyError::ContainerTooManyEntries.into());
        }
        validate_safe_archive_relative_path(raw, "rar archive")?;
    }
    if count == 0 {
        return Err(PolicyError::InvalidContainer("RAR archive contains no entries.".into()).into());
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }

    let dest_arg = format!("{}/", extract_dir.to_string_lossy());
    let status = Command::new(bin)
        .arg("x")
        .arg("-o-")
        .arg("-p-")
        .arg("-inul")
        .arg("--")
        .arg(rar_path)
        .arg(&dest_arg)
        .status()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to run unrar: {e}")))?;
    if !status.success() {
        return Err(EngineError::ConversionFailed(format!(
            "unrar failed to extract `{}`",
            rar_path.display()
        )));
    }
    Ok(())
}

fn extract_with_unar(
    bin: &Path,
    rar_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    // `unar` sanitises entry paths itself; the extracted tree is re-validated afterwards.
    let status = Command::new(bin)
        .arg("-o")
        .arg(extract_dir)
        .arg(rar_path)
        .status()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to run unar: {e}")))?;
    if !status.success() {
        return Err(EngineError::ConversionFailed(format!(
            "unar failed to extract `{}`",
            rar_path.display()
        )));
    }
    Ok(())
}

/// Extracts a `.rar` archive through the system `unrar`/`unar` binary when installed.
/// No RAR decoder is embedded: without the external tool this returns a clear error.
pub fn unrar_archive(
    rar_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    let Some(bin) = find_system_binary(&["unrar", "unar"]) else {
        return Err(EngineError::Unsupported(
            "unrar non installato: installa `unrar` o `unar` per estrarre archivi RAR."
                .to_string(),
        ));
    };

    fs::create_dir(extract_dir)?;
    let is_unrar = bin
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("unrar"));
    let outcome = if is_unrar {
        extract_with_unrar(&bin, rar_path, extract_dir, cancel)
    } else {
        extract_with_unar(&bin, rar_path, extract_dir, cancel)
    };
    if let Err(err) = outcome {
        let _ = fs::remove_dir_all(extract_dir);
        return Err(err);
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_dir_all(extract_dir);
        return Err(EngineError::Cancelled);
    }
    if let Err(err) = verify_extracted_tree(extract_dir, "rar archive") {
        let _ = fs::remove_dir_all(extract_dir);
        return Err(err);
    }
    Ok(extract_dir.to_path_buf())
}

/// Dispatches extraction by archive file name: ZIP/CBZ, TAR, TGZ/TAR.GZ, GZ, 7Z, RAR.
/// CBZ is a ZIP container under another name, so it uses the ZIP extractor unchanged.
pub fn extract_archive(
    archive_path: &Path,
    extract_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, EngineError> {
    let name = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        untgz_archive(archive_path, extract_dir, cancel)
    } else if name.ends_with(".tar") {
        untar_archive(archive_path, extract_dir, cancel)
    } else if name.ends_with(".gz") {
        gunzip_archive(archive_path, extract_dir, cancel)
    } else if name.ends_with(".7z") {
        unsevenz_archive(archive_path, extract_dir, cancel)
    } else if name.ends_with(".rar") {
        unrar_archive(archive_path, extract_dir, cancel)
    } else if name.ends_with(".zip") || name.ends_with(".cbz") {
        unzip_archive(archive_path, extract_dir, cancel)
    } else {
        Err(PolicyError::InvalidContainer(format!(
            "Unsupported archive format: `{name}`"
        ))
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn no_cancel() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// Builds a single 512-byte-block tar entry from raw fields so malicious names such as
    /// `../escaped.txt` bypass the tar crate's own path validation in the writer.
    fn raw_tar_entry(name: &str, data: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|b| *b as u32).sum();
        let cksum = format!("{:06o}\0 ", checksum);
        header[148..156].copy_from_slice(cksum.as_bytes());

        let mut out = header.to_vec();
        out.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        out.resize(out.len() + pad, 0);
        out
    }

    #[test]
    fn tar_files_creates_archive_and_never_overwrites() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"bravo").unwrap();

        let out = dir.path().join("bundle.tar");
        tar_files(&[a.clone(), b.clone()], &out, &no_cancel()).unwrap();
        assert!(out.is_file());

        // Second write to the same path must fail: no overwrite of existing output.
        let again = tar_files(&[a, b], &out, &no_cancel());
        assert!(again.is_err(), "tar_files overwrote an existing output");
    }

    #[test]
    fn tgz_files_creates_gzip_tar_archive() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("one.txt");
        let b = dir.path().join("two.txt");
        fs::write(&a, b"first").unwrap();
        fs::write(&b, b"second").unwrap();

        let out = dir.path().join("bundle.tgz");
        tgz_files(&[a, b], &out, &no_cancel()).unwrap();
        let raw = fs::read(&out).unwrap();
        assert_eq!(&raw[..2], &[0x1f, 0x8b], "tgz must start with gzip magic");

        let extract = dir.path().join("extracted");
        untgz_archive(&out, &extract, &no_cancel()).unwrap();
        assert_eq!(fs::read(extract.join("one.txt")).unwrap(), b"first");
        assert_eq!(fs::read(extract.join("two.txt")).unwrap(), b"second");
    }

    #[test]
    fn extracts_tar_archive_with_nested_directories() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("payload.bin");
        fs::write(&src, vec![7u8; 2048]).unwrap();
        let tar = dir.path().join("payload.tar");
        tar_files(&[src], &tar, &no_cancel()).unwrap();

        let extract = dir.path().join("out");
        untar_archive(&tar, &extract, &no_cancel()).unwrap();
        assert_eq!(fs::read(extract.join("payload.bin")).unwrap(), vec![7u8; 2048]);

        // Extraction into an existing directory is refused (collision-safe, no overwrite).
        assert!(untar_archive(&tar, &extract, &no_cancel()).is_err());

        // Nested directory entry is recreated from a hand-built tar.
        let nested_tar = dir.path().join("nested.tar");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&raw_tar_entry("nested/deep/file.txt", b"nested-data"));
        bytes.extend_from_slice(&[0u8; 1024]);
        fs::write(&nested_tar, &bytes).unwrap();
        let nested_out = dir.path().join("nested-out");
        untar_archive(&nested_tar, &nested_out, &no_cancel()).unwrap();
        assert_eq!(
            fs::read(nested_out.join("nested/deep/file.txt")).unwrap(),
            b"nested-data"
        );
    }

    #[test]
    fn rejects_tar_path_traversal_and_absolute_entries() {
        let dir = tempdir().unwrap();

        for (tar_name, entry_name) in [
            ("dotdot.tar", "../escaped.txt"),
            ("absolute.tar", "/tmp/escaped-abs.txt"),
        ] {
            let tar_path = dir.path().join(tar_name);
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&raw_tar_entry(entry_name, b"pwned"));
            bytes.extend_from_slice(&[0u8; 1024]);
            fs::write(&tar_path, &bytes).unwrap();

            let extract = dir.path().join(format!("out-{tar_name}"));
            let res = untar_archive(&tar_path, &extract, &no_cancel());
            assert!(
                matches!(
                    res,
                    Err(EngineError::Policy(PolicyError::InvalidContainer(_)))
                ),
                "expected traversal rejection for `{entry_name}`, got: {res:?}"
            );
            assert!(!dir.path().join("escaped.txt").exists());
            assert!(!Path::new("/tmp/escaped-abs.txt").exists());
            assert!(!extract.join("escaped.txt").exists());
        }
    }

    #[test]
    fn gz_rejects_multiple_input_files_and_roundtrips_single() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"bravo").unwrap();

        let out = dir.path().join("out.gz");
        let res = gz_file(&[a, b], &out, &no_cancel());
        match res {
            Err(EngineError::Unsupported(msg)) => {
                assert!(msg.contains("single file"), "unexpected message: {msg}");
            }
            other => panic!("expected GZ multi-file rejection, got: {other:?}"),
        }
        assert!(!out.exists(), "rejected GZ job must not create output");

        let single = dir.path().join("notes.txt");
        fs::write(&single, b"hello gzip").unwrap();
        let gz_out = dir.path().join("notes.txt.gz");
        gz_file(&[single], &gz_out, &no_cancel()).unwrap();
        let extract = dir.path().join("unzipped");
        gunzip_archive(&gz_out, &extract, &no_cancel()).unwrap();
        assert_eq!(fs::read(extract.join("notes.txt")).unwrap(), b"hello gzip");
    }

    #[test]
    fn extracts_sevenz_archive() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("inside.txt");
        fs::write(&src, b"seven-z payload").unwrap();
        let archive = dir.path().join("bundle.7z");
        sevenz_rust::compress_to_path(&src, &archive).unwrap();

        let extract = dir.path().join("unzipped");
        unsevenz_archive(&archive, &extract, &no_cancel()).unwrap();
        assert_eq!(
            fs::read(extract.join("inside.txt")).unwrap(),
            b"seven-z payload"
        );
    }
}
