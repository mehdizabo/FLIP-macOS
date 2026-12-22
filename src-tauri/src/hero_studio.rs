//! Hero Studio tool integration.
//!
//! Hero Studio retargets Mixamo-style animation clips onto the Hero character
//! (or converts static OBJ meshes) with a Blender worker script. This module
//! owns the Rust side of that workflow:
//!
//! * [`hero_run`] validates a job from the UI, translates it into the job
//!   format the bundled `worker.py` already understands, runs Blender
//!   (`--disable-autoexec --background --python-exit-code`) and resolves with a
//!   per-file summary. Only one job runs at a time.
//! * [`hero_cancel`] supervises cancellation: it signals the Blender process
//!   group, waits for a grace period and then force-kills it.
//!
//! Progress is streamed as `hero-progress` events, parsed from the worker's own
//! `HERO_START`, `OK`, `ERROR` and `Skipped:` lines. Nothing here builds a
//! shell string: Blender is spawned with an explicit argv, and the worker is
//! handed a JSON job file.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

/// Blender executable used to run the worker script.
pub const BLENDER_EXECUTABLE: &str = "/Applications/Blender.app/Contents/MacOS/Blender";

/// Resolve the Blender executable for this platform.
///
/// macOS: the app bundle path ([`BLENDER_EXECUTABLE`]). Linux:
/// `BLENDER_EXECUTABLE` env override → `/usr/bin/blender` → `/usr/local/bin/blender`
/// → `PATH` lookup. Falls back to the macOS bundle path when nothing is found, so
/// callers can still report it (and the run fails with a clear "not found" error).
pub fn resolve_blender_executable() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        PathBuf::from(BLENDER_EXECUTABLE)
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(override_path) = std::env::var("BLENDER_EXECUTABLE") {
            let trimmed = override_path.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        for candidate in ["/usr/bin/blender", "/usr/local/bin/blender"] {
            let path = PathBuf::from(candidate);
            if path.is_file() {
                return path;
            }
        }
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("blender");
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        PathBuf::from(BLENDER_EXECUTABLE)
    }
}

/// Worker script inside the bundle resources (`hero-studio/worker.py`).
pub const WORKER_RESOURCE: &str = "hero-studio/worker.py";

/// Event emitted while a job runs, with `{completed, total, message}`.
pub const HERO_PROGRESS_EVENT: &str = "hero-progress";

/// Message returned when the user cancels a running job.
pub const CANCELLED_MESSAGE: &str = "Hero Studio conversion was cancelled";

/// Characters of Blender output kept in an error message.
const DIAGNOSTIC_CHARS: usize = 4000;

/// Lines of Blender output kept for diagnostics.
const DIAGNOSTIC_LINES: usize = 40;

/// Cancellation grace: poll every 100 ms for up to 2 s before SIGKILL.
const CANCEL_GRACE_STEPS: u32 = 20;
const CANCEL_GRACE_STEP: Duration = Duration::from_millis(100);

/// Output formats the worker can export for an animated (motion) job.
pub const MOTION_OUTPUT_FORMATS: [&str; 3] = ["blend", "glb", "fbx"];

/// Output formats the worker can export for a static mesh job.
pub const STATIC_OUTPUT_FORMATS: [&str; 4] = ["blend", "glb", "fbx", "obj"];

/// Input formats accepted for a motion job (the worker imports them).
pub const MOTION_INPUT_EXTS: [&str; 3] = ["fbx", "gltf", "glb"];

/// Input formats accepted for a static job.
pub const STATIC_INPUT_EXTS: [&str; 1] = ["obj"];

/// Character base formats the worker can open for a motion job.
pub const BASE_EXTS: [&str; 4] = ["blend", "fbx", "gltf", "glb"];

// ---------------------------------------------------------------------------
// Wire types

/// Job sent by the UI: `{job: {...}}` on `hero_run`.
///
/// `files` are absolute source paths. `format` is optional and lowercase
/// (`blend`, `glb`, `fbx`, `obj`); when absent the worker exports `.blend`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeroJob {
    pub base: String,
    pub input: String,
    pub output: String,
    pub files: Vec<String>,
    pub fps: u32,
    pub first: u32,
    pub scale: f64,
    pub leaf: bool,
    #[serde(rename = "static")]
    pub r#static: bool,
    pub pose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

/// Result of a finished job, serialized as
/// `{succeeded, failed, skipped, output}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeroRunSummary {
    pub succeeded: u32,
    pub failed: u32,
    pub skipped: u32,
    pub output: String,
}

/// Payload of one `hero-progress` event, serialized as
/// `{completed, total, message}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeroProgress {
    pub completed: u32,
    pub total: u32,
    pub message: String,
}

/// The job format `worker.py` reads from its `--job` JSON file.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct WorkerJob {
    base: String,
    input: String,
    output: String,
    /// Relative source path → relative output path, both with `/` separators.
    files: BTreeMap<String, String>,
    fps: u32,
    first: u32,
    scale: f64,
    leaf: bool,
    #[serde(rename = "static")]
    r#static: bool,
    pose: String,
    /// Resolved output format; the worker validates it and keeps the target
    /// suffix in step with the file map.
    format: String,
}

/// A validated job, ready to be written for the worker.
#[derive(Debug, Clone, PartialEq)]
struct PreparedJob {
    worker_job: WorkerJob,
    total: u32,
}

// ---------------------------------------------------------------------------
// Process state

/// Per-process job slot: one Hero Studio conversion at a time.
#[derive(Debug, Default)]
pub struct HeroStudioState {
    slot: Mutex<Option<RunningJob>>,
}

impl HeroStudioState {
    /// The running job, if any.
    fn running(&self) -> Option<RunningJob> {
        self.slot.lock().ok().and_then(|slot| slot.clone())
    }

    /// Claim the single job slot, or fail when a conversion is already running.
    fn begin(&self) -> Result<HeroJobGuard<'_>, String> {
        let mut slot = self
            .slot
            .lock()
            .map_err(|_| "Hero Studio job state is poisoned".to_string())?;
        if slot.is_some() {
            return Err(
                "A Hero Studio conversion is already running; wait for it to finish".to_string(),
            );
        }
        let handle = RunningJob::default();
        *slot = Some(handle.clone());
        Ok(HeroJobGuard {
            state: self,
            handle,
        })
    }
}

/// Shared handles of the job currently in the slot.
#[derive(Debug, Clone, Default)]
struct RunningJob {
    /// Blender process id (also its process group) once spawned.
    pid: Arc<Mutex<Option<u32>>>,
    /// Set by `hero_cancel`; the worker loop stops at the next opportunity.
    cancelled: Arc<AtomicBool>,
    /// Set when the Blender child has been reaped (or the slot released).
    finished: Arc<AtomicBool>,
}

/// Releases the job slot when the conversion finishes, fails or panics.
struct HeroJobGuard<'a> {
    state: &'a HeroStudioState,
    handle: RunningJob,
}

impl HeroJobGuard<'_> {
    fn handle(&self) -> &RunningJob {
        &self.handle
    }
}

impl Drop for HeroJobGuard<'_> {
    fn drop(&mut self) {
        self.handle.finished.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.state.slot.lock() {
            *slot = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Commands

/// Run one Hero Studio job and stream progress to the UI.
///
/// Validation errors are returned before any process starts. The Blender run
/// happens on a blocking thread so the webview stays responsive.
#[tauri::command]
pub async fn hero_run(
    app: AppHandle,
    state: State<'_, HeroStudioState>,
    job: HeroJob,
) -> Result<HeroRunSummary, String> {
    let prepared = prepare_job(&job)?;
    let worker = worker_script_path(&app)?;
    let guard = state.begin()?;
    let handle = guard.handle().clone();
    let app_for_emit = app.clone();

    let outcome = tokio::task::spawn_blocking(move || {
        run_job_blocking(
            &prepared,
            &worker,
            &resolve_blender_executable(),
            &handle,
            &|progress| {
                let _ = app_for_emit.emit(HERO_PROGRESS_EVENT, progress);
            },
        )
    })
    .await
    .map_err(|join| format!("Hero Studio conversion task failed: {join}"))?;
    drop(guard);
    outcome
}

/// Cancel the running conversion: SIGTERM to Blender's process group, then
/// SIGKILL after a two second grace period. Does nothing when idle.
#[tauri::command]
pub async fn hero_cancel(state: State<'_, HeroStudioState>) -> Result<(), String> {
    let Some(handle) = state.running() else {
        return Ok(());
    };
    signal_cancel(&handle);
    for _ in 0..CANCEL_GRACE_STEPS {
        if handle.finished.load(Ordering::SeqCst) {
            return Ok(());
        }
        tokio::time::sleep(CANCEL_GRACE_STEP).await;
    }
    if let Some(pid) = handle.pid.lock().ok().and_then(|pid| *pid) {
        force_kill(pid);
    }
    Ok(())
}

/// Ask the running job to stop and terminate its Blender process group.
fn signal_cancel(running: &RunningJob) {
    running.cancelled.store(true, Ordering::SeqCst);
    if let Some(pid) = running.pid.lock().ok().and_then(|pid| *pid) {
        terminate(pid);
    }
}

// ---------------------------------------------------------------------------
// Worker script lookup

/// Path of the bundled worker script, or the repo checkout in debug builds.
fn worker_script_path(app: &AppHandle) -> Result<PathBuf, String> {
    #[cfg(debug_assertions)]
    if let Some(path) = dev_worker_path() {
        return Ok(path);
    }
    app.path()
        .resolve(WORKER_RESOURCE, tauri::path::BaseDirectory::Resource)
        .map_err(|err| format!("Hero Studio worker resources are missing from this build: {err}"))
}

/// Development-only checkout path. `CARGO_MANIFEST_DIR` is compiled in only for
/// debug builds, so a release binary never embeds the build machine's paths.
#[cfg(debug_assertions)]
fn dev_worker_candidate() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("tools")
        .join("hero-studio")
        .join("worker.py")
}

#[cfg(debug_assertions)]
fn dev_worker_path() -> Option<PathBuf> {
    let path = dev_worker_candidate();
    path.canonicalize().ok().filter(|path| path.is_file())
}

// ---------------------------------------------------------------------------
// Job validation and translation

/// Output formats accepted for a job: a static mesh can also export OBJ.
fn output_formats(is_static: bool) -> &'static [&'static str] {
    if is_static {
        &STATIC_OUTPUT_FORMATS
    } else {
        &MOTION_OUTPUT_FORMATS
    }
}

/// Input formats accepted for a job: only a static mesh takes OBJ sources.
fn input_formats(is_static: bool) -> &'static [&'static str] {
    if is_static {
        &STATIC_INPUT_EXTS
    } else {
        &MOTION_INPUT_EXTS
    }
}

/// Whether `path` carries one of the `allowed` extensions (case-insensitive).
fn has_extension(path: &Path, allowed: &[&str]) -> bool {
    path.extension().is_some_and(|ext| {
        let ext = ext.to_string_lossy();
        allowed
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
    })
}

/// An absolute path that is not the filesystem root.
fn is_usable_absolute(path: &Path) -> bool {
    path.is_absolute() && path.file_name().is_some()
}

/// Relative path with `/` separators, as the worker's file map keys expect.
fn slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn input_format_error(path: &Path, is_static: bool) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    if is_static {
        format!("Unsupported input format for {name}: a static job converts OBJ meshes")
    } else {
        format!("Unsupported input format for {name}: expected FBX, glTF or GLB")
    }
}

fn output_format_error(format: &str, is_static: bool) -> String {
    format!(
        "Unsupported output format '{format}': expected {}",
        output_formats(is_static).join(", ")
    )
}

/// Reject settings the worker cannot honour before touching the filesystem.
fn validate_settings(job: &HeroJob) -> Result<(), String> {
    if job.files.is_empty()
        || !(1..=240).contains(&job.fps)
        || !(job.scale.is_finite() && (0.001..=1000.0).contains(&job.scale))
        || job.first > 10_000
    {
        return Err("Check the selection, FPS, scale and start frame".to_string());
    }
    Ok(())
}

/// The job's base, input and output paths, once checked to be usable.
struct JobPaths {
    base: PathBuf,
    input: PathBuf,
    output: PathBuf,
}

fn validate_paths(job: &HeroJob) -> Result<JobPaths, String> {
    let paths = JobPaths {
        base: PathBuf::from(&job.base),
        input: PathBuf::from(&job.input),
        output: PathBuf::from(&job.output),
    };
    if (!job.r#static && !is_usable_absolute(&paths.base))
        || !is_usable_absolute(&paths.input)
        || !is_usable_absolute(&paths.output)
    {
        return Err("Check the file paths".to_string());
    }

    if !paths.input.is_dir() {
        return Err(format!(
            "Input folder unavailable: {}",
            paths.input.display()
        ));
    }
    let output_unavailable = || format!("Output folder unavailable: {}", paths.output.display());
    match fs::metadata(&paths.output) {
        Ok(metadata) if !metadata.is_dir() => return Err(output_unavailable()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(output_unavailable()),
    }

    if !job.r#static {
        if !has_extension(&paths.base, &BASE_EXTS) {
            return Err("Check the file paths".to_string());
        }
        if !paths.base.is_file() {
            return Err(format!(
                "Character file unavailable: {}",
                paths.base.display()
            ));
        }
    }
    Ok(paths)
}

/// Resolve the requested output format and check the workflow accepts it.
fn resolve_format(job: &HeroJob) -> Result<String, String> {
    let format = job
        .format
        .as_deref()
        .unwrap_or("blend")
        .to_ascii_lowercase();
    if !output_formats(job.r#static).contains(&format.as_str()) {
        return Err(output_format_error(&format, job.r#static));
    }
    Ok(format)
}

/// Map each absolute source to its relative output path for the worker.
fn build_file_map(
    job: &HeroJob,
    input: &Path,
    format: &str,
) -> Result<(BTreeMap<String, String>, u32), String> {
    let accepted = input_formats(job.r#static);
    let mut files = BTreeMap::new();
    let mut destinations = HashSet::new();
    for raw in &job.files {
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(format!("Hero Studio needs an absolute path: {raw}"));
        }
        if !path.is_file() {
            return Err(format!("Input file unavailable: {raw}"));
        }
        if !has_extension(&path, accepted) {
            return Err(input_format_error(&path, job.r#static));
        }
        let relative = path
            .strip_prefix(input)
            .map_err(|_| format!("Input file is outside the input folder: {raw}"))?;
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(format!("Input file is outside the input folder: {raw}"));
        }
        let source = slash_path(relative);
        let destination = slash_path(&relative.with_extension(format));
        if !destinations.insert(destination.clone()) {
            return Err(format!("Invalid path or duplicate name: {destination}"));
        }
        if files.insert(source.clone(), destination).is_some() {
            return Err(format!("Invalid path or duplicate name: {source}"));
        }
    }

    let total = u32::try_from(files.len())
        .map_err(|_| "Too many files for one Hero Studio job".to_string())?;
    Ok((files, total))
}

/// Validate the UI job and translate it into the worker's job format.
///
/// The worker reads a map of relative source → relative output paths while the
/// UI sends absolute sources; subfolders are preserved and the output extension
/// comes from `format` (default `blend`).
fn prepare_job(job: &HeroJob) -> Result<PreparedJob, String> {
    validate_settings(job)?;
    let paths = validate_paths(job)?;
    let format = resolve_format(job)?;
    let (files, total) = build_file_map(job, &paths.input, &format)?;
    Ok(PreparedJob {
        worker_job: WorkerJob {
            base: job.base.clone(),
            input: job.input.clone(),
            output: job.output.clone(),
            files,
            fps: job.fps,
            first: job.first,
            scale: job.scale,
            leaf: job.leaf,
            r#static: job.r#static,
            pose: if job.pose.trim().is_empty() {
                "auto".to_string()
            } else {
                job.pose.clone()
            },
            format,
        },
        total,
    })
}

// ---------------------------------------------------------------------------
// Running Blender

/// The exact argv handed to Blender. `--disable-autoexec` refuses scripts
/// embedded in opened files, `--background` runs without a UI and
/// `--python-exit-code 1` turns a worker exception into a failed process.
fn build_command(blender: &Path, worker: &Path, job_file: &Path) -> Command {
    let mut command = Command::new(blender);
    command
        .arg("--disable-autoexec")
        .arg("--background")
        .arg("--python-exit-code")
        .arg("1")
        .arg("--python")
        .arg(worker)
        .arg("--")
        .arg("--job")
        .arg(job_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Give Blender its own process group so a cancel reaches every child
        // it starts (and never the FLIP process itself).
        command.process_group(0);
    }
    command
}

/// One recognised worker line.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HeroEvent {
    Started(String),
    Succeeded(String),
    Failed(String),
    Skipped(String),
}

/// Parse the worker's progress lines, ignoring Blender noise.
fn parse_hero_line(line: &str) -> Option<HeroEvent> {
    if let Some(rest) = line.strip_prefix("HERO_START ") {
        let name = rest.trim();
        return (!name.is_empty()).then(|| HeroEvent::Started(name.to_string()));
    }
    if let Some(rest) = line.strip_prefix("OK ") {
        let target = rest.split(" | ").next().unwrap_or(rest).trim();
        return (!target.is_empty()).then(|| HeroEvent::Succeeded(target.to_string()));
    }
    if let Some(rest) = line.strip_prefix("ERROR ") {
        let detail = rest.trim();
        return (!detail.is_empty()).then(|| HeroEvent::Failed(detail.to_string()));
    }
    if let Some(rest) = line.strip_prefix("Skipped:") {
        let target = rest.trim();
        return (!target.is_empty()).then(|| HeroEvent::Skipped(target.to_string()));
    }
    None
}

/// Human-readable progress message for one worker line.
fn progress_message(event: &HeroEvent) -> String {
    match event {
        HeroEvent::Started(name) => format!("Converting {name}"),
        HeroEvent::Succeeded(target) => format!("Converted {target}"),
        HeroEvent::Failed(detail) => format!("Failed {detail}"),
        HeroEvent::Skipped(target) => format!("Skipped {target}"),
    }
}

/// Keep the last `keep` non-empty lines of a stream.
fn tail_lines(stream: impl Read, keep: usize) -> String {
    let mut lines = VecDeque::new();
    for chunk in BufReader::new(stream).split(b'\n') {
        let Ok(bytes) = chunk else { break };
        let line = String::from_utf8_lossy(&bytes).trim().to_string();
        if line.is_empty() {
            continue;
        }
        if lines.len() == keep {
            lines.pop_front();
        }
        lines.push_back(line);
    }
    lines.into_iter().collect::<Vec<_>>().join("\n")
}

fn remember(recent: &mut VecDeque<String>, line: &str) {
    let line = line.trim_end();
    if line.is_empty() {
        return;
    }
    if recent.len() == DIAGNOSTIC_LINES {
        recent.pop_front();
    }
    recent.push_back(line.to_string());
}

/// Combine the last stdout lines with the stderr tail, bounded.
fn diagnostics(recent: &VecDeque<String>, stderr: &str) -> String {
    let mut text = recent.iter().cloned().collect::<Vec<_>>().join("\n");
    if !stderr.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(stderr);
    }
    crate::mesh_studio::bounded_tail(&text, DIAGNOSTIC_CHARS)
}

/// Sets `finished` when the run scope ends, however it ends.
struct FinishGuard<'a>(&'a RunningJob);

impl Drop for FinishGuard<'_> {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::SeqCst);
    }
}

/// Run the worker with Blender and collect the per-file outcome.
///
/// A non-zero Blender exit is only an error when no file reported a failure:
/// the worker deliberately exits non-zero after `ERROR` lines, and that
/// summary is still returned.
fn run_job_blocking<F: Fn(HeroProgress)>(
    prepared: &PreparedJob,
    worker_script: &Path,
    blender: &Path,
    running: &RunningJob,
    emit: &F,
) -> Result<HeroRunSummary, String> {
    if !blender.is_file() {
        return Err(format!(
            "Blender was not found at {}. Install Blender to convert Hero Studio clips.",
            blender.display()
        ));
    }
    if !worker_script.is_file() {
        return Err(format!(
            "The Hero Studio worker script is missing: {}",
            worker_script.display()
        ));
    }
    if running.cancelled.load(Ordering::SeqCst) {
        return Err(CANCELLED_MESSAGE.to_string());
    }

    let staging = StagingDir::new()?;
    let worker_copy = staging.path().join("worker.py");
    fs::copy(worker_script, &worker_copy)
        .map_err(|error| format!("Cannot prepare the Hero Studio worker: {error}"))?;
    let job_file = staging.path().join("job.json");
    let raw = serde_json::to_vec(&prepared.worker_job)
        .map_err(|error| format!("Cannot encode the Hero Studio job: {error}"))?;
    fs::write(&job_file, raw)
        .map_err(|error| format!("Cannot write the Hero Studio job: {error}"))?;

    let mut child = build_command(blender, &worker_copy, &job_file)
        .spawn()
        .map_err(|error| format!("Could not start Blender: {error}"))?;
    let pid = child.id();
    if let Ok(mut slot) = running.pid.lock() {
        *slot = Some(pid);
    }
    let _finish = FinishGuard(running);
    if running.cancelled.load(Ordering::SeqCst) {
        terminate(pid);
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Cannot read Blender output".to_string())?;
    let stderr_thread = child
        .stderr
        .take()
        .map(|stderr| std::thread::spawn(move || tail_lines(stderr, DIAGNOSTIC_LINES)));

    let mut succeeded = 0u32;
    let mut failed = 0u32;
    let mut skipped = 0u32;
    let mut recent = VecDeque::new();
    for chunk in BufReader::new(stdout).split(b'\n') {
        let Ok(bytes) = chunk else { break };
        let line = String::from_utf8_lossy(&bytes)
            .trim_end_matches('\r')
            .to_string();
        remember(&mut recent, &line);
        let Some(event) = parse_hero_line(&line) else {
            continue;
        };
        match &event {
            HeroEvent::Started(_) => {}
            HeroEvent::Succeeded(_) => succeeded = succeeded.saturating_add(1),
            HeroEvent::Failed(_) => failed = failed.saturating_add(1),
            HeroEvent::Skipped(_) => skipped = skipped.saturating_add(1),
        }
        emit(HeroProgress {
            completed: succeeded.saturating_add(failed).saturating_add(skipped),
            total: prepared.total,
            message: progress_message(&event),
        });
    }

    let status = child
        .wait()
        .map_err(|error| format!("Cannot wait for Blender: {error}"))?;
    let stderr = stderr_thread
        .map(|thread| thread.join().unwrap_or_default())
        .unwrap_or_default();

    if running.cancelled.load(Ordering::SeqCst) {
        return Err(CANCELLED_MESSAGE.to_string());
    }
    if !status.success() && failed == 0 {
        let log = diagnostics(&recent, &stderr);
        return Err(format!(
            "Blender could not convert the Hero Studio clips ({status}).{}",
            if log.is_empty() {
                String::new()
            } else {
                format!(" {log}")
            }
        ));
    }
    Ok(HeroRunSummary {
        succeeded,
        failed,
        skipped,
        output: prepared.worker_job.output.clone(),
    })
}

/// Temporary directory holding the worker copy and the job file.
struct StagingDir(PathBuf);

impl StagingDir {
    fn new() -> Result<Self, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("hero-studio-{}-{counter}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|error| format!("Cannot create the Hero Studio staging folder: {error}"))?;
        Ok(StagingDir(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Signals

#[cfg(unix)]
fn signal_group(pid: u32, signal: libc::c_int) {
    if let Ok(raw) = libc::pid_t::try_from(pid) {
        // SAFETY: `kill` only reads its integer arguments. A negative pid
        // targets the process group led by the Blender child (it was spawned
        // with `process_group(0)`), never this process.
        unsafe {
            libc::kill(-raw, signal);
        }
    }
}

#[cfg(unix)]
fn terminate(pid: u32) {
    signal_group(pid, libc::SIGTERM);
}

#[cfg(unix)]
fn force_kill(pid: u32) {
    signal_group(pid, libc::SIGKILL);
}

#[cfg(not(unix))]
fn terminate(_pid: u32) {}

#[cfg(not(unix))]
fn force_kill(_pid: u32) {}

// ---------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[cfg(unix)]
    fn write_script(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;
        write_file(path, contents);
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// A valid motion job rooted in a fresh temp directory.
    fn sample_job(root: &Path) -> HeroJob {
        let input = root.join("in");
        let output = root.join("out");
        let base = root.join("hero.blend");
        write_file(&base, "blend");
        write_file(&input.join("idle.fbx"), "fbx");
        write_file(&input.join("walk/run.fbx"), "fbx");
        HeroJob {
            base: base.to_string_lossy().into_owned(),
            input: input.to_string_lossy().into_owned(),
            output: output.to_string_lossy().into_owned(),
            files: vec![
                input.join("idle.fbx").to_string_lossy().into_owned(),
                input.join("walk/run.fbx").to_string_lossy().into_owned(),
            ],
            fps: 60,
            first: 1,
            scale: 1.0,
            leaf: false,
            r#static: false,
            pose: "auto".to_string(),
            format: None,
        }
    }

    #[test]
    fn job_validation_rejects_out_of_range_settings() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());
        assert!(prepare_job(&job).is_ok());

        for mutate in [
            |job: &mut HeroJob| job.fps = 0,
            |job: &mut HeroJob| job.fps = 241,
            |job: &mut HeroJob| job.scale = 0.0,
            |job: &mut HeroJob| job.scale = 1000.5,
            |job: &mut HeroJob| job.scale = f64::NAN,
            |job: &mut HeroJob| job.first = 10_001,
            |job: &mut HeroJob| job.files.clear(),
        ] {
            let mut bad = job.clone();
            mutate(&mut bad);
            assert!(
                prepare_job(&bad)
                    .unwrap_err()
                    .contains("Check the selection"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn paths_must_be_absolute_and_existing() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());

        for mutate in [
            |job: &mut HeroJob| job.base = "hero.blend".to_string(),
            |job: &mut HeroJob| job.input = "in".to_string(),
            |job: &mut HeroJob| job.output = "out".to_string(),
            |job: &mut HeroJob| job.base = "/".to_string(),
        ] {
            let mut bad = job.clone();
            mutate(&mut bad);
            assert_eq!(prepare_job(&bad).unwrap_err(), "Check the file paths");
        }

        let mut missing_input = job.clone();
        missing_input.input = root.path().join("gone").to_string_lossy().into_owned();
        assert!(prepare_job(&missing_input)
            .unwrap_err()
            .contains("Input folder unavailable"));

        let mut missing_base = job.clone();
        missing_base.base = root
            .path()
            .join("gone.blend")
            .to_string_lossy()
            .into_owned();
        assert!(prepare_job(&missing_base)
            .unwrap_err()
            .contains("Character file unavailable"));

        // Static conversion needs no character file.
        write_file(&root.path().join("in/mesh.obj"), "obj");
        let mut static_job = job.clone();
        static_job.r#static = true;
        static_job.base.clear();
        static_job.files = vec![root
            .path()
            .join("in/mesh.obj")
            .to_string_lossy()
            .into_owned()];
        static_job.format = Some("obj".to_string());
        assert!(prepare_job(&static_job).is_ok());
    }

    #[test]
    fn files_must_be_absolute_files_inside_the_input_folder() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());

        let mut relative = job.clone();
        relative.files = vec!["idle.fbx".to_string()];
        assert!(prepare_job(&relative)
            .unwrap_err()
            .contains("absolute path"));

        let mut missing = job.clone();
        missing.files = vec![root
            .path()
            .join("in/gone.fbx")
            .to_string_lossy()
            .into_owned()];
        assert!(prepare_job(&missing)
            .unwrap_err()
            .contains("Input file unavailable"));

        write_file(&root.path().join("elsewhere.fbx"), "fbx");
        let mut outside = job.clone();
        outside.files = vec![root
            .path()
            .join("elsewhere.fbx")
            .to_string_lossy()
            .into_owned()];
        assert!(prepare_job(&outside)
            .unwrap_err()
            .contains("outside the input folder"));

        let mut escape = job.clone();
        escape.files = vec![root
            .path()
            .join("in/../elsewhere.fbx")
            .to_string_lossy()
            .into_owned()];
        assert!(prepare_job(&escape)
            .unwrap_err()
            .contains("outside the input folder"));

        let mut wrong_format = job.clone();
        wrong_format.files = vec![root
            .path()
            .join("hero.blend")
            .to_string_lossy()
            .into_owned()];
        assert!(prepare_job(&wrong_format)
            .unwrap_err()
            .contains("expected FBX, glTF or GLB"));
    }

    #[test]
    fn job_is_translated_to_the_worker_file_map() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());

        let prepared = prepare_job(&job).unwrap();
        assert_eq!(prepared.total, 2);
        assert_eq!(prepared.worker_job.output, job.output);
        let value = serde_json::to_value(&prepared.worker_job).unwrap();
        assert_eq!(value["files"]["idle.fbx"], "idle.blend");
        assert_eq!(value["files"]["walk/run.fbx"], "walk/run.blend");
        assert_eq!(value["base"], job.base);
        assert_eq!(value["input"], job.input);
        assert_eq!(value["output"], job.output);
        assert_eq!(value["fps"], 60);
        assert_eq!(value["first"], 1);
        assert_eq!(value["scale"], 1.0);
        assert_eq!(value["leaf"], false);
        assert_eq!(value["static"], false);
        assert_eq!(value["pose"], "auto");
        assert_eq!(value["format"], "blend");

        let mut glb = job.clone();
        glb.format = Some("GLB".to_string());
        let prepared = prepare_job(&glb).unwrap();
        let value = serde_json::to_value(&prepared.worker_job).unwrap();
        assert_eq!(value["files"]["idle.fbx"], "idle.glb");
        assert_eq!(value["files"]["walk/run.fbx"], "walk/run.glb");
        assert_eq!(value["format"], "glb");
    }

    #[test]
    fn format_is_checked_against_the_workflow_and_sources() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());

        for format in ["obj", "stl", ""] {
            let mut bad = job.clone();
            bad.format = Some(format.to_string());
            assert!(prepare_job(&bad).unwrap_err().contains("output format"));
        }
        for format in ["blend", "glb", "fbx"] {
            let mut good = job.clone();
            good.format = Some(format.to_string());
            assert_eq!(
                prepare_job(&good).unwrap().worker_job.files["idle.fbx"],
                format!("idle.{format}")
            );
        }

        // A static job accepts only OBJ sources, and OBJ output only there.
        let mut static_job = job.clone();
        static_job.r#static = true;
        static_job.format = Some("obj".to_string());
        assert!(prepare_job(&static_job).unwrap_err().contains("OBJ"));

        write_file(&root.path().join("in/mesh.obj"), "obj");
        static_job.files = vec![root
            .path()
            .join("in/mesh.obj")
            .to_string_lossy()
            .into_owned()];
        assert!(prepare_job(&static_job).is_ok());
    }

    #[test]
    fn duplicate_output_names_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("in");
        let base = root.path().join("hero.blend");
        write_file(&base, "blend");
        write_file(&input.join("a.fbx"), "fbx");
        write_file(&input.join("a.glb"), "glb");
        let job = HeroJob {
            base: base.to_string_lossy().into_owned(),
            input: input.to_string_lossy().into_owned(),
            output: root.path().join("out").to_string_lossy().into_owned(),
            files: vec![
                input.join("a.fbx").to_string_lossy().into_owned(),
                input.join("a.glb").to_string_lossy().into_owned(),
            ],
            fps: 60,
            first: 1,
            scale: 1.0,
            leaf: false,
            r#static: false,
            pose: "auto".to_string(),
            format: None,
        };
        assert!(prepare_job(&job).unwrap_err().contains("duplicate name"));
    }

    #[test]
    fn worker_lines_are_parsed_and_ignored_when_unknown() {
        assert_eq!(
            parse_hero_line("HERO_START Hero_01.blend"),
            Some(HeroEvent::Started("Hero_01.blend".into()))
        );
        assert_eq!(
            parse_hero_line("OK /out/Hero_01.blend | 1–40 | 0.650s | motion 0.1200 m"),
            Some(HeroEvent::Succeeded("/out/Hero_01.blend".into()))
        );
        assert_eq!(
            parse_hero_line("ERROR /in/x.fbx boom"),
            Some(HeroEvent::Failed("/in/x.fbx boom".into()))
        );
        assert_eq!(
            parse_hero_line("Skipped: /out/x.blend"),
            Some(HeroEvent::Skipped("/out/x.blend".into()))
        );
        for line in [
            "Blender 5.2",
            "POSE Character T · motion A · mode auto",
            "HERO_START ",
            "OK ",
        ] {
            assert_eq!(parse_hero_line(line), None, "{line}");
        }
    }

    #[test]
    fn progress_messages_describe_each_line() {
        assert_eq!(
            progress_message(&HeroEvent::Started("a.blend".into())),
            "Converting a.blend"
        );
        assert_eq!(
            progress_message(&HeroEvent::Succeeded("/out/a.blend".into())),
            "Converted /out/a.blend"
        );
        assert_eq!(
            progress_message(&HeroEvent::Failed("/in/a.fbx boom".into())),
            "Failed /in/a.fbx boom"
        );
        assert_eq!(
            progress_message(&HeroEvent::Skipped("/out/b.blend".into())),
            "Skipped /out/b.blend"
        );
    }

    #[test]
    fn blender_command_is_explicit_and_never_a_shell_string() {
        let blender = Path::new(BLENDER_EXECUTABLE);
        let command = build_command(
            blender,
            Path::new("/tmp/w/worker.py"),
            Path::new("/tmp/w/job.json"),
        );
        assert_eq!(command.get_program(), blender.as_os_str());
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--disable-autoexec",
                "--background",
                "--python-exit-code",
                "1",
                "--python",
                "/tmp/w/worker.py",
                "--",
                "--job",
                "/tmp/w/job.json",
            ]
        );
    }

    #[test]
    fn single_job_slot_is_exclusive_and_released_on_drop() {
        let state = HeroStudioState::default();
        assert!(state.running().is_none());

        let first = state.begin().unwrap();
        assert!(state.running().is_some());
        let error = state.begin().err().expect("a second job must be rejected");
        assert!(error.contains("already running"));
        drop(first);
        assert!(state.running().is_none());
        let second = state.begin().unwrap();
        drop(second);
    }

    #[test]
    fn missing_blender_and_worker_are_clear_errors() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());
        let prepared = prepare_job(&job).unwrap();
        let worker = root.path().join("worker.py");
        write_file(&worker, "fake worker");
        let handle = RunningJob::default();

        let error = run_job_blocking(
            &prepared,
            &worker,
            &root.path().join("Blender"),
            &handle,
            &|_| {},
        )
        .unwrap_err();
        assert!(error.contains("Blender was not found"), "{error}");

        let error = run_job_blocking(
            &prepared,
            &root.path().join("gone-worker.py"),
            &worker,
            &handle,
            &|_| {},
        )
        .unwrap_err();
        assert!(error.contains("worker script is missing"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn workflow_reports_every_file_in_the_summary_and_progress() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());
        let prepared = prepare_job(&job).unwrap();
        let worker = root.path().join("worker.py");
        write_file(&worker, "fake worker");
        let blender = root.path().join("Blender");
        write_script(
            &blender,
            "#!/bin/sh\n\
             echo 'HERO_START idle.blend'\n\
             echo 'OK /out/idle.blend | 1–40 | 0.650s | motion 0.1200 m'\n\
             echo 'HERO_START walk/run.blend'\n\
             echo 'Skipped: /out/walk/run.blend'\n\
             echo 'HERO_START third.blend'\n\
             echo 'ERROR /in/third.fbx boom'\n\
             exit 1\n",
        );

        let events = RefCell::new(Vec::new());
        let summary =
            run_job_blocking(&prepared, &worker, &blender, &RunningJob::default(), &|p| {
                events.borrow_mut().push(p);
            })
            .unwrap();

        assert_eq!(
            summary,
            HeroRunSummary {
                succeeded: 1,
                failed: 1,
                skipped: 1,
                output: job.output.clone(),
            }
        );
        let events = events.into_inner();
        assert_eq!(events.len(), 6);
        assert!(events.iter().all(|event| event.total == 2));
        assert_eq!(
            events
                .iter()
                .map(|event| event.completed)
                .collect::<Vec<_>>(),
            [0, 1, 1, 2, 2, 3]
        );
        assert_eq!(events[0].message, "Converting idle.blend");
        assert_eq!(events[1].message, "Converted /out/idle.blend");
        assert_eq!(events[3].message, "Skipped /out/walk/run.blend");
        assert_eq!(events[5].message, "Failed /in/third.fbx boom");
    }

    #[cfg(unix)]
    #[test]
    fn fatal_blender_exit_without_file_errors_is_reported_with_its_log() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());
        let prepared = prepare_job(&job).unwrap();
        let worker = root.path().join("worker.py");
        write_file(&worker, "fake worker");
        let blender = root.path().join("Blender");
        write_script(
            &blender,
            "#!/bin/sh\n\
             echo 'Blender 5.2'\n\
             echo 'Retarget extension not enabled' >&2\n\
             exit 3\n",
        );

        let error = run_job_blocking(
            &prepared,
            &worker,
            &blender,
            &RunningJob::default(),
            &|_| {},
        )
        .unwrap_err();
        assert!(error.contains("Blender could not convert"), "{error}");
        assert!(error.contains("exit status: 3"), "{error}");
        assert!(error.contains("Retarget extension not enabled"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_terminates_the_blender_process_group() {
        let root = tempfile::tempdir().unwrap();
        let job = sample_job(root.path());
        let prepared = prepare_job(&job).unwrap();
        let worker = root.path().join("worker.py");
        write_file(&worker, "fake worker");
        let blender = root.path().join("Blender");
        write_script(
            &blender,
            "#!/bin/sh\n\
             echo 'HERO_START idle.blend'\n\
             sleep 30\n\
             echo 'OK /out/idle.blend'\n",
        );

        let handle = RunningJob::default();
        let for_thread = handle.clone();
        let thread = std::thread::spawn(move || {
            run_job_blocking(&prepared, &worker, &blender, &for_thread, &|_| {})
        });

        let mut pid = None;
        for _ in 0..200 {
            pid = handle.pid.lock().unwrap().to_owned();
            if pid.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pid.is_some(), "Blender was never spawned");
        signal_cancel(&handle);
        let error = thread.join().unwrap().unwrap_err();
        assert_eq!(error, CANCELLED_MESSAGE);
        assert!(handle.finished.load(Ordering::SeqCst));
    }

    #[test]
    fn the_command_registration_lists_hero_commands() {
        let lib = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
            .expect("read lib.rs");
        assert!(lib.contains("pub mod hero_studio;"), "{lib}");
        assert!(lib.contains("hero_studio::HeroStudioState::default()"));
        assert!(lib.contains("hero_studio::hero_run"));
        assert!(lib.contains("hero_studio::hero_cancel"));
    }

    #[test]
    fn tauri_bundles_the_worker_script() {
        let raw = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json"))
            .expect("read tauri.conf.json");
        let config: serde_json::Value = serde_json::from_str(&raw).expect("parse tauri.conf.json");
        assert_eq!(
            config["bundle"]["resources"]["../tools/hero-studio/worker.py"],
            "hero-studio/worker.py"
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn dev_worker_lookup_is_relative_to_the_checkout() {
        let candidate = dev_worker_candidate();
        assert!(candidate.ends_with("tools/hero-studio/worker.py"));
        assert_eq!(
            candidate,
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/hero-studio/worker.py")
        );
    }

    #[test]
    fn tail_lines_keeps_only_the_end_of_a_stream() {
        let text = tail_lines("one\ntwo\n\nthree\n".as_bytes(), 2);
        assert_eq!(text, "two\nthree");
        let text = tail_lines("one\ntwo\nthree\n".as_bytes(), 2);
        assert_eq!(text, "two\nthree");
        assert_eq!(tail_lines("one\ntwo\n".as_bytes(), 1), "two");
        assert_eq!(tail_lines("".as_bytes(), 5), "");
    }
}
