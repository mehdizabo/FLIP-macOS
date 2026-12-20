use crate::core::naming::{clamp_filename_bytes, MAX_FILENAME_BYTES};
use crate::core::policy::{
    PolicyError, MAX_BATCH_FILES, MAX_CONTAINER_ENTRIES, MAX_CONTAINER_EXPANDED_BYTES,
};
use crate::engines::EngineError;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use sevenz_rust::{Password, SevenZArchiveEntry, SevenZReader, SevenZWriter};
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

/// One entry of a folder tree being archived: the filesystem path plus its archive name
/// (relative to the folder's parent, slash-separated). Directories carry their own entry
/// (`is_dir`) so empty folders survive a round-trip.
struct DirectoryEntry {
    path: PathBuf,
    entry_name: String,
    is_dir: bool,
}

/// Validates a folder tree for archiving and collects its entries: the folder itself first,
/// then every regular file and subdirectory beneath it, sorted at every depth so the output
/// is deterministic. Entry names keep paths relative to the folder's parent, i.e. the archive
/// holds a top-level entry named after the folder. Symlinks, special files and unsafe names
/// (`..`, absolute, backslash, NUL) refuse, and the shared container budgets apply
/// (4096 entries, 256 MiB of file bytes). Returns the total file bytes for ZIP64 sizing.
fn collect_directory_entries(dir: &Path, cancel: &Arc<AtomicBool>) -> Result<(Vec<DirectoryEntry>, u64), EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|_| PolicyError::MissingFile(dir.display().to_string()))?;
    if meta.file_type().is_symlink() {
        return Err(PolicyError::SymlinkRefused(dir.display().to_string()).into());
    }
    if !meta.is_dir() {
        return Err(PolicyError::InvalidPath(dir.display().to_string()).into());
    }
    let folder_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\') && !s.contains('\0') && *s != "." && *s != "..")
        .ok_or_else(|| PolicyError::InvalidPath(dir.display().to_string()))?;
    let parent = dir.parent().ok_or_else(|| {
        PolicyError::InvalidPath(dir.display().to_string())
    })?;

    let mut entries: Vec<DirectoryEntry> = vec![DirectoryEntry {
        path: dir.to_path_buf(),
        entry_name: folder_name.to_string(),
        is_dir: true,
    }];
    let mut total_bytes: u64 = 0;
    let mut stack: Vec<(PathBuf, String)> = vec![(dir.to_path_buf(), folder_name.to_string())];

    while let Some((current, current_name)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let mut children: Vec<PathBuf> = Vec::new();
        for item in fs::read_dir(&current)? {
            children.push(item?.path());
        }
        children.sort();
        // Push in reverse so the pop order (and thus `entries`) stays sorted at every depth.
        for path in children.into_iter().rev() {
            if cancel.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            let child_meta = fs::symlink_metadata(&path)?;
            if child_meta.file_type().is_symlink() || is_finder_alias_path(&path) {
                return Err(PolicyError::SymlinkRefused(path.display().to_string()).into());
            }
            let rel = path.strip_prefix(parent).map_err(|_| {
                PolicyError::InvalidContainer(format!(
                    "Entry escaped its folder while archiving: `{}`",
                    path.display()
                ))
            })?;
            let mut entry_name = String::new();
            for comp in rel.components() {
                match comp {
                    Component::Normal(seg) => {
                        if !entry_name.is_empty() {
                            entry_name.push('/');
                        }
                        let seg_str = seg.to_str().ok_or_else(|| {
                            PolicyError::InvalidContainer(format!(
                                "Non-UTF-8 entry name while archiving: `{}`",
                                path.display()
                            ))
                        })?;
                        if seg_str.contains('\\') || seg_str.contains('\0') {
                            return Err(PolicyError::InvalidContainer(format!(
                                "Unsafe entry name while archiving: `{}`",
                                path.display()
                            ))
                            .into());
                        }
                        entry_name.push_str(seg_str);
                    }
                    Component::CurDir => {}
                    _ => {
                        return Err(PolicyError::InvalidContainer(format!(
                            "Unsafe entry path while archiving: `{}`",
                            path.display()
                        ))
                        .into());
                    }
                }
            }
            if entry_name.is_empty() {
                return Err(PolicyError::InvalidContainer(format!(
                    "Empty entry path while archiving: `{}`",
                    path.display()
                ))
                .into());
            }
            if entries.len() >= MAX_CONTAINER_ENTRIES {
                return Err(PolicyError::ContainerTooManyEntries.into());
            }
            if child_meta.is_dir() {
                entries.push(DirectoryEntry {
                    path: path.clone(),
                    entry_name: entry_name.clone(),
                    is_dir: true,
                });
                stack.push((path, entry_name));
            } else if child_meta.is_file() {
                total_bytes = total_bytes
                    .checked_add(child_meta.len())
                    .ok_or(PolicyError::ContainerBombDetected)?;
                if total_bytes > MAX_CONTAINER_EXPANDED_BYTES {
                    return Err(PolicyError::ContainerBombDetected.into());
                }
                entries.push(DirectoryEntry {
                    path,
                    entry_name,
                    is_dir: false,
                });
            } else {
                return Err(PolicyError::InvalidPath(path.display().to_string()).into());
            }
        }
        let _ = current_name;
    }
    Ok((entries, total_bytes))
}

/// Finder-alias check used while walking a folder tree: an alias file inside the tree is
/// refused exactly like a symlink, per the shared archive-source rules.
fn is_finder_alias_path(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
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
        rc >= 9 && (buf[8] & 0x80) != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

fn archive_safe_mode(meta: &fs::Metadata) -> u32 {
    let mode = meta.permissions().mode();
    if (mode & 0o111) != 0 { 0o755 } else { 0o644 }
}

/// Writes a ZIP archive of a whole folder tree: entries keep their paths relative to the
/// folder's parent, so the archive carries a top-level entry named after the folder.
/// Symlinks and oversized trees refuse, and an existing output is never overwritten.
pub fn zip_directory(dir: &Path, out: &Path, cancel: &Arc<AtomicBool>) -> Result<(), EngineError> {
    let (entries, total_bytes) = collect_directory_entries(dir, cancel)?;
    let use_zip64 = total_bytes >= ZIP64_THRESHOLD_BYTES;
    let out_file = OpenOptions::new().create_new(true).write(true).open(out)?;
    let mut writer = ZipWriter::new(out_file);
    let mut buf = vec![0u8; ZIP_COPY_CHUNK_BYTES];
    for entry in &entries {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let meta = fs::symlink_metadata(&entry.path)?;
        let safe_mode = archive_safe_mode(&meta);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(safe_mode)
            .large_file(use_zip64);
        if entry.is_dir {
            writer.add_directory(&entry.entry_name, opts).map_err(|e| {
                EngineError::ConversionFailed(format!(
                    "Failed to add `{}` to zip: {e}",
                    entry.entry_name
                ))
            })?;
            continue;
        }
        writer
            .start_file(&entry.entry_name, opts)
            .map_err(|e| EngineError::ConversionFailed(format!(
                "Failed to add `{}` to zip: {e}",
                entry.entry_name
            )))?;
        let mut in_f = File::open(&entry.path)?;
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

fn write_tar_directory_entries<W: Write>(
    entries: &[DirectoryEntry],
    writer: W,
    cancel: &Arc<AtomicBool>,
) -> Result<W, EngineError> {
    let mut builder = tar::Builder::new(writer);
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let meta = fs::symlink_metadata(&entry.path)?;
        let safe_mode = archive_safe_mode(&meta);
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut header = tar::Header::new_gnu();
        header.set_mode(safe_mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(mtime);
        if entry.is_dir {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            builder
                .append_data(&mut header, &entry.entry_name, io::empty())
                .map_err(|e| {
                    EngineError::ConversionFailed(format!(
                        "Failed to add `{}` to tar archive: {e}",
                        entry.entry_name
                    ))
                })?;
            continue;
        }
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(meta.len());
        let reader = CancelReader::new(File::open(&entry.path)?, cancel);
        builder
            .append_data(&mut header, &entry.entry_name, reader)
            .map_err(|e| {
                if is_cancel_io(&e) {
                    EngineError::Cancelled
                } else {
                    EngineError::ConversionFailed(format!(
                        "Failed to add `{}` to tar archive: {e}",
                        entry.entry_name
                    ))
                }
            })?;
    }
    builder.into_inner().map_err(EngineError::Io)
}

/// Writes a plain TAR archive of a whole folder tree; see `zip_directory` for the rules.
pub fn tar_directory(dir: &Path, out: &Path, cancel: &Arc<AtomicBool>) -> Result<(), EngineError> {
    let (entries, _) = collect_directory_entries(dir, cancel)?;
    let out_file = OpenOptions::new().create_new(true).write(true).open(out)?;
    let finished = write_tar_directory_entries(&entries, out_file, cancel)?;
    finished.sync_all()?;
    Ok(())
}

/// Writes a gzip-compressed TAR of a whole folder tree; see `zip_directory` for the rules.
pub fn tgz_directory(dir: &Path, out: &Path, cancel: &Arc<AtomicBool>) -> Result<(), EngineError> {
    let (entries, _) = collect_directory_entries(dir, cancel)?;
    let out_file = OpenOptions::new().create_new(true).write(true).open(out)?;
    let encoder = GzEncoder::new(out_file, Compression::default());
    let finished = write_tar_directory_entries(&entries, encoder, cancel)?;
    let file = finished
        .finish()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to finalize tgz archive: {e}")))?;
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

/// Gathers every regular file under `extract_dir` in deterministic order, preserving the
/// relative paths so nested folders survive a repack. Symlinks and special files refuse,
/// and the shared container budget (4096 entries / 256 MiB) applies to the extracted tree.
fn gather_extracted_files(extract_dir: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let mut files = Vec::new();
    let mut total: u64 = 0;
    let mut stack = vec![extract_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = Vec::new();
        for item in fs::read_dir(&dir)? {
            entries.push(item?.path());
        }
        entries.sort();
        // Push in reverse so the pop order (and thus `files`) stays sorted at every depth.
        for path in entries.into_iter().rev() {
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(PolicyError::InvalidContainer(format!(
                    "Refusing symlink inside extracted archive: `{}`",
                    path.display()
                ))
                .into());
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if files.len() >= MAX_CONTAINER_ENTRIES {
                    return Err(PolicyError::ContainerTooManyEntries.into());
                }
                total = total
                    .checked_add(meta.len())
                    .ok_or(PolicyError::ContainerBombDetected)?;
                if total > MAX_CONTAINER_EXPANDED_BYTES {
                    return Err(PolicyError::ContainerBombDetected.into());
                }
                files.push(path);
            } else {
                return Err(PolicyError::InvalidContainer(format!(
                    "Refusing unsafe entry inside extracted archive: `{}`",
                    path.display()
                ))
                .into());
            }
        }
    }
    Ok(files)
}

/// Entry name for an extracted file: its path relative to the extraction root, with `/`
/// separators (`nested/deep/file.txt`). Duplicate basenames in different folders keep
/// their path, so the writers' collision handling never sees them.
fn repack_entry_name(extract_dir: &Path, file: &Path) -> Result<String, EngineError> {
    let rel = file.strip_prefix(extract_dir).map_err(|_| {
        EngineError::ConversionFailed(format!(
            "Extracted file `{}` escaped its folder",
            file.display()
        ))
    })?;
    let mut name = String::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                if !name.is_empty() {
                    name.push('/');
                }
                name.push_str(&seg.to_string_lossy());
            }
            Component::CurDir => {}
            _ => {
                return Err(PolicyError::InvalidContainer(format!(
                    "Unsafe extracted entry path: `{}`",
                    file.display()
                ))
                .into());
            }
        }
    }
    if name.is_empty() {
        return Err(PolicyError::InvalidContainer(format!(
            "Empty extracted entry path: `{}`",
            file.display()
        ))
        .into());
    }
    Ok(name)
}

/// Packs one file as it is (no extraction) into TAR, TGZ, GZ or 7Z.
pub fn pack_single_file(
    source: &Path,
    target_format: &str,
    out_path: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    let files = vec![source.to_path_buf()];
    match target_format.trim().to_ascii_uppercase().as_str() {
        "TAR" => tar_files(&files, out_path, cancel),
        "TGZ" => tgz_files(&files, out_path, cancel),
        "GZ" => gz_file(&files, out_path, cancel),
        "7Z" => {
            let name = source
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| EngineError::Unsupported("Source has no file name.".to_string()))?
                .to_string();
            write_sevenz_archive(&files, &[name], out_path, cancel)
        }
        other => Err(EngineError::Unsupported(format!("Unsupported single-file pack target `{other}`."))),
    }
}

/// Stamps a staged repack tree the same way `zip_files` treats its sources: compressed
/// writers (`OpenOptions::create_new`) refuse an existing path, so a stale output from a
/// retry fails loudly instead of being overwritten.
fn write_sevenz_archive(
    files: &[PathBuf],
    entry_names: &[String],
    output_path: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    if fs::symlink_metadata(output_path).is_ok() {
        return Err(EngineError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("Output already exists: {}", output_path.display()),
        )));
    }
    let out_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output_path)?;
    let mut writer = SevenZWriter::new(out_file)
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to create 7z archive: {e}")))?;
    writer.set_encrypt_header(false);

    for (file, entry_name) in files.iter().zip(entry_names) {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let entry = SevenZArchiveEntry::from_path(file, entry_name.clone());
        writer
            .push_archive_entry(entry, Some(CancelReader::new(File::open(file)?, cancel)))
            .map_err(|e| {
                if cancel.load(Ordering::Relaxed) {
                    EngineError::Cancelled
                } else {
                    EngineError::ConversionFailed(format!(
                        "Failed to add `{entry_name}` to 7z archive: {e}"
                    ))
                }
            })?;
    }

    let finished = writer
        .finish()
        .map_err(|e| EngineError::ConversionFailed(format!("Failed to finalize 7z archive: {e}")))?;
    finished.sync_all()?;
    Ok(())
}

/// Repacks one archive into another container: extracts the source into a fresh folder
/// under `staging_dir` with the same guarded extractors UNZIP uses, then writes the
/// target container (ZIP, TAR, TGZ, GZ or 7Z) from the extracted files, keeping nested
/// folders. GZ is a single-file stream, so a multi-file archive is refused before any
/// output is created, mirroring `gz_file`.
pub fn repack_archive(
    source: &Path,
    target_format: &str,
    out_path: &Path,
    staging_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    let fmt = target_format.trim().to_ascii_uppercase();
    if !matches!(fmt.as_str(), "ZIP" | "TAR" | "TGZ" | "GZ" | "7Z") {
        return Err(EngineError::Unsupported(format!(
            "Unsupported archive repack target `{target_format}`."
        )));
    }

    let extract_dir = staging_dir.join("repack-extracted");
    extract_archive(source, &extract_dir, cancel)?;
    let files = gather_extracted_files(&extract_dir)?;
    if files.is_empty() {
        return Err(PolicyError::InvalidContainer(
            "Archive contains no files to repack.".into(),
        )
        .into());
    }
    let entry_names: Vec<String> = files
        .iter()
        .map(|f| repack_entry_name(&extract_dir, f))
        .collect::<Result<_, _>>()?;

    if fmt == "GZ" && files.len() != 1 {
        return Err(EngineError::Unsupported(
            "GZ compresses a single file only: this archive holds more than one file (use TAR or TGZ instead)."
                .to_string(),
        ));
    }

    // The flat writers address sources by file name only, which would drop nested
    // folders and rename same-named files in different folders. When every extracted
    // file is flat and uniquely named, reuse them untouched.
    let flat_unique = entry_names
        .iter()
        .all(|n| !n.contains('/'))
        && {
            let mut seen: HashSet<String> = HashSet::with_capacity(entry_names.len());
            entry_names
                .iter()
                .all(|n| seen.insert(n.to_ascii_lowercase()))
        };
    if flat_unique {
        return match fmt.as_str() {
            "ZIP" => zip_files(&files, out_path, cancel),
            "TAR" => tar_files(&files, out_path, cancel),
            "TGZ" => tgz_files(&files, out_path, cancel),
            "GZ" => gz_file(&files, out_path, cancel),
            _ => write_sevenz_archive(&files, &entry_names, out_path, cancel),
        };
    }

    write_repack_nested(&fmt, &files, &entry_names, out_path, cancel)
}

/// Writes a repack whose extracted tree is nested (or has same-named files in different
/// folders): entry names keep their relative paths so no folder is flattened away.
fn write_repack_nested(
    fmt: &str,
    files: &[PathBuf],
    entry_names: &[String],
    out_path: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    match fmt {
        "ZIP" => {
            let use_zip64 = files.iter().try_fold(0u64, |acc, f| {
                Ok::<u64, EngineError>(acc.saturating_add(fs::metadata(f)?.len()))
            })? >= ZIP64_THRESHOLD_BYTES;
            let mut writer = ZipWriter::new(
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(out_path)?,
            );
            let mut buf = vec![0u8; ZIP_COPY_CHUNK_BYTES];
            for (file, entry_name) in files.iter().zip(entry_names) {
                if cancel.load(Ordering::Relaxed) {
                    return Err(EngineError::Cancelled);
                }
                let meta = fs::symlink_metadata(file)?;
                let mode = meta.permissions().mode();
                let safe_mode = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
                writer
                    .start_file(
                        entry_name,
                        SimpleFileOptions::default()
                            .compression_method(CompressionMethod::Deflated)
                            .unix_permissions(safe_mode)
                            .large_file(use_zip64),
                    )
                    .map_err(|e| {
                        EngineError::ConversionFailed(format!(
                            "Failed to add `{entry_name}` to zip: {e}"
                        ))
                    })?;
                let mut in_f = File::open(file)?;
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
            let finished = writer.finish().map_err(|e| {
                EngineError::ConversionFailed(format!("Failed to finalize zip archive: {e}"))
            })?;
            finished.sync_all()?;
            Ok(())
        }
        "TAR" | "TGZ" => {
            let out_file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(out_path)?;
            if fmt == "TAR" {
                let finished = write_tar_entries_named(files, entry_names, out_file, cancel)?;
                finished.sync_all()?;
            } else {
                let encoder = GzEncoder::new(out_file, Compression::default());
                let finished = write_tar_entries_named(files, entry_names, encoder, cancel)?;
                let file = finished.finish().map_err(|e| {
                    EngineError::ConversionFailed(format!("Failed to finalize tgz archive: {e}"))
                })?;
                file.sync_all()?;
            }
            Ok(())
        }
        _ => write_sevenz_archive(files, entry_names, out_path, cancel),
    }
}

fn write_tar_entries_named<W: Write>(
    files: &[PathBuf],
    entry_names: &[String],
    writer: W,
    cancel: &Arc<AtomicBool>,
) -> Result<W, EngineError> {
    let mut builder = tar::Builder::new(writer);
    for (file, entry_name) in files.iter().zip(entry_names) {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let meta = fs::symlink_metadata(file)?;
        let mode = meta.permissions().mode();
        let safe_mode = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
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
        let reader = CancelReader::new(File::open(file)?, cancel);
        builder
            .append_data(&mut header, entry_name, reader)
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

    #[test]
    fn repack_roundtrips_zip_tar_tgz_and_gz() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"bravo").unwrap();
        let zip = dir.path().join("bundle.zip");
        zip_files(&[a, b], &zip, &no_cancel()).unwrap();

        // zip -> tar
        let staging = dir.path().join("stage-zip-tar");
        fs::create_dir(&staging).unwrap();
        let tar = dir.path().join("bundle.tar");
        repack_archive(&zip, "TAR", &tar, &staging, &no_cancel()).unwrap();
        let tar_out = dir.path().join("tar-out");
        untar_archive(&tar, &tar_out, &no_cancel()).unwrap();
        assert_eq!(fs::read(tar_out.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(tar_out.join("b.txt")).unwrap(), b"bravo");

        // tar -> tgz
        let staging = dir.path().join("stage-tar-tgz");
        fs::create_dir(&staging).unwrap();
        let tgz = dir.path().join("bundle.tgz");
        repack_archive(&tar, "TGZ", &tgz, &staging, &no_cancel()).unwrap();
        let tgz_out = dir.path().join("tgz-out");
        untgz_archive(&tgz, &tgz_out, &no_cancel()).unwrap();
        assert_eq!(fs::read(tgz_out.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(tgz_out.join("b.txt")).unwrap(), b"bravo");

        // tgz -> zip
        let staging = dir.path().join("stage-tgz-zip");
        fs::create_dir(&staging).unwrap();
        let zip2 = dir.path().join("bundle2.zip");
        repack_archive(&tgz, "ZIP", &zip2, &staging, &no_cancel()).unwrap();
        let zip_out = dir.path().join("zip-out");
        unzip_archive(&zip2, &zip_out, &no_cancel()).unwrap();
        assert_eq!(fs::read(zip_out.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(zip_out.join("b.txt")).unwrap(), b"bravo");

        // zip -> gz (single file)
        let single_zip = dir.path().join("single.zip");
        zip_files(&[dir.path().join("a.txt")], &single_zip, &no_cancel()).unwrap();
        let staging = dir.path().join("stage-zip-gz");
        fs::create_dir(&staging).unwrap();
        let gz = dir.path().join("a.txt.gz");
        repack_archive(&single_zip, "GZ", &gz, &staging, &no_cancel()).unwrap();
        let gz_out = dir.path().join("gz-out");
        gunzip_archive(&gz, &gz_out, &no_cancel()).unwrap();
        assert_eq!(fs::read(gz_out.join("a.txt")).unwrap(), b"alpha");
    }

    #[test]
    fn repack_roundtrips_zip_to_sevenz() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"bravo").unwrap();
        let zip = dir.path().join("bundle.zip");
        zip_files(&[a, b], &zip, &no_cancel()).unwrap();

        let staging = dir.path().join("stage-zip-7z");
        fs::create_dir(&staging).unwrap();
        let sevenz = dir.path().join("bundle.7z");
        repack_archive(&zip, "7Z", &sevenz, &staging, &no_cancel()).unwrap();
        let raw = fs::read(&sevenz).unwrap();
        assert_eq!(&raw[..6], b"7z\xBC\xAF\x27\x1C", "7z must start with its magic");

        let out = dir.path().join("sevenz-out");
        unsevenz_archive(&sevenz, &out, &no_cancel()).unwrap();
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"bravo");
    }

    #[test]
    fn repack_rejects_gz_for_multi_file_archive() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"bravo").unwrap();
        let zip = dir.path().join("bundle.zip");
        zip_files(&[a, b], &zip, &no_cancel()).unwrap();

        let staging = dir.path().join("stage-zip-gz-multi");
        fs::create_dir(&staging).unwrap();
        let gz = dir.path().join("bundle.gz");
        let res = repack_archive(&zip, "GZ", &gz, &staging, &no_cancel());
        match res {
            Err(EngineError::Unsupported(msg)) => {
                assert!(msg.contains("single file"), "unexpected message: {msg}");
            }
            other => panic!("expected GZ multi-file rejection, got: {other:?}"),
        }
        assert!(!gz.exists(), "rejected GZ repack must not create output");
    }

    #[test]
    fn repack_preserves_nested_directories() {
        let dir = tempdir().unwrap();
        let nested = dir.path().join("nested-source");
        fs::create_dir_all(nested.join("deep")).unwrap();
        fs::write(nested.join("top.txt"), b"top").unwrap();
        fs::write(nested.join("deep").join("file.txt"), b"nested-data").unwrap();

        // A hand-built tar with a nested entry (the tar writer flattens its sources).
        let tar = dir.path().join("nested.tar");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&raw_tar_entry("top.txt", b"top"));
        bytes.extend_from_slice(&raw_tar_entry("nested/deep/file.txt", b"nested-data"));
        bytes.extend_from_slice(&[0u8; 1024]);
        fs::write(&tar, &bytes).unwrap();

        let staging = dir.path().join("stage-tar-zip");
        fs::create_dir(&staging).unwrap();
        let zip = dir.path().join("nested.zip");
        repack_archive(&tar, "ZIP", &zip, &staging, &no_cancel()).unwrap();

        let out = dir.path().join("nested-out");
        unzip_archive(&zip, &out, &no_cancel()).unwrap();
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"top");
        assert_eq!(
            fs::read(out.join("nested/deep/file.txt")).unwrap(),
            b"nested-data"
        );

        // Nested repacks keep their paths for TGZ and 7Z too.
        let staging = dir.path().join("stage-tar-tgz");
        fs::create_dir(&staging).unwrap();
        let tgz = dir.path().join("nested.tgz");
        repack_archive(&tar, "TGZ", &tgz, &staging, &no_cancel()).unwrap();
        let tgz_out = dir.path().join("nested-tgz-out");
        untgz_archive(&tgz, &tgz_out, &no_cancel()).unwrap();
        assert_eq!(
            fs::read(tgz_out.join("nested/deep/file.txt")).unwrap(),
            b"nested-data"
        );

        let staging = dir.path().join("stage-tar-7z");
        fs::create_dir(&staging).unwrap();
        let sevenz = dir.path().join("nested.7z");
        repack_archive(&tar, "7Z", &sevenz, &staging, &no_cancel()).unwrap();
        let sevenz_out = dir.path().join("nested-7z-out");
        unsevenz_archive(&sevenz, &sevenz_out, &no_cancel()).unwrap();
        assert_eq!(
            fs::read(sevenz_out.join("nested/deep/file.txt")).unwrap(),
            b"nested-data"
        );
    }

    #[test]
    fn zip_directory_roundtrips_nested_tree_with_top_level_folder() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("Trip");
        fs::create_dir_all(folder.join("sub/deep")).unwrap();
        fs::create_dir_all(folder.join("empty")).unwrap();
        fs::write(folder.join("notes.txt"), b"hello").unwrap();
        fs::write(folder.join("sub/photo.txt"), b"photo-data").unwrap();
        fs::write(folder.join("sub/deep/blob.bin"), vec![9u8; 3000]).unwrap();

        let out = dir.path().join("Trip.zip");
        zip_directory(&folder, &out, &no_cancel()).unwrap();
        assert!(out.is_file());

        let extract = dir.path().join("out");
        unzip_archive(&out, &extract, &no_cancel()).unwrap();
        // The archive carries a top-level entry named after the folder.
        assert_eq!(fs::read(extract.join("Trip/notes.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(extract.join("Trip/sub/photo.txt")).unwrap(), b"photo-data");
        assert_eq!(
            fs::read(extract.join("Trip/sub/deep/blob.bin")).unwrap(),
            vec![9u8; 3000]
        );
        // An empty subfolder inside the tree survives the round-trip.
        assert!(extract.join("Trip/empty").is_dir());

        // Existing destination is never overwritten.
        assert!(zip_directory(&folder, &out, &no_cancel()).is_err());
    }

    #[test]
    fn tar_and_tgz_directory_roundtrip_tree() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("Bundle");
        fs::create_dir_all(folder.join("inner")).unwrap();
        fs::write(folder.join("a.txt"), b"alpha").unwrap();
        fs::write(folder.join("inner/b.txt"), b"bravo").unwrap();

        let tar = dir.path().join("Bundle.tar");
        tar_directory(&folder, &tar, &no_cancel()).unwrap();
        let tar_out = dir.path().join("tar-out");
        untar_archive(&tar, &tar_out, &no_cancel()).unwrap();
        assert_eq!(fs::read(tar_out.join("Bundle/a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(tar_out.join("Bundle/inner/b.txt")).unwrap(), b"bravo");

        let tgz = dir.path().join("Bundle.tgz");
        tgz_directory(&folder, &tgz, &no_cancel()).unwrap();
        let raw = fs::read(&tgz).unwrap();
        assert_eq!(&raw[..2], &[0x1f, 0x8b], "tgz must start with gzip magic");
        let tgz_out = dir.path().join("tgz-out");
        untgz_archive(&tgz, &tgz_out, &no_cancel()).unwrap();
        assert_eq!(fs::read(tgz_out.join("Bundle/inner/b.txt")).unwrap(), b"bravo");
    }

    #[test]
    fn directory_refuses_symlink_inside_tree_and_oversized_tree() {
        let dir = tempdir().unwrap();

        // A symlink anywhere in the tree refuses the whole archive, before output creation.
        let linked = dir.path().join("Linked");
        fs::create_dir_all(&linked).unwrap();
        fs::write(linked.join("real.txt"), b"real").unwrap();
        std::os::unix::fs::symlink(linked.join("real.txt"), linked.join("alias.txt")).unwrap();
        let out = dir.path().join("Linked.zip");
        let res = zip_directory(&linked, &out, &no_cancel());
        assert!(
            matches!(res, Err(EngineError::Policy(PolicyError::SymlinkRefused(_)))),
            "expected symlink refusal, got: {res:?}"
        );
        assert!(!out.exists(), "refused folder archive must not create output");

        // More than 4096 entries refuses with the shared container budget error.
        let huge = dir.path().join("Huge");
        fs::create_dir_all(&huge).unwrap();
        for i in 0..(MAX_CONTAINER_ENTRIES + 2) {
            fs::write(huge.join(format!("f{i:04}.txt")), b"x").unwrap();
        }
        let huge_out = dir.path().join("Huge.zip");
        let res = zip_directory(&huge, &huge_out, &no_cancel());
        assert!(
            matches!(res, Err(EngineError::Policy(PolicyError::ContainerTooManyEntries))),
            "expected entry-budget refusal, got: {res:?}"
        );
        assert!(!huge_out.exists(), "refused oversized folder must not create output");
    }
}

#[cfg(test)]
mod pack_single_file_tests {
    use super::*;

    #[test]
    fn packs_the_file_itself_into_each_single_file_format() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("book.epub");
        fs::write(&src, b"PK fake epub bytes").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        for (fmt, magic) in [
            ("TAR", &b"ustar"[..]),
            ("TGZ", &[0x1F, 0x8B][..]),
            ("GZ", &[0x1F, 0x8B][..]),
            ("7Z", &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C][..]),
        ] {
            let out = dir.path().join(format!("out.{}", fmt.to_ascii_lowercase()));
            pack_single_file(&src, fmt, &out, &cancel).unwrap();
            let bytes = fs::read(&out).unwrap();
            if fmt == "TAR" {
                assert_eq!(&bytes[257..262], magic);
                assert!(bytes.windows(9).any(|w| w == b"book.epub"), "TAR keeps the file name");
            } else {
                assert!(bytes.starts_with(magic), "{fmt} has the wrong signature");
            }
            assert!(pack_single_file(&src, fmt, &out, &cancel).is_err(), "{fmt} must refuse to overwrite");
        }
        assert!(pack_single_file(&src, "ZIP", &dir.path().join("x.zip"), &cancel).is_err());
    }
}
