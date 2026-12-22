//! Optional LibreOffice headless engine adapter (Wave B).
//!
//! **UNREGISTERED MODULE.** Nothing in this repository references this file yet: it is not
//! declared in `engines/mod.rs`, it does not appear in the route planner, the engine registry,
//! `EngineCapabilities`, `engine_advice` or the Settings UI. It deliberately depends on
//! `std` only, so it can be compiled and tested on its own:
//!
//! ```text
//! rustc --edition 2021 --test src-tauri/src/engines/libreoffice.rs -o /tmp/flip-lo-tests
//! /tmp/flip-lo-tests
//! ```
//!
//! # Integration API
//!
//! To wire it in (all of this is outside this module's ownership):
//!
//! 1. `pub mod libreoffice;` in `engines/mod.rs`.
//! 2. Detection: `libreoffice::detect_from_env(prefs.libreoffice_path.as_deref())` returns
//!    `Option<PathBuf>`; add a `libreoffice: Option<PathBuf>` field to `DetectedTools` and a
//!    `libreoffice: bool` flag to `EngineCapabilities`. `FLIP_DISABLE_LIBREOFFICE=1` hides it.
//! 3. Routing: `libreoffice::is_usable_edge(source, target)` is the Writer/Calc/Impress
//!    filter table from `RoutePlanner.IsUsableEdge` in v1.0.4 (the doc comment on that
//!    function explains why it lives here and not in `route_planner`).
//! 4. Execution: build a [`LibreOfficeEngine`] and call [`LibreOfficeEngine::convert`] with a
//!    [`ConversionRequest`] pointing at the job staging directory and the job's
//!    cancellation flag. The adapter creates and removes one isolated LibreOffice user
//!    profile per invocation, runs one conversion at a time process-wide, enforces a
//!    timeout and returns an explicit error for every failure: it never falls back to
//!    another engine and never reports success without a verified, non-empty output.
//! 5. UI: `engine_advice` ("Install LibreOffice to unlock …") and a path field in Settings.
//!
//! # Dependencies
//!
//! `std` only. The bounded process runner ([`BoundedRunner`]) mirrors
//! `engines::bridge::run_external_command` (poll loop, kill on timeout/cancel, piped
//! stdout/stderr) because an unregistered module cannot import crate items when compiled
//! standalone. Once registered, [`LibreOfficeEngine::convert_with`] accepts any
//! [`ProcessRunner`], so a thin adapter over `bridge::run_external_command` can be passed
//! instead; [`BoundedRunner`] can also simply stay in place.
//!
//! # Deliberate differences from v1.0.4
//!
//! - No built-in spreadsheet → PDF rescue and no "pick any produced file" fallback: a
//!   missing or empty expected output is an error, never a silent success.
//! - The expected output name is derived from the source stem and the requested target
//!   extension; anything else LibreOffice leaves in its private output directory is
//!   reported in the error, not published.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Engine id used by the route planner and the engine registry.
pub const ENGINE_ID: &str = "libreoffice";

/// Default timeout: LibreOffice can take minutes on large presentations.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// Prefix of the per-invocation user profile, matching v1.0.4's `Flip-LO-`.
pub const PROFILE_PREFIX: &str = "Flip-LO-";

/// macOS application bundle binary, preferred after the configured path.
pub const APP_BUNDLE_SOFFICE: &str = "/Applications/LibreOffice.app/Contents/MacOS/soffice";

/// Source formats the engine advertises (v1.0.4 `OfficeSourceFormats`).
pub const SOURCE_FORMATS: &[&str] = &[
    "doc", "docx", "odt", "rtf", "wps", "pages", "xls", "xlsx", "xlsm", "xltx", "xlsb", "ods",
    "csv", "numbers", "ppt", "pptx", "odp", "key", "pub",
];

/// Target formats the engine advertises (v1.0.4 `OfficeTargetFormats`).
pub const TARGET_FORMATS: &[&str] = &[
    "pdf", "docx", "odt", "rtf", "xlsx", "ods", "pptx", "odp", "html", "txt",
];

/// LibreOffice is single-instance: serialize conversions inside this process.
static INSTANCE_LOCK: Mutex<()> = Mutex::new(());

/// Monotonic suffix so two profiles created in the same nanosecond still differ.
static PROFILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Macro security level 3 (high) in a fresh profile: documents never run macros.
const MACRO_REGISTRY: &str = "<?xml version=\"1.0\"?><oor:items xmlns:oor=\"http://openoffice.org/2001/registry\"><item oor:path=\"/org.openoffice.Office.Common/Security/Scripting\"><prop oor:name=\"MacroSecurityLevel\" oor:op=\"fuse\"><value>3</value></prop></item></oor:items>";

// ─────────────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum LibreOfficeError {
    /// The configured path is not an executable file.
    NotInstalled(PathBuf),
    /// The source/target pair is not one LibreOffice can serve (Writer/Calc/Impress table).
    UnsupportedPair { source: String, target: String },
    /// The input file does not exist.
    InputMissing(PathBuf),
    /// The path cannot be expressed as a `file://` URI (relative or non-UTF-8).
    InvalidPath(PathBuf),
    /// The process could not be started.
    Spawn(std::io::Error),
    /// The conversion exceeded the engine timeout and was killed.
    TimedOut { seconds: u64 },
    /// The job's cancellation flag was set; the process was killed.
    Cancelled,
    /// LibreOffice exited with a non-zero status.
    Failed {
        exit_code: Option<i32>,
        detail: String,
    },
    /// Exit 0 but the expected output file is absent.
    MissingOutput {
        expected: PathBuf,
        found: Vec<String>,
    },
    /// The expected output exists but is zero bytes.
    EmptyOutput(PathBuf),
    /// Filesystem error while preparing the profile, reading or moving the output.
    Io(std::io::Error),
}

impl fmt::Display for LibreOfficeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled(path) => write!(
                f,
                "LibreOffice is not installed or not configured (looked for `{}`)",
                path.display()
            ),
            Self::UnsupportedPair { source, target } => {
                write!(f, "LibreOffice cannot convert `{source}` to `{target}`")
            }
            Self::InputMissing(path) => write!(f, "Input file not found: {}", path.display()),
            Self::InvalidPath(path) => write!(
                f,
                "Cannot build a file:// URI for `{}`: path must be absolute UTF-8",
                path.display()
            ),
            Self::Spawn(err) => write!(f, "Could not start LibreOffice: {err}"),
            Self::TimedOut { seconds } => {
                write!(f, "LibreOffice timed out after {seconds}s and was stopped")
            }
            Self::Cancelled => write!(f, "LibreOffice conversion cancelled"),
            Self::Failed { exit_code, detail } => {
                let code = exit_code.map_or_else(|| "signal".to_string(), |c| c.to_string());
                if detail.is_empty() {
                    write!(f, "LibreOffice failed (exit {code})")
                } else {
                    write!(f, "LibreOffice failed (exit {code}): {detail}")
                }
            }
            Self::MissingOutput { expected, found } => write!(
                f,
                "LibreOffice did not produce the expected file `{}` (found: {})",
                expected.display(),
                if found.is_empty() {
                    "nothing".to_string()
                } else {
                    found.join(", ")
                }
            ),
            Self::EmptyOutput(path) => {
                write!(f, "LibreOffice produced an empty file: {}", path.display())
            }
            Self::Io(err) => write!(f, "IO error: {err}"),
        }
    }
}

impl std::error::Error for LibreOfficeError {}

impl From<std::io::Error> for LibreOfficeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug)]
pub enum RunnerError {
    Spawn(std::io::Error),
    TimedOut,
    Cancelled,
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(err) => write!(f, "could not start process: {err}"),
            Self::TimedOut => write!(f, "process timed out"),
            Self::Cancelled => write!(f, "process cancelled"),
        }
    }
}

impl std::error::Error for RunnerError {}

// ─────────────────────────────────────────────────────────────────────────────
// Format table (v1.0.4 RoutePlanner.IsUsableEdge)
// ─────────────────────────────────────────────────────────────────────────────

/// Normalize an extension token: trim, drop a leading dot, lowercase.
pub fn normalize_ext(raw: &str) -> String {
    raw.trim().trim_start_matches('.').to_ascii_lowercase()
}

/// Extension of a source path, normalized; empty when the file has none.
pub fn source_extension(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(normalize_ext)
        .unwrap_or_default()
}

/// Whether the engine advertises this source/target pair at all.
///
/// Mirrors v1.0.4: `OfficeSourceFormats` × `OfficeTargetFormats` minus identity, plus the
/// explicit `docx → doc` edge (Word 97 is a target only from DOCX).
pub fn supports_pair(source: &str, target: &str) -> bool {
    let source = normalize_ext(source);
    let target = normalize_ext(target);
    if source == target {
        return false;
    }
    if source == "docx" && target == "doc" {
        return true;
    }
    SOURCE_FORMATS.contains(&source.as_str()) && TARGET_FORMATS.contains(&target.as_str())
}

/// The Writer/Calc/Impress filter table from v1.0.4 `RoutePlanner.IsUsableEdge`.
///
/// LibreOffice export filters belong to Writer, Calc or Impress, so e.g. a spreadsheet
/// cannot be exported as `docx` even though the extension is in the target list. This
/// table lives in the adapter (not in `core::route_planner`) because the route planner
/// deliberately does not model engines the port does not ship yet.
pub fn is_usable_edge(source: &str, target: &str) -> bool {
    let source = normalize_ext(source);
    let target = normalize_ext(target);
    if !supports_pair(&source, &target) {
        return false;
    }
    match target.as_str() {
        "docx" | "odt" | "rtf" => {
            matches!(
                source.as_str(),
                "doc" | "docx" | "odt" | "rtf" | "wps" | "pages"
            )
        }
        "xlsx" | "ods" => matches!(
            source.as_str(),
            "xls" | "xlsx" | "xlsm" | "xltx" | "xlsb" | "ods" | "csv" | "numbers"
        ),
        "pptx" | "odp" => matches!(source.as_str(), "ppt" | "pptx" | "odp" | "key"),
        "txt" => matches!(
            source.as_str(),
            "doc" | "docx" | "odt" | "rtf" | "wps" | "pages"
        ),
        "html" => matches!(
            source.as_str(),
            "doc"
                | "docx"
                | "odt"
                | "rtf"
                | "wps"
                | "pages"
                | "xls"
                | "xlsx"
                | "xlsm"
                | "xltx"
                | "xlsb"
                | "ods"
                | "csv"
                | "numbers"
        ),
        _ => true,
    }
}

/// The `--convert-to` value for a pair, or `None` when the pair is not usable.
///
/// v1.0.4 passes the plain extension except for Word 97 (`doc:MS Word 97`), and that is
/// kept: inventing named filters that upstream does not use would break parity and cannot
/// be verified here (LibreOffice is not installed in this workspace).
pub fn convert_to_spec(source: &str, target: &str) -> Option<String> {
    if !is_usable_edge(source, target) {
        return None;
    }
    let target = normalize_ext(target);
    Some(if target == "doc" {
        "doc:MS Word 97".to_string()
    } else {
        target
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Detection
// ─────────────────────────────────────────────────────────────────────────────

/// Same accepted values as the crate's `env_flag_enabled`: `1`, `true`, `yes`, `on`.
pub fn env_flag_enabled(raw: Option<&str>) -> bool {
    raw.map(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
    .unwrap_or(false)
}

fn override_disables_tool(raw: Option<&str>) -> bool {
    raw.map(|value| {
        let trimmed = value.trim();
        trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("disabled")
    })
    .unwrap_or(false)
}

fn expand_tilde(raw: &str, home: Option<&str>) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Resolve the `soffice` binary.
///
/// Order: configured path → `/Applications/LibreOffice.app/Contents/MacOS/soffice`
/// (existing on macOS) → Homebrew/system candidates (`/opt/homebrew/bin/soffice`,
/// `/usr/local/bin/soffice`, `/usr/sbin/soffice`, `/usr/bin/soffice`) → `PATH` lookup
/// for `soffice` then `libreoffice`. `FLIP_DISABLE_LIBREOFFICE=1` (or a configured
/// path of `none`/`disabled`) hides the engine entirely, exactly like the other
/// optional tools.
pub fn resolve_soffice(
    configured_path: Option<&str>,
    get_env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if env_flag_enabled(get_env("FLIP_DISABLE_LIBREOFFICE").as_deref()) {
        return None;
    }
    if override_disables_tool(configured_path) {
        return None;
    }
    if let Some(raw) = configured_path {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = expand_tilde(trimmed, get_env("HOME").as_deref());
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    let bundle = PathBuf::from(APP_BUNDLE_SOFFICE);
    if is_file(&bundle) {
        return Some(bundle);
    }

    for candidate in [
        "/opt/homebrew/bin/soffice",
        "/usr/local/bin/soffice",
        "/usr/sbin/soffice",
        "/usr/bin/soffice",
    ] {
        let path = PathBuf::from(candidate);
        if is_file(&path) {
            return Some(path);
        }
    }

    // PATH lookup (the usual Linux install); `libreoffice` is the same launcher
    // under its other name. Kept last so the fixed paths above always win.
    if let Some(path_var) = get_env("PATH") {
        for binary in ["soffice", "libreoffice"] {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(binary);
                if is_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// [`resolve_soffice`] against the real environment and filesystem.
pub fn detect_from_env(configured_path: Option<&str>) -> Option<PathBuf> {
    let get_env = |key: &str| std::env::var(key).ok();
    let is_file = |path: &Path| path.is_file();
    resolve_soffice(configured_path, &get_env, &is_file)
}

// ─────────────────────────────────────────────────────────────────────────────
// Profile and command line
// ─────────────────────────────────────────────────────────────────────────────

/// Create a fresh isolated user profile under `base` and write the macro-security file.
///
/// Each call returns a distinct directory: LibreOffice refuses to start when another
/// instance holds the same profile, so one profile per invocation is what makes parallel
/// jobs (and a running desktop LibreOffice) safe.
pub fn new_profile_dir(base: &Path) -> Result<PathBuf, LibreOfficeError> {
    loop {
        let sequence = PROFILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or(0);
        let dir = base.join(format!(
            "{PROFILE_PREFIX}{}-{sequence}-{nanos}",
            std::process::id()
        ));
        match fs::create_dir(&dir) {
            Ok(()) => {
                write_macro_registry(&dir)?;
                return Ok(dir);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(LibreOfficeError::Io(err)),
        }
    }
}

/// Write the macro-security registry file v1.0.4's `DocumentTools.DisableMacros` uses.
pub fn write_macro_registry(profile: &Path) -> Result<(), LibreOfficeError> {
    let user = profile.join("user");
    fs::create_dir_all(&user)?;
    fs::write(user.join("registrymodifications.xcu"), MACRO_REGISTRY)?;
    Ok(())
}

/// Best-effort removal of a profile, even on error paths.
struct ProfileGuard(PathBuf);

impl Drop for ProfileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A `file://` URI for an absolute path, percent-encoding everything outside the
/// unreserved set (the separator is kept), with the trailing slash v1.0.4 passes.
pub fn file_uri(path: &Path) -> Result<String, LibreOfficeError> {
    if !path.is_absolute() {
        return Err(LibreOfficeError::InvalidPath(path.to_path_buf()));
    }
    let text = path
        .to_str()
        .ok_or_else(|| LibreOfficeError::InvalidPath(path.to_path_buf()))?;
    let mut uri = String::from("file://");
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    if !uri.ends_with('/') {
        uri.push('/');
    }
    Ok(uri)
}

/// The exact argument vector for one headless conversion.
///
/// Paths are separate argv entries (never a joined shell string), and the profile is
/// passed only through `-env:UserInstallation`.
pub fn build_args(
    profile: &Path,
    out_dir: &Path,
    source: &Path,
    convert_to: &str,
) -> Result<Vec<OsString>, LibreOfficeError> {
    let mut args: Vec<OsString> = Vec::with_capacity(9);
    args.push(OsString::from(format!(
        "-env:UserInstallation={}",
        file_uri(profile)?
    )));
    for flag in ["--headless", "--nologo", "--nodefault", "--norestore"] {
        args.push(OsString::from(flag));
    }
    args.push(OsString::from("--convert-to"));
    args.push(OsString::from(convert_to));
    args.push(OsString::from("--outdir"));
    args.push(out_dir.as_os_str().to_os_string());
    args.push(source.as_os_str().to_os_string());
    Ok(args)
}

// ─────────────────────────────────────────────────────────────────────────────
// Bounded process runner
// ─────────────────────────────────────────────────────────────────────────────

const MAX_POLL_DELAY_MS: u64 = 32;

fn poll_delay(attempt: u32) -> Duration {
    Duration::from_millis((1u64 << attempt.min(5)).min(MAX_POLL_DELAY_MS))
}

/// Raw process result; the adapter decides what a non-zero status means.
#[derive(Debug)]
pub struct ProcessOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// The process boundary: injectable so the future registry wiring can delegate to
/// `engines::bridge::run_external_command` instead of [`BoundedRunner`].
pub trait ProcessRunner {
    fn run(
        &self,
        exe: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        timeout: Duration,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<ProcessOutput, RunnerError>;
}

/// Bounded runner with the same contract as `engines::bridge::run_external_command`:
/// piped stdout/stderr drained on helper threads, polling `try_wait`, kill + wait on
/// timeout or cancellation.
pub struct BoundedRunner;

impl ProcessRunner for BoundedRunner {
    fn run(
        &self,
        exe: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        timeout: Duration,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<ProcessOutput, RunnerError> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(RunnerError::Cancelled);
        }

        let mut command = Command::new(exe);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            command.current_dir(dir);
        }

        let mut child = command.spawn().map_err(RunnerError::Spawn)?;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        let stdout_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let _ = pipe.read_to_string(&mut buffer);
            }
            buffer
        });
        let stderr_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.read_to_string(&mut buffer);
            }
            buffer
        });

        let start = Instant::now();
        let mut attempt = 0u32;
        let status = loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(RunnerError::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(RunnerError::Spawn(err));
                }
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(RunnerError::TimedOut);
            }
            std::thread::sleep(poll_delay(attempt));
            attempt = attempt.saturating_add(1);
        };

        Ok(ProcessOutput {
            status,
            stdout: stdout_handle.join().unwrap_or_default(),
            stderr: stderr_handle.join().unwrap_or_default(),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Engine
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct ConversionOutcome {
    /// The final path inside the caller's staging directory.
    pub output: PathBuf,
    pub bytes: u64,
}

pub struct ConversionRequest<'a> {
    pub source: &'a Path,
    /// Requested target extension, with or without the leading dot.
    pub target: &'a str,
    /// Staging directory; the verified output is moved here.
    pub output_dir: &'a Path,
    /// Job cancellation flag, checked before spawn and while the process runs.
    pub cancel: Option<&'a Arc<AtomicBool>>,
}

pub struct LibreOfficeEngine {
    soffice: PathBuf,
    timeout: Duration,
}

impl LibreOfficeEngine {
    pub fn new(soffice: impl Into<PathBuf>) -> Self {
        Self {
            soffice: soffice.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn soffice_path(&self) -> &Path {
        &self.soffice
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The Writer/Calc/Impress table plus the engine's advertised pairs.
    pub fn is_usable_edge(&self, source: &str, target: &str) -> bool {
        is_usable_edge(source, target)
    }

    /// The `--convert-to` value for a pair, or `None` when unusable.
    pub fn convert_to_spec(&self, source: &str, target: &str) -> Option<String> {
        convert_to_spec(source, target)
    }

    /// Run one conversion with the built-in [`BoundedRunner`].
    pub fn convert(
        &self,
        request: &ConversionRequest<'_>,
    ) -> Result<ConversionOutcome, LibreOfficeError> {
        self.convert_with(&BoundedRunner, request)
    }

    /// Run one conversion with an injected process runner.
    ///
    /// Steps: validate the pair and the input, take the process-wide instance lock, create
    /// an isolated profile (macro security written before launch), convert into a private
    /// output directory inside that profile, remove the profile on every path, then accept
    /// only the exact expected file when it is non-empty.
    pub fn convert_with(
        &self,
        runner: &dyn ProcessRunner,
        request: &ConversionRequest<'_>,
    ) -> Result<ConversionOutcome, LibreOfficeError> {
        let source_ext = source_extension(request.source);
        let target = normalize_ext(request.target);
        let spec = convert_to_spec(&source_ext, &target).ok_or_else(|| {
            LibreOfficeError::UnsupportedPair {
                source: source_ext.clone(),
                target: target.clone(),
            }
        })?;

        if !self.soffice.is_file() {
            return Err(LibreOfficeError::NotInstalled(self.soffice.clone()));
        }
        if !request.source.is_file() {
            return Err(LibreOfficeError::InputMissing(request.source.to_path_buf()));
        }
        fs::create_dir_all(request.output_dir)?;

        let _instance: MutexGuard<'_, ()> = INSTANCE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let profile = new_profile_dir(&std::env::temp_dir())?;
        let _profile_guard = ProfileGuard(profile.clone());
        let private_out = profile.join("out");
        fs::create_dir_all(&private_out)?;

        let args = build_args(&profile, &private_out, request.source, &spec)?;
        let result = runner.run(
            &self.soffice,
            &args,
            Some(&profile),
            self.timeout,
            request.cancel,
        );

        let process = match result {
            Err(RunnerError::Cancelled) => return Err(LibreOfficeError::Cancelled),
            Err(RunnerError::TimedOut) => {
                return Err(LibreOfficeError::TimedOut {
                    seconds: self.timeout.as_secs(),
                })
            }
            Err(RunnerError::Spawn(err)) => return Err(LibreOfficeError::Spawn(err)),
            Ok(process) => process,
        };

        if !process.status.success() {
            let detail = if !process.stderr.trim().is_empty() {
                process.stderr.trim().to_string()
            } else {
                process.stdout.trim().to_string()
            };
            return Err(LibreOfficeError::Failed {
                exit_code: process.status.code(),
                detail,
            });
        }

        let file_name = expected_file_name(request.source, &target)?;
        let produced = private_out.join(&file_name);
        if !produced.is_file() {
            let mut found: Vec<String> = fs::read_dir(&private_out)?
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            found.sort();
            return Err(LibreOfficeError::MissingOutput {
                expected: produced,
                found,
            });
        }

        let bytes = fs::metadata(&produced)?.len();
        if bytes == 0 {
            return Err(LibreOfficeError::EmptyOutput(produced));
        }

        let destination = request.output_dir.join(&file_name);
        if destination.exists() {
            fs::remove_file(&destination)?;
        }
        if fs::rename(&produced, &destination).is_err() {
            fs::copy(&produced, &destination)?;
            fs::remove_file(&produced)?;
        }
        Ok(ConversionOutcome {
            output: destination,
            bytes,
        })
    }
}

/// `<source stem>.<target>`; the target is validated by the format table, so it can never
/// introduce a path separator.
fn expected_file_name(source: &Path, target: &str) -> Result<String, LibreOfficeError> {
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| LibreOfficeError::InvalidPath(source.to_path_buf()))?;
    Ok(format!("{stem}.{target}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Barrier;

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    /// Minimal temp dir: the crate's `tempfile` dev-dependency is unavailable when this
    /// file is compiled standalone.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "flip-lo-test-{tag}-{}-{sequence}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    /// Write an executable fake `soffice` script; `$LOG` is the args log path.
    fn fake_soffice(dir: &Path, log: &Path, body: &str) -> PathBuf {
        let script = format!("#!/bin/sh\nLOG={}\n{}\n", shell_quote(log), body);
        let path = dir.join("soffice");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Shared argument parsing preamble for the fake conversions.
    const FAKE_PARSE: &str = r#"
for a in "$@"; do printf '%s\n' "$a" >> "$LOG"; done
outdir=""; spec=""; src=""
while [ $# -gt 0 ]; do
  case "$1" in
    --outdir) outdir="$2"; shift 2 ;;
    --convert-to) spec="$2"; shift 2 ;;
    -env:*) shift ;;
    *) src="$1"; shift ;;
  esac
done
ext="${spec%%:*}"
base=$(basename "$src"); base="${base%.*}"
"#;

    fn success_body() -> String {
        format!("{FAKE_PARSE}\nprintf 'converted' > \"$outdir/$base.$ext\"\n")
    }

    fn request<'a>(
        source: &'a Path,
        target: &'a str,
        output_dir: &'a Path,
    ) -> ConversionRequest<'a> {
        ConversionRequest {
            source,
            target,
            output_dir,
            cancel: None,
        }
    }

    fn read_log(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn percent_decode(raw: &str) -> String {
        let bytes = raw.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    // ── format table ─────────────────────────────────────────────────────────

    #[test]
    fn normalize_ext_strips_dot_and_case() {
        assert_eq!(normalize_ext(" .DOCX "), "docx");
        assert_eq!(normalize_ext("Pdf"), "pdf");
        assert_eq!(normalize_ext(""), "");
    }

    #[test]
    fn engine_advertises_v104_source_target_matrix() {
        assert!(supports_pair("docx", "pdf"));
        assert!(supports_pair("xlsb", "pdf"));
        assert!(supports_pair("docx", "doc"));
        assert!(supports_pair("pub", "pdf"));
        // identity pairs are not edges
        assert!(!supports_pair("pdf", "pdf"));
        assert!(!supports_pair("docx", "docx"));
        // doc is a target only from docx
        assert!(!supports_pair("doc", "doc"));
        assert!(!supports_pair("pdf", "docx"));
        // not a LibreOffice source
        assert!(!supports_pair("epub", "pdf"));
    }

    #[test]
    fn usable_edge_follows_writer_calc_impress_families() {
        // Writer sources → Writer targets
        assert!(is_usable_edge("docx", "txt"));
        assert!(is_usable_edge("pages", "rtf"));
        assert!(is_usable_edge("wps", "odt"));
        // Calc sources → Calc targets, HTML, PDF
        assert!(is_usable_edge("xlsx", "ods"));
        assert!(is_usable_edge("csv", "html"));
        assert!(is_usable_edge("numbers", "pdf"));
        // Impress sources → Impress targets, PDF
        assert!(is_usable_edge("pptx", "odp"));
        assert!(is_usable_edge("key", "pdf"));
        // Cross-family is rejected
        assert!(!is_usable_edge("xlsx", "docx"));
        assert!(!is_usable_edge("pptx", "txt"));
        assert!(!is_usable_edge("ppt", "html"));
        assert!(!is_usable_edge("docx", "xlsx"));
        // Case and leading dots are normalized
        assert!(is_usable_edge(".DOCX", "PDF"));
    }

    #[test]
    fn convert_to_spec_uses_word97_filter_for_doc() {
        assert_eq!(
            convert_to_spec("docx", "doc").as_deref(),
            Some("doc:MS Word 97")
        );
        assert_eq!(convert_to_spec("docx", "pdf").as_deref(), Some("pdf"));
        assert_eq!(convert_to_spec("xlsx", "docx"), None);
    }

    // ── detection ───────────────────────────────────────────────────────────

    fn files(paths: &[&str]) -> HashSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn env_flag_accepts_same_values_as_the_crate() {
        for yes in ["1", "true", "TRUE", "yes", "on", " on "] {
            assert!(env_flag_enabled(Some(yes)), "{yes}");
        }
        for no in ["0", "false", "off", "", "no"] {
            assert!(!env_flag_enabled(Some(no)), "{no}");
        }
        assert!(!env_flag_enabled(None));
    }

    #[test]
    fn configured_path_wins_and_expands_tilde() {
        let existing = files(&["/Users/tester/Apps/soffice"]);
        let path = resolve_soffice(
            Some("~/Apps/soffice"),
            &|key| (key == "HOME").then(|| "/Users/tester".to_string()),
            &|candidate| existing.contains(candidate),
        );
        assert_eq!(path, Some(PathBuf::from("/Users/tester/Apps/soffice")));
    }

    #[test]
    fn app_bundle_precedes_homebrew_and_homebrew_is_the_fallback() {
        let all = files(&[APP_BUNDLE_SOFFICE, "/opt/homebrew/bin/soffice"]);
        assert_eq!(
            resolve_soffice(None, &|_| None, &|candidate| all.contains(candidate)),
            Some(PathBuf::from(APP_BUNDLE_SOFFICE))
        );

        let brew = files(&["/opt/homebrew/bin/soffice"]);
        assert_eq!(
            resolve_soffice(None, &|_| None, &|candidate| brew.contains(candidate)),
            Some(PathBuf::from("/opt/homebrew/bin/soffice"))
        );

        let usr_local = files(&["/usr/local/bin/soffice"]);
        assert_eq!(
            resolve_soffice(None, &|_| None, &|candidate| usr_local.contains(candidate)),
            Some(PathBuf::from("/usr/local/bin/soffice"))
        );
    }

    #[test]
    fn linux_system_paths_and_path_lookup_are_found_after_the_bundle() {
        // /usr/sbin/soffice (some distros) and a PATH-only install both resolve
        // when the app bundle and Homebrew are absent.
        let sbin = files(&["/usr/sbin/soffice"]);
        assert_eq!(
            resolve_soffice(None, &|_| None, &|candidate| sbin.contains(candidate)),
            Some(PathBuf::from("/usr/sbin/soffice"))
        );

        let on_path = files(&["/opt/tools/bin/soffice"]);
        let found = resolve_soffice(
            None,
            &|key| (key == "PATH").then(|| "/opt/tools/bin:/usr/bin".to_string()),
            &|candidate| on_path.contains(candidate),
        );
        assert_eq!(found, Some(PathBuf::from("/opt/tools/bin/soffice")));

        let libre_on_path = files(&["/opt/tools/bin/libreoffice"]);
        let found = resolve_soffice(
            None,
            &|key| (key == "PATH").then(|| "/opt/tools/bin".to_string()),
            &|candidate| libre_on_path.contains(candidate),
        );
        assert_eq!(found, Some(PathBuf::from("/opt/tools/bin/libreoffice")));
    }

    #[test]
    fn missing_configured_path_falls_through_to_autodetection() {
        let bundle = files(&[APP_BUNDLE_SOFFICE]);
        assert_eq!(
            resolve_soffice(Some("/nope/soffice"), &|_| None, &|c| bundle.contains(c)),
            Some(PathBuf::from(APP_BUNDLE_SOFFICE))
        );
    }

    #[test]
    fn disable_flag_and_none_override_hide_the_engine() {
        let all = files(&[APP_BUNDLE_SOFFICE]);

        let disabled = resolve_soffice(
            Some(APP_BUNDLE_SOFFICE),
            &|key| (key == "FLIP_DISABLE_LIBREOFFICE").then(|| "1".to_string()),
            &|candidate| all.contains(candidate),
        );
        assert_eq!(disabled, None);

        for sentinel in ["none", " DISABLED "] {
            let hidden = resolve_soffice(Some(sentinel), &|_| None, &|candidate| {
                all.contains(candidate)
            });
            assert_eq!(hidden, None, "{sentinel}");
        }
    }

    #[test]
    fn nothing_installed_resolves_to_none() {
        assert_eq!(resolve_soffice(None, &|_| None, &|_| false), None);
    }

    // ── profile and arguments ───────────────────────────────────────────────

    #[test]
    fn profiles_are_unique_exist_and_carry_macro_security() {
        let temp = TempDir::new("profiles");
        let first = new_profile_dir(temp.path()).unwrap();
        let second = new_profile_dir(temp.path()).unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        assert!(first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(PROFILE_PREFIX));

        for profile in [&first, &second] {
            let registry =
                fs::read_to_string(profile.join("user/registrymodifications.xcu")).unwrap();
            assert!(registry.contains("MacroSecurityLevel"));
            assert!(registry.contains("<value>3</value>"));
        }
    }

    #[test]
    fn file_uri_percent_encodes_and_keeps_separators() {
        assert_eq!(
            file_uri(Path::new("/tmp/Flip-LO-1")).unwrap(),
            "file:///tmp/Flip-LO-1/"
        );
        assert_eq!(
            file_uri(Path::new("/tmp/a b#c%")).unwrap(),
            "file:///tmp/a%20b%23c%25/"
        );
        assert_eq!(
            file_uri(Path::new("/tmp/città")).unwrap(),
            "file:///tmp/citt%C3%A0/"
        );
        assert!(matches!(
            file_uri(Path::new("relative")),
            Err(LibreOfficeError::InvalidPath(_))
        ));
    }

    #[test]
    fn args_are_individual_entries_with_profile_env_and_explicit_spec() {
        let profile = Path::new("/tmp/Flip-LO-args");
        let out = Path::new("/tmp/Flip-LO-args/out");
        let source = Path::new("/tmp/in folder/report.docx");
        let args = build_args(profile, out, source, "pdf").unwrap();

        assert_eq!(
            args[0],
            OsString::from("-env:UserInstallation=file:///tmp/Flip-LO-args/")
        );
        assert_eq!(
            args[1..5],
            [
                OsString::from("--headless"),
                OsString::from("--nologo"),
                OsString::from("--nodefault"),
                OsString::from("--norestore"),
            ]
        );
        assert_eq!(args[5], OsString::from("--convert-to"));
        assert_eq!(args[6], OsString::from("pdf"));
        assert_eq!(args[7], OsString::from("--outdir"));
        assert_eq!(args[8], OsString::from(out.as_os_str()));
        // The path with a space stays one argument, and is not embedded anywhere else.
        assert_eq!(args[9], OsString::from(source.as_os_str()));
        assert_eq!(args.len(), 10);
        assert_eq!(
            args.iter().filter(|arg| *arg == source.as_os_str()).count(),
            1
        );

        let doc_args = build_args(profile, out, source, "doc:MS Word 97").unwrap();
        assert_eq!(doc_args[6], OsString::from("doc:MS Word 97"));
    }

    // ── conversion against a fake soffice ─────────────────────────────────

    fn docx_source(dir: &Path) -> PathBuf {
        let path = dir.join("report.docx");
        fs::write(&path, b"PK fake docx").unwrap();
        path
    }

    #[test]
    fn successful_conversion_moves_only_the_expected_nonempty_file() {
        let temp = TempDir::new("success");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, &success_body());
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let engine = LibreOfficeEngine::new(&soffice);
        let outcome = engine
            .convert(&request(&source, "pdf", &staging))
            .expect("fake conversion succeeds");

        assert_eq!(outcome.output, staging.join("report.pdf"));
        assert_eq!(outcome.bytes, 9);
        assert_eq!(fs::read(&outcome.output).unwrap(), b"converted");
        let names: Vec<String> = fs::read_dir(&staging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["report.pdf".to_string()]);

        let args = read_log(&log);
        assert!(args
            .iter()
            .any(|arg| arg.starts_with("-env:UserInstallation=file://")));
        assert!(args.iter().any(|arg| arg == "--headless"));
        assert!(args.iter().any(|arg| arg == source.to_str().unwrap()));
    }

    #[test]
    fn each_invocation_uses_its_own_profile_and_removes_it() {
        let temp = TempDir::new("isolation");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, &success_body());
        let source = docx_source(temp.path());
        let engine = LibreOfficeEngine::new(&soffice);

        let first_staging = temp.path().join("staging-1");
        let second_staging = temp.path().join("staging-2");
        fs::create_dir_all(&first_staging).unwrap();
        fs::create_dir_all(&second_staging).unwrap();
        engine
            .convert(&request(&source, "pdf", &first_staging))
            .unwrap();
        engine
            .convert(&request(&source, "odt", &second_staging))
            .unwrap();

        let profiles: Vec<PathBuf> = read_log(&log)
            .into_iter()
            .filter_map(|arg| {
                arg.strip_prefix("-env:UserInstallation=file://")
                    .map(percent_decode)
            })
            .map(PathBuf::from)
            .collect();
        assert_eq!(profiles.len(), 2);
        assert_ne!(profiles[0], profiles[1], "profile must be per invocation");
        for profile in &profiles {
            assert!(
                !profile.exists(),
                "profile left behind: {}",
                profile.display()
            );
        }
    }

    fn failing_body() -> String {
        format!("{FAKE_PARSE}\necho 'boom: cannot load document' >&2\nexit 7\n")
    }

    #[test]
    fn nonzero_exit_is_an_explicit_failure_with_stderr() {
        let temp = TempDir::new("failure");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, &failing_body());
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let err = LibreOfficeEngine::new(&soffice)
            .convert(&request(&source, "pdf", &staging))
            .expect_err("exit 7 must fail");
        match err {
            LibreOfficeError::Failed { exit_code, detail } => {
                assert_eq!(exit_code, Some(7));
                assert!(detail.contains("boom"), "{detail}");
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(fs::read_dir(&staging).unwrap().next().is_none());
    }

    #[test]
    fn exit_zero_without_output_is_not_success() {
        let temp = TempDir::new("no-output");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, &format!("{FAKE_PARSE}\nexit 0\n"));
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let err = LibreOfficeEngine::new(&soffice)
            .convert(&request(&source, "pdf", &staging))
            .expect_err("no file must fail");
        assert!(
            matches!(err, LibreOfficeError::MissingOutput { .. }),
            "{err}"
        );
        assert!(fs::read_dir(&staging).unwrap().next().is_none());
    }

    #[test]
    fn empty_output_is_rejected() {
        let temp = TempDir::new("empty-output");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(
            temp.path(),
            &log,
            &format!("{FAKE_PARSE}\n: > \"$outdir/$base.$ext\"\n"),
        );
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let err = LibreOfficeEngine::new(&soffice)
            .convert(&request(&source, "pdf", &staging))
            .expect_err("empty file must fail");
        assert!(matches!(err, LibreOfficeError::EmptyOutput(_)), "{err}");
        assert!(fs::read_dir(&staging).unwrap().next().is_none());
    }

    #[test]
    fn unexpected_extension_is_reported_not_silently_published() {
        let temp = TempDir::new("wrong-ext");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(
            temp.path(),
            &log,
            &format!("{FAKE_PARSE}\nprintf 'x' > \"$outdir/random.bin\"\n"),
        );
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let err = LibreOfficeEngine::new(&soffice)
            .convert(&request(&source, "pdf", &staging))
            .expect_err("wrong file must fail");
        match err {
            LibreOfficeError::MissingOutput { found, .. } => {
                assert_eq!(found, vec!["random.bin".to_string()]);
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(fs::read_dir(&staging).unwrap().next().is_none());
    }

    #[test]
    fn unsupported_pair_fails_before_launching_soffice() {
        let temp = TempDir::new("unsupported");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, &success_body());
        let source = temp.path().join("sheet.xlsx");
        fs::write(&source, b"PK fake xlsx").unwrap();
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let err = LibreOfficeEngine::new(&soffice)
            .convert(&request(&source, "docx", &staging))
            .expect_err("sheet → writer must fail");
        assert!(
            matches!(err, LibreOfficeError::UnsupportedPair { .. }),
            "{err}"
        );
        assert!(!log.exists(), "soffice must not run for an unusable pair");
    }

    #[test]
    fn missing_input_and_missing_binary_are_named_errors() {
        let temp = TempDir::new("missing");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, &success_body());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let absent = temp.path().join("absent.docx");
        let err = LibreOfficeEngine::new(&soffice)
            .convert(&request(&absent, "pdf", &staging))
            .expect_err("missing input");
        assert!(matches!(err, LibreOfficeError::InputMissing(_)), "{err}");

        let source = docx_source(temp.path());
        let err = LibreOfficeEngine::new(temp.path().join("no-soffice"))
            .convert(&request(&source, "pdf", &staging))
            .expect_err("missing binary");
        assert!(matches!(err, LibreOfficeError::NotInstalled(_)), "{err}");
        assert!(!log.exists());
    }

    #[test]
    fn timeout_kills_the_process() {
        let temp = TempDir::new("timeout");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, "exec sleep 5\n");
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let engine = LibreOfficeEngine::new(&soffice).with_timeout(Duration::from_millis(300));
        let started = Instant::now();
        let err = engine
            .convert(&request(&source, "pdf", &staging))
            .expect_err("must time out");
        assert!(matches!(err, LibreOfficeError::TimedOut { .. }), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "timeout took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cancellation_kills_the_process() {
        let temp = TempDir::new("cancel");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, "exec sleep 5\n");
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::Relaxed);
        });

        let started = Instant::now();
        let err = LibreOfficeEngine::new(&soffice)
            .convert(&ConversionRequest {
                source: &source,
                target: "pdf",
                output_dir: &staging,
                cancel: Some(&cancel),
            })
            .expect_err("must be cancelled");
        canceller.join().unwrap();
        assert!(matches!(err, LibreOfficeError::Cancelled), "{err}");
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn pre_cancelled_flag_never_spawns_soffice() {
        let temp = TempDir::new("pre-cancel");
        let log = temp.path().join("args.log");
        let soffice = fake_soffice(temp.path(), &log, &success_body());
        let source = docx_source(temp.path());
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let cancel = Arc::new(AtomicBool::new(true));
        let err = LibreOfficeEngine::new(&soffice)
            .convert(&ConversionRequest {
                source: &source,
                target: "pdf",
                output_dir: &staging,
                cancel: Some(&cancel),
            })
            .expect_err("pre-cancelled");
        assert!(matches!(err, LibreOfficeError::Cancelled), "{err}");
        assert!(!log.exists());
    }

    #[test]
    fn conversions_are_serialized_because_libreoffice_is_single_instance() {
        let temp = TempDir::new("serial");
        let log = temp.path().join("args.log");
        let timing = temp.path().join("timing.log");
        let body = format!(
            "{FAKE_PARSE}\nprintf 'start\\n' >> {}\nsleep 0.2\nprintf 'end\\n' >> {}\nprintf 'x' > \"$outdir/$base.$ext\"\n",
            shell_quote(&timing),
            shell_quote(&timing)
        );
        let soffice = fake_soffice(temp.path(), &log, &body);
        let source = docx_source(temp.path());
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::new();
        for index in 0..2 {
            let soffice = soffice.clone();
            let source = source.clone();
            let staging = temp.path().join(format!("staging-{index}"));
            fs::create_dir_all(&staging).unwrap();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                LibreOfficeEngine::new(&soffice).convert(&request(&source, "pdf", &staging))
            }));
        }
        for handle in handles {
            handle.join().unwrap().unwrap();
        }

        let lines = read_log(&timing);
        assert_eq!(
            lines,
            vec![
                "start".to_string(),
                "end".to_string(),
                "start".to_string(),
                "end".to_string()
            ],
            "conversions overlapped: {lines:?}"
        );
    }

    #[test]
    #[ignore = "requires LibreOffice installed on this Mac"]
    fn real_csv_to_pdf_when_libreoffice_is_installed() {
        let Some(soffice) = detect_from_env(None) else {
            eprintln!("LibreOffice not installed, skipping");
            return;
        };
        let temp = TempDir::new("real");
        let source = temp.path().join("table.csv");
        fs::write(&source, b"name,value\nalpha,1\nbeta,2\n").unwrap();
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let outcome = LibreOfficeEngine::new(soffice)
            .with_timeout(Duration::from_secs(120))
            .convert(&request(&source, "pdf", &staging))
            .expect("real conversion");
        let bytes = fs::read(&outcome.output).unwrap();
        assert!(
            bytes.starts_with(b"%PDF"),
            "not a PDF: {:?}",
            &bytes[..8.min(bytes.len())]
        );
        assert!(outcome.bytes > 0);
    }
}
