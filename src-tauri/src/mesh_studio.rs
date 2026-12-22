//! Mesh Studio tool integration.
//!
//! Mesh Studio is a self-contained tool tree (scripts, backends, launcher) that
//! is copied to a trusted runtime directory outside the app bundle. This module
//! exposes only three operations to the UI:
//!
//! * [`mesh_studio_status`] reports what is already installed, by inspecting
//!   real files. It never downloads anything.
//! * [`install_mesh_studio_component`] runs one of the tool's own
//!   `scripts/setup_<component>.sh` scripts with `/bin/bash`, in the runtime
//!   root, on a blocking thread. Only one install can run at a time.
//! * [`open_mesh_studio`] starts the `Mesh Studio.command` launcher without
//!   waiting for its window to close. A supported image selection is handed
//!   over as separate argv entries (`--open-images <absolute paths>` at the
//!   end), never through a shell string.
//!
//! Nothing here installs globally: the setup scripts derive their project root
//! from their own location and write only under the runtime root's `.local/`.

use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use tauri::{AppHandle, State};

/// Tools-face token that opens the selection in Mesh Studio instead of converting it.
pub const OPEN_MESH_STUDIO_TOKEN: &str = "OPEN_MESH_STUDIO";

/// Image formats the Mesh Studio interface accepts (`Formats.images` in
/// `macos/MeshStudio.swift`). Anything else is rejected before launch.
pub const SUPPORTED_IMAGE_EXTS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// Blender executable the mesh pipeline bakes with (see `pipeline.py`).
const BLENDER_EXECUTABLE: &str = "/Applications/Blender.app/Contents/MacOS/Blender";

/// Resolve the Blender executable for this platform (same pattern as Hero Studio):
/// macOS uses the app bundle path; Linux checks `BLENDER_EXECUTABLE` env →
/// `/usr/bin/blender` → `/usr/local/bin/blender` → `PATH` lookup, falling back to
/// the bundle path so status reporting stays meaningful when Blender is absent.
fn resolve_blender_executable() -> PathBuf {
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

/// External command line tools the setup scripts and the launcher need, in the
/// order they are reported. Only these names can ever appear in `missingTools`.
/// `swiftc` is macOS-only (the SwiftUI interface); Linux has no Swift compiler.
#[cfg(target_os = "macos")]
pub const REQUIRED_TOOLS: [&str; 4] = ["uv", "swiftc", "cargo", "git"];
#[cfg(not(target_os = "macos"))]
pub const REQUIRED_TOOLS: [&str; 3] = ["uv", "cargo", "git"];

/// Maximum number of characters kept from an installer log in an error.
const DIAGNOSTIC_CHARS: usize = 4000;

/// Python distributions the TripoSR backend imports at runtime, by the
/// normalized name used in `site-packages/<name>-<version>.dist-info`. They
/// mirror the import check in `scripts/setup_tripo.sh`, so a virtualenv that
/// was only created is never reported as ready.
const TRIPO_PACKAGES: [&str; 5] = ["torch", "transformers", "scikit_image", "trimesh", "numpy"];

/// Distributions `scripts/setup_multiview.sh` verifies before declaring the
/// environment offline-ready (`numpy, scipy, PIL, pycolmap`).
const MULTIVIEW_PACKAGES: [&str; 4] = ["numpy", "scipy", "pillow", "pycolmap"];

/// Distributions the upscaler imports (`torch, numpy, PIL`), plus its weights.
const UPSCALE_PACKAGES: [&str; 3] = ["torch", "numpy", "pillow"];

/// Distributions the TRELLIS backend imports at runtime (`torch, numpy,
/// trimesh, PIL`). They mirror the import check in `scripts/setup_trellis.sh`,
/// so a virtualenv that was only created is never reported as ready.
const TRELLIS_PACKAGES: [&str; 4] = ["torch", "numpy", "trimesh", "pillow"];

/// Pinned TRELLIS checkout marker: the entry module `setup_trellis.sh` needs.
/// The checkout lives in the virtualenv root (`trellis-mac-mps`), so its
/// presence proves the source was fetched at the pinned revision.
const TRELLIS_PIPELINE: &str = "trellis-mac-mps/trellis/pipelines/trellis_image_to_3d.py";

/// Marker `setup_trellis.sh` should write only after every weight is
/// prefetched. A partially downloaded cache therefore never counts as ready.
const TRELLIS_WEIGHTS_MARKER: &str = "weights_ready";

/// TRELLIS snapshot cache filled by `snapshot_download` in
/// `setup_trellis.sh` (Hugging Face hub layout, one directory per revision).
const TRELLIS_SNAPSHOT_DIR: &str =
    "hf-cache/hub/models--microsoft--TRELLIS-image-large/snapshots";

/// DINOv2 conditioning checkpoint saved by `torch.hub.load` during setup,
/// for the pinned `dinov2_vitl14_reg` model.
const TRELLIS_DINO_CHECKPOINT: &str = "torch-hub/hub/checkpoints/dinov2_vitl14_reg4_pretrain.pth";

/// The installable Mesh Studio components. The serialized ids are the wire
/// format used by the UI and match the `scripts/setup_<id>.sh` file names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MeshStudioComponent {
    Tripo,
    Curio,
    Multiview,
    Upscale,
    Trellis,
}

impl MeshStudioComponent {
    /// Every installable component, in display order.
    pub const ALL: [MeshStudioComponent; 5] = [
        MeshStudioComponent::Tripo,
        MeshStudioComponent::Curio,
        MeshStudioComponent::Multiview,
        MeshStudioComponent::Upscale,
        MeshStudioComponent::Trellis,
    ];

    /// Wire id, also used in the setup script name.
    pub fn id(self) -> &'static str {
        match self {
            MeshStudioComponent::Tripo => "tripo",
            MeshStudioComponent::Curio => "curio",
            MeshStudioComponent::Multiview => "multiview",
            MeshStudioComponent::Upscale => "upscale",
            MeshStudioComponent::Trellis => "trellis",
        }
    }

    /// The tool's own setup script for this component.
    pub fn setup_script(self) -> &'static str {
        match self {
            MeshStudioComponent::Tripo => "setup_tripo.sh",
            MeshStudioComponent::Curio => "setup_curio.sh",
            MeshStudioComponent::Multiview => "setup_multiview.sh",
            MeshStudioComponent::Upscale => "setup_upscale.sh",
            MeshStudioComponent::Trellis => "setup_trellis.sh",
        }
    }
}

/// Snapshot of what is installed in the runtime root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshStudioStatus {
    pub tripo: bool,
    pub curio: bool,
    pub multiview: bool,
    pub upscale: bool,
    pub trellis: bool,
    pub blender: bool,
    /// External tools absent from the GUI `PATH`, limited to [`REQUIRED_TOOLS`].
    pub missing_tools: Vec<String>,
    /// Component whose installer is running right now, if any.
    pub installing: Option<MeshStudioComponent>,
}

/// Per-process install slot: at most one component installs at a time.
#[derive(Debug, Default)]
pub struct MeshStudioInstallState {
    current: Mutex<Option<MeshStudioComponent>>,
}

impl MeshStudioInstallState {
    /// The component being installed right now, if any.
    pub fn current(&self) -> Option<MeshStudioComponent> {
        self.current.lock().map(|slot| *slot).unwrap_or(None)
    }

    /// Claim the install slot, or fail if another install is already running.
    fn begin(&self, component: MeshStudioComponent) -> Result<InstallGuard<'_>, String> {
        let mut slot = self
            .current
            .lock()
            .map_err(|_| "Mesh Studio install state is poisoned".to_string())?;
        if let Some(running) = *slot {
            return Err(format!(
                "Mesh Studio component '{}' is already installing; wait for it to finish",
                running.id()
            ));
        }
        *slot = Some(component);
        Ok(InstallGuard { state: self })
    }
}

/// Releases the install slot when the install finishes, fails or panics.
struct InstallGuard<'a> {
    state: &'a MeshStudioInstallState,
}

impl Drop for InstallGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.state.current.lock() {
            *slot = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Commands

/// Report the installed components and the tools missing from `PATH`.
///
/// This is a pure inspection: it stats files and never starts a download.
#[tauri::command]
pub fn mesh_studio_status(
    app: AppHandle,
    state: State<'_, MeshStudioInstallState>,
) -> Result<MeshStudioStatus, String> {
    let root = crate::mesh_studio_runtime::prepare(&app)?;
    Ok(collect_status(&root, state.current()))
}

/// Install one component with its own setup script, then report the new status.
///
/// The script runs on a blocking thread, so the UI stays responsive; a second
/// request while one is running is rejected instead of starting a parallel
/// install. The error carries a bounded tail of the script log.
#[tauri::command]
pub async fn install_mesh_studio_component(
    app: AppHandle,
    state: State<'_, MeshStudioInstallState>,
    component: MeshStudioComponent,
) -> Result<MeshStudioStatus, String> {
    let root = crate::mesh_studio_runtime::prepare(&app)?;
    if !setup_script_path(&root, component).is_file() {
        return Err(format!(
            "Mesh Studio setup script is missing: scripts/{}",
            component.setup_script()
        ));
    }

    let guard = state.begin(component)?;
    let status_root = root.clone();
    let outcome = tokio::task::spawn_blocking(move || run_setup_script(&root, component))
        .await
        .map_err(|join| {
            bounded_tail(
                &format!("Mesh Studio installer task failed: {join}"),
                DIAGNOSTIC_CHARS,
            )
        });
    drop(guard);
    outcome??;

    Ok(collect_status(&status_root, None))
}

/// Open the Mesh Studio window without blocking until the UI quits.
///
/// `images` carries the wheel selection, already absolute paths. They are
/// validated here (absolute, existing, a format the interface accepts) and
/// forwarded as separate argv entries, so a path can never be interpreted as
/// an option or a shell word.
#[tauri::command]
pub async fn open_mesh_studio(app: AppHandle, images: Option<Vec<String>>) -> Result<(), String> {
    let root = crate::mesh_studio_runtime::prepare(&app)?;
    let images = validate_open_images(images.unwrap_or_default())?;
    launch_mesh_studio(&root, &images)
}

// ---------------------------------------------------------------------------
// Status

fn collect_status(root: &Path, installing: Option<MeshStudioComponent>) -> MeshStudioStatus {
    MeshStudioStatus {
        tripo: component_ready(root, MeshStudioComponent::Tripo),
        curio: component_ready(root, MeshStudioComponent::Curio),
        multiview: component_ready(root, MeshStudioComponent::Multiview),
        upscale: component_ready(root, MeshStudioComponent::Upscale),
        trellis: component_ready(root, MeshStudioComponent::Trellis),
        blender: is_executable_file(&resolve_blender_executable()),
        missing_tools: missing_tools(gui_search_path().as_deref()),
        installing,
    }
}

/// True when the component's real outputs exist under the runtime root.
///
/// A component counts as ready only when its interpreter *and* the packages it
/// imports are installed, plus the files it cannot work without. `uv venv`
/// alone creates `bin/python`, so the interpreter check by itself would report
/// a partial installation as ready.
pub fn component_ready(root: &Path, component: MeshStudioComponent) -> bool {
    let local = root.join(".local");
    match component {
        MeshStudioComponent::Tripo => {
            let tripo = local.join("tripo");
            is_executable_file(&tripo.join("bin/python"))
                && venv_has_packages(&tripo, &TRIPO_PACKAGES)
                && is_nonempty_file(&tripo.join("weights/model.ckpt"))
                && is_nonempty_file(&tripo.join("weights/config.yaml"))
        }
        MeshStudioComponent::Curio => is_executable_file(&local.join("bin/curiomesh")),
        MeshStudioComponent::Multiview => {
            let multiview = local.join("multiview");
            is_executable_file(&multiview.join("bin/python"))
                && venv_has_packages(&multiview, &MULTIVIEW_PACKAGES)
        }
        MeshStudioComponent::Upscale => {
            let upscale = local.join("upscale");
            is_executable_file(&upscale.join("bin/python"))
                && venv_has_packages(&upscale, &UPSCALE_PACKAGES)
                && is_nonempty_file(&upscale.join("weights/RealESRGAN_x2plus.pth"))
        }
        MeshStudioComponent::Trellis => {
            let trellis = local.join("trellis");
            is_executable_file(&trellis.join("bin/python"))
                && venv_has_packages(&trellis, &TRELLIS_PACKAGES)
                && is_nonempty_file(&trellis.join(TRELLIS_PIPELINE))
                && trellis_weights_ready(&trellis)
        }
    }
}

/// True when both weight caches `setup_trellis.sh` prefetches are present:
/// a TRELLIS snapshot with its `pipeline.json` config, and the DINOv2
/// conditioning checkpoint.
fn has_trellis_weight_caches(trellis: &Path) -> bool {
    is_nonempty_file(&trellis.join(TRELLIS_DINO_CHECKPOINT)) && {
        let Ok(entries) = std::fs::read_dir(trellis.join(TRELLIS_SNAPSHOT_DIR)) else {
            return false;
        };
        entries
            .flatten()
            .any(|entry| is_nonempty_file(&entry.path().join("pipeline.json")))
    }
}

/// Require both a completed prefetch and the cache files it produced.
fn trellis_weights_ready(trellis: &Path) -> bool {
    is_nonempty_file(&trellis.join(TRELLIS_WEIGHTS_MARKER)) && has_trellis_weight_caches(trellis)
}

/// True when every distribution in `packages` is installed in the virtualenv
/// at `venv`.
///
/// This only reads directory names, so it is fast, offline and safe to call
/// while an install is running: no interpreter is executed.
fn venv_has_packages(venv: &Path, packages: &[&str]) -> bool {
    let site_packages = venv_site_packages(venv);
    packages.iter().all(|package| {
        site_packages
            .iter()
            .any(|dir| has_distribution(dir, package))
    })
}

/// `lib/python*/site-packages` directories of a virtualenv (usually one).
fn venv_site_packages(venv: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(venv.join("lib")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("python"))
        .map(|entry| entry.path().join("site-packages"))
        .filter(|path| path.is_dir())
        .collect()
}

/// True when `site_packages` contains the `.dist-info` directory of
/// `package`. The distribution name is compared exactly, so `numpy` is not
/// satisfied by `numpy-stl`.
fn has_distribution(site_packages: &Path, package: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(site_packages) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = name.strip_suffix(".dist-info") else {
            return false;
        };
        let matches = matches!(stem.rsplit_once('-'), Some((dist, _)) if dist == package);
        matches && entry.path().is_dir()
    })
}

/// The `PATH` the GUI would use, as configured for child processes.
fn gui_search_path() -> Option<OsString> {
    let mut probe = Command::new("/usr/bin/env");
    crate::mesh_studio_runtime::configure(&mut probe);
    let mut configured = None;
    for (key, value) in probe.get_envs() {
        if key == OsStr::new("PATH") {
            configured = value.map(|value| value.to_os_string());
        }
    }
    configured.or_else(|| std::env::var_os("PATH"))
}

/// Names from [`REQUIRED_TOOLS`] that are not executable in `path`.
pub fn missing_tools(path: Option<&OsStr>) -> Vec<String> {
    REQUIRED_TOOLS
        .iter()
        .filter(|tool| !find_in_path(tool, path))
        .map(|tool| (*tool).to_string())
        .collect()
}

fn find_in_path(name: &str, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    std::env::split_paths(path).any(|dir| is_executable_file(&dir.join(name)))
}

fn is_executable_file(path: &Path) -> bool {
    path.metadata()
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn is_nonempty_file(path: &Path) -> bool {
    path.metadata()
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Install

fn setup_script_path(root: &Path, component: MeshStudioComponent) -> PathBuf {
    root.join("scripts").join(component.setup_script())
}

fn run_setup_script(root: &Path, component: MeshStudioComponent) -> Result<(), String> {
    run_setup_script_with(root, component, &|command| {
        crate::mesh_studio_runtime::configure(command)
    })
}

/// Runs the setup script with `/bin/bash` (never through a shell string) and
/// verifies the component's files afterwards. `configure` only adjusts the
/// child environment (the GUI `PATH`).
fn run_setup_script_with(
    root: &Path,
    component: MeshStudioComponent,
    configure: &dyn Fn(&mut Command),
) -> Result<(), String> {
    let script = setup_script_path(root, component);
    if !script.is_file() {
        return Err(format!(
            "Mesh Studio setup script is missing: scripts/{}",
            component.setup_script()
        ));
    }

    let mut command = Command::new("/bin/bash");
    command.arg(&script).current_dir(root).stdin(Stdio::null());
    if component == MeshStudioComponent::Trellis {
        command.arg("--yes");
    }
    configure(&mut command);

    let output = command.output().map_err(|error| {
        format!(
            "Could not run scripts/{}: {error}",
            component.setup_script()
        )
    })?;
    if !output.status.success() {
        let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            if !log.is_empty() && !log.ends_with('\n') {
                log.push('\n');
            }
            log.push_str(&stderr);
        }
        let tail = bounded_tail(&log, DIAGNOSTIC_CHARS);
        return Err(format!(
            "scripts/{} failed ({}): {}",
            component.setup_script(),
            output.status,
            if tail.is_empty() { "no output" } else { &tail }
        ));
    }

    if !component_ready(root, component) {
        return Err(format!(
            "scripts/{} finished but the {} component is not ready",
            component.setup_script(),
            component.id()
        ));
    }
    Ok(())
}

/// Tail of `text` limited to `max_chars` Unicode scalar values.
pub fn bounded_tail(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let skip = count - max_chars;
    trimmed.chars().skip(skip).collect()
}

// ---------------------------------------------------------------------------
// Launch

/// True when `path` is an image the Mesh Studio interface can open.
pub fn supports_image_path(path: &Path) -> bool {
    let ext = crate::core::policy::ext_lower(path);
    SUPPORTED_IMAGE_EXTS.contains(&ext.as_str())
}

/// True when the selection is non-empty and every file is a supported image.
/// Used to offer the Mesh Studio action on the wheel's Tools face.
pub fn supports_image_paths(paths: &[PathBuf]) -> bool {
    !paths.is_empty() && paths.iter().all(|path| supports_image_path(path))
}

/// Rejects anything Mesh Studio could not open, before spawning it: relative
/// paths, missing files and unsupported formats. The returned paths keep the
/// caller's order and are never rewritten.
fn validate_open_images(images: Vec<String>) -> Result<Vec<PathBuf>, String> {
    let mut validated = Vec::with_capacity(images.len());
    for raw in images {
        let path = PathBuf::from(&raw);
        if !path.is_absolute() {
            return Err(format!("Mesh Studio needs an absolute path: {raw}"));
        }
        if !path.is_file() {
            return Err(format!("Mesh Studio cannot open a missing file: {raw}"));
        }
        if !supports_image_path(&path) {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw.clone());
            return Err(format!(
                "Mesh Studio cannot open {name}: supported formats are {}",
                SUPPORTED_IMAGE_EXTS.join(", ").to_uppercase()
            ));
        }
        validated.push(path);
    }
    Ok(validated)
}

/// The exact argv forwarded to the launcher: `--open-images` and one separate
/// argument per path, at the end. No images means no extra argument at all.
fn open_images_args(images: &[PathBuf]) -> Vec<OsString> {
    if images.is_empty() {
        return Vec::new();
    }
    let mut args = Vec::with_capacity(images.len() + 1);
    args.push(OsString::from("--open-images"));
    args.extend(images.iter().map(|path| path.as_os_str().to_os_string()));
    args
}

/// Builds the launcher invocation. Arguments are separate argv entries and the
/// launcher forwards them unchanged (`exec "$BIN" "$@"`), so nothing is ever
/// interpolated into a shell string.
///
/// macOS keeps the `Mesh Studio.command` bash launcher. Linux has no such
/// script, so the Python package entry point is invoked directly:
/// `python3 -m mesh_studio` (with `--open-images <paths>` at the end when a
/// selection was forwarded).
fn launch_command(root: &Path, images: &[PathBuf]) -> Command {
    let mut command = launch_program(root);
    command
        .args(open_images_args(images))
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::mesh_studio_runtime::configure(&mut command);
    command
}

#[cfg(target_os = "macos")]
fn launch_program(root: &Path) -> Command {
    let mut command = Command::new("/bin/bash");
    command.arg("Mesh Studio.command").current_dir(root);
    command
}

#[cfg(not(target_os = "macos"))]
fn launch_program(root: &Path) -> Command {
    let mut command = Command::new("python3");
    command.arg("-m").arg("mesh_studio").current_dir(root);
    command
}

/// Starts Mesh Studio from the runtime root and returns at once.
fn launch_mesh_studio(root: &Path, images: &[PathBuf]) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if !root.join("Mesh Studio.command").is_file() {
        return Err("Mesh Studio launcher is missing from the runtime".to_string());
    }
    #[cfg(not(target_os = "macos"))]
    if !root.join("mesh_studio").join("__main__.py").is_file() {
        return Err("Mesh Studio launcher is missing from the runtime directory".to_string());
    }

    let mut child = launch_command(root, images)
        .spawn()
        .map_err(|error| format!("Could not launch Mesh Studio: {error}"))?;
    // Reap the UI process when it exits without blocking this command.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn write_executable(path: &Path) {
        write_file(path, "#!/bin/sh\n");
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// One installed distribution, as pip/uv leaves it: an empty
    /// `site-packages/<name>-<version>.dist-info` directory.
    fn write_distribution(site_packages: &Path, package: &str) {
        fs::create_dir_all(site_packages.join(format!("{package}-1.0.dist-info"))).unwrap();
    }

    fn write_distributions(venv: &Path, packages: &[&str]) {
        let site_packages = venv.join("lib/python3.11/site-packages");
        fs::create_dir_all(&site_packages).unwrap();
        for package in packages {
            write_distribution(&site_packages, package);
        }
    }

    #[test]
    fn component_ids_are_lowercase_and_map_to_setup_scripts() {
        assert_eq!(
            MeshStudioComponent::ALL.map(MeshStudioComponent::id),
            ["tripo", "curio", "multiview", "upscale", "trellis"]
        );
        for component in MeshStudioComponent::ALL {
            assert_eq!(
                component.setup_script(),
                format!("setup_{}.sh", component.id())
            );
        }
    }

    #[test]
    fn component_wire_format_is_strict() {
        assert_eq!(
            serde_json::from_str::<MeshStudioComponent>("\"multiview\"").unwrap(),
            MeshStudioComponent::Multiview
        );
        assert_eq!(
            serde_json::to_string(&MeshStudioComponent::Upscale).unwrap(),
            "\"upscale\""
        );
        for invalid in ["\"blender\"", "\"Tripo\"", "\"\"", "null"] {
            assert!(
                serde_json::from_str::<MeshStudioComponent>(invalid).is_err(),
                "{invalid} must be rejected"
            );
        }
    }

    #[test]
    fn status_serializes_with_the_expected_keys() {
        let status = MeshStudioStatus {
            tripo: true,
            curio: false,
            multiview: false,
            upscale: true,
            trellis: false,
            blender: true,
            missing_tools: vec!["uv".to_string()],
            installing: Some(MeshStudioComponent::Curio),
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["tripo"], true);
        assert_eq!(value["curio"], false);
        assert_eq!(value["trellis"], false);
        assert_eq!(value["blender"], true);
        assert_eq!(value["missingTools"], serde_json::json!(["uv"]));
        assert_eq!(value["installing"], "curio");
        assert_eq!(value.as_object().unwrap().len(), 8);

        let idle = MeshStudioStatus {
            installing: None,
            ..status
        };
        assert!(serde_json::to_value(idle).unwrap()["installing"].is_null());
    }

    #[test]
    fn component_readiness_follows_real_files() {
        let root = tempdir().unwrap();
        let root = root.path();
        for component in MeshStudioComponent::ALL {
            assert!(!component_ready(root, component), "{}", component.id());
        }

        let tripo = root.join(".local/tripo");
        write_executable(&tripo.join("bin/python"));
        assert!(!component_ready(root, MeshStudioComponent::Tripo));
        write_file(&tripo.join("weights/model.ckpt"), "weights");
        write_file(&tripo.join("weights/config.yaml"), "config");
        assert!(!component_ready(root, MeshStudioComponent::Tripo));
        write_distributions(&tripo, &TRIPO_PACKAGES);
        assert!(component_ready(root, MeshStudioComponent::Tripo));

        write_executable(&root.join(".local/bin/curiomesh"));
        assert!(component_ready(root, MeshStudioComponent::Curio));

        let multiview = root.join(".local/multiview");
        write_executable(&multiview.join("bin/python"));
        assert!(!component_ready(root, MeshStudioComponent::Multiview));
        write_distributions(&multiview, &MULTIVIEW_PACKAGES);
        assert!(component_ready(root, MeshStudioComponent::Multiview));

        let upscale = root.join(".local/upscale");
        write_executable(&upscale.join("bin/python"));
        assert!(!component_ready(root, MeshStudioComponent::Upscale));
        write_file(&upscale.join("weights/RealESRGAN_x2plus.pth"), "weights");
        assert!(!component_ready(root, MeshStudioComponent::Upscale));
        write_distributions(&upscale, &UPSCALE_PACKAGES);
        assert!(component_ready(root, MeshStudioComponent::Upscale));

        let trellis = root.join(".local/trellis");
        write_executable(&trellis.join("bin/python"));
        assert!(!component_ready(root, MeshStudioComponent::Trellis));
        write_distributions(&trellis, &TRELLIS_PACKAGES);
        assert!(!component_ready(root, MeshStudioComponent::Trellis));
        // A pinned checkout without prefetched weights is not ready.
        write_file(&trellis.join(TRELLIS_PIPELINE), "pipeline");
        assert!(!component_ready(root, MeshStudioComponent::Trellis));
        write_file(&trellis.join(TRELLIS_DINO_CHECKPOINT), "weights");
        write_file(&trellis.join(TRELLIS_SNAPSHOT_DIR).join("test/pipeline.json"), "{}");
        write_file(&trellis.join(TRELLIS_WEIGHTS_MARKER), "done");
        assert!(component_ready(root, MeshStudioComponent::Trellis));
    }

    #[test]
    fn trellis_requires_the_pinned_checkout_and_the_weights_marker() {
        let root = tempdir().unwrap();
        let trellis = root.path().join(".local/trellis");
        write_executable(&trellis.join("bin/python"));
        write_distributions(&trellis, &TRELLIS_PACKAGES);

        // Weights prefetched but the source checkout is missing.
        write_file(&trellis.join(TRELLIS_WEIGHTS_MARKER), "done");
        assert!(!component_ready(root.path(), MeshStudioComponent::Trellis));

        // Checkout present, but the marker is an empty file: the setup script
        // writes it only after a successful prefetch.
        fs::remove_file(trellis.join(TRELLIS_WEIGHTS_MARKER)).unwrap();
        write_file(&trellis.join(TRELLIS_PIPELINE), "pipeline");
        write_file(&trellis.join(TRELLIS_WEIGHTS_MARKER), "");
        assert!(!component_ready(root.path(), MeshStudioComponent::Trellis));

        write_file(&trellis.join(TRELLIS_DINO_CHECKPOINT), "weights");
        write_file(&trellis.join(TRELLIS_SNAPSHOT_DIR).join("test/pipeline.json"), "{}");
        write_file(&trellis.join(TRELLIS_WEIGHTS_MARKER), "done");
        assert!(component_ready(root.path(), MeshStudioComponent::Trellis));
    }

    #[test]
    fn trellis_weight_caches_require_a_completion_marker() {
        let root = tempdir().unwrap();
        let trellis = root.path().join(".local/trellis");
        write_executable(&trellis.join("bin/python"));
        write_distributions(&trellis, &TRELLIS_PACKAGES);
        write_file(&trellis.join(TRELLIS_PIPELINE), "pipeline");

        // Only the TRELLIS snapshot: the DINOv2 checkpoint is still missing.
        let snapshot = trellis.join(TRELLIS_SNAPSHOT_DIR).join("0123abc");
        write_file(&snapshot.join("pipeline.json"), "{}");
        assert!(!component_ready(root.path(), MeshStudioComponent::Trellis));

        write_file(&trellis.join(TRELLIS_DINO_CHECKPOINT), "weights");
        assert!(!component_ready(root.path(), MeshStudioComponent::Trellis));
        write_file(&trellis.join(TRELLIS_WEIGHTS_MARKER), "done");
        assert!(component_ready(root.path(), MeshStudioComponent::Trellis));
    }

    #[test]
    fn multiview_venv_without_packages_is_not_ready() {
        // Exactly what `uv venv` leaves behind: an interpreter and an empty
        // site-packages. The setup script has not installed anything yet.
        let root = tempdir().unwrap();
        let venv = root.path().join(".local/multiview");
        write_executable(&venv.join("bin/python"));
        fs::create_dir_all(venv.join("lib/python3.11/site-packages")).unwrap();

        assert!(!component_ready(
            root.path(),
            MeshStudioComponent::Multiview
        ));

        // A package with a matching prefix but a different name must not count.
        write_distribution(&venv.join("lib/python3.11/site-packages"), "numpy-stl");
        assert!(!component_ready(
            root.path(),
            MeshStudioComponent::Multiview
        ));

        write_distributions(&venv, &MULTIVIEW_PACKAGES);
        assert!(component_ready(root.path(), MeshStudioComponent::Multiview));
    }

    #[test]
    fn one_missing_package_keeps_a_component_incomplete() {
        let root = tempdir().unwrap();
        let venv = root.path().join(".local/upscale");
        write_executable(&venv.join("bin/python"));
        write_distributions(&venv, &["torch", "numpy"]);
        write_file(&venv.join("weights/RealESRGAN_x2plus.pth"), "weights");

        assert!(!component_ready(root.path(), MeshStudioComponent::Upscale));

        write_distributions(&venv, &["pillow"]);
        assert!(component_ready(root.path(), MeshStudioComponent::Upscale));
    }

    #[test]
    fn tripo_weights_without_packages_are_not_ready() {
        let root = tempdir().unwrap();
        let venv = root.path().join(".local/tripo");
        write_executable(&venv.join("bin/python"));
        write_file(&venv.join("weights/model.ckpt"), "weights");
        write_file(&venv.join("weights/config.yaml"), "config");

        assert!(!component_ready(root.path(), MeshStudioComponent::Tripo));

        write_distributions(&venv, &TRIPO_PACKAGES);
        assert!(component_ready(root.path(), MeshStudioComponent::Tripo));
    }

    #[test]
    fn packages_are_found_under_any_python_version_directory() {
        let root = tempdir().unwrap();
        let venv = root.path().join(".local/multiview");
        write_executable(&venv.join("bin/python"));
        let site_packages = venv.join("lib/python3.12/site-packages");
        fs::create_dir_all(&site_packages).unwrap();
        for package in MULTIVIEW_PACKAGES {
            write_distribution(&site_packages, package);
        }

        assert!(component_ready(root.path(), MeshStudioComponent::Multiview));
    }

    #[test]
    fn non_executable_python_is_not_ready() {
        let root = tempdir().unwrap();
        let python = root.path().join(".local/multiview/bin/python");
        write_file(&python, "not executable");
        assert!(!component_ready(
            root.path(),
            MeshStudioComponent::Multiview
        ));
    }

    #[test]
    fn missing_tools_only_lists_absent_allowlisted_tools() {
        let dir = tempdir().unwrap();
        write_executable(&dir.path().join("uv"));
        write_executable(&dir.path().join("not-a-tool"));

        let path = OsString::from(dir.path());
        #[cfg(target_os = "macos")]
        assert_eq!(
            missing_tools(Some(path.as_os_str())),
            ["swiftc", "cargo", "git"]
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(missing_tools(Some(path.as_os_str())), ["cargo", "git"]);
        assert_eq!(missing_tools(None), REQUIRED_TOOLS);
    }

    #[test]
    fn bounded_tail_counts_characters_not_bytes() {
        let text = "αβγδεζηθ";
        let tail = bounded_tail(text, 3);
        assert_eq!(tail, "ζηθ");
        assert_eq!(tail.chars().count(), 3);
        assert_eq!(bounded_tail("  short  ", 100), "short");
        assert_eq!(bounded_tail("", 10), "");
    }

    #[test]
    fn install_slot_is_exclusive_and_released_on_drop() {
        let state = MeshStudioInstallState::default();
        assert_eq!(state.current(), None);

        let first = state.begin(MeshStudioComponent::Tripo).unwrap();
        assert_eq!(state.current(), Some(MeshStudioComponent::Tripo));
        let second = state.begin(MeshStudioComponent::Curio);
        let error = match second {
            Ok(_) => panic!("a second install must be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("already installing"));
        assert_eq!(state.current(), Some(MeshStudioComponent::Tripo));

        drop(first);
        assert_eq!(state.current(), None);
        let third = state.begin(MeshStudioComponent::Curio).unwrap();
        assert_eq!(state.current(), Some(MeshStudioComponent::Curio));
        drop(third);
    }

    #[test]
    fn setup_script_runs_in_root_and_is_verified() {
        let root = tempdir().unwrap();
        let script = root.path().join("scripts/setup_tripo.sh");
        write_file(
            &script,
            "set -eu\n\
             mkdir -p .local/tripo/bin .local/tripo/weights \\\n\
                      .local/tripo/lib/python3.11/site-packages/{torch,transformers,scikit_image,trimesh,numpy}-1.0.dist-info\n\
             printf '#!/bin/sh\\n' > .local/tripo/bin/python\n\
             chmod +x .local/tripo/bin/python\n\
             printf weights > .local/tripo/weights/model.ckpt\n\
             printf config > .local/tripo/weights/config.yaml\n",
        );

        run_setup_script_with(root.path(), MeshStudioComponent::Tripo, &|_| {}).unwrap();
        assert!(component_ready(root.path(), MeshStudioComponent::Tripo));
    }

    #[test]
    fn setup_script_that_only_creates_a_venv_is_not_ready() {
        let root = tempdir().unwrap();
        // What `uv venv` alone produces: an interpreter, no packages.
        write_file(
            &root.path().join("scripts/setup_multiview.sh"),
            "set -eu\n\
             mkdir -p .local/multiview/bin .local/multiview/lib/python3.11/site-packages\n\
             printf '#!/bin/sh\\n' > .local/multiview/bin/python\n\
             chmod +x .local/multiview/bin/python\n",
        );

        let error = run_setup_script_with(root.path(), MeshStudioComponent::Multiview, &|_| {})
            .unwrap_err();
        assert!(
            error.contains("multiview component is not ready"),
            "{error}"
        );
    }

    #[test]
    fn setup_script_failure_is_bounded_and_reported() {
        let root = tempdir().unwrap();
        write_file(
            &root.path().join("scripts/setup_curio.sh"),
            "echo 'boom: cargo missing' >&2\nexit 7\n",
        );

        let error =
            run_setup_script_with(root.path(), MeshStudioComponent::Curio, &|_| {}).unwrap_err();
        assert!(error.contains("scripts/setup_curio.sh failed"), "{error}");
        assert!(error.contains("boom: cargo missing"), "{error}");
        assert!(error.chars().count() <= DIAGNOSTIC_CHARS + 200);
    }

    #[test]
    fn setup_script_success_without_outputs_is_not_ready() {
        let root = tempdir().unwrap();
        write_file(&root.path().join("scripts/setup_multiview.sh"), "exit 0\n");

        let error = run_setup_script_with(root.path(), MeshStudioComponent::Multiview, &|_| {})
            .unwrap_err();
        assert!(error.contains("not ready"), "{error}");
    }

    #[test]
    fn missing_setup_script_is_a_clear_error() {
        let root = tempdir().unwrap();
        let error =
            run_setup_script_with(root.path(), MeshStudioComponent::Upscale, &|_| {}).unwrap_err();
        assert!(error.contains("scripts/setup_upscale.sh"), "{error}");
    }

    #[test]
    fn launch_requires_the_launcher() {
        let root = tempdir().unwrap();
        let error = launch_mesh_studio(root.path(), &[]).unwrap_err();
        assert!(error.contains("launcher is missing"), "{error}");
    }

    #[test]
    fn mesh_studio_accepts_exactly_the_formats_of_the_swift_interface() {
        for ext in SUPPORTED_IMAGE_EXTS {
            assert!(supports_image_path(Path::new(&format!("photo.{ext}"))));
            assert!(supports_image_path(Path::new(&format!(
                "photo.{}",
                ext.to_uppercase()
            ))));
        }
        for ext in ["heic", "gif", "svg", "pdf", "obj", ""] {
            assert!(
                !supports_image_path(Path::new(&format!("photo.{ext}"))),
                "{ext} must not be offered"
            );
        }
    }

    #[test]
    fn supported_image_formats_match_the_swift_interface() {
        // The interface is the authority on what it can open: keep this gate in
        // step with `Formats.images` instead of trusting a second hand-kept list.
        let swift = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tools/mesh-studio/macos/MeshStudio.swift");
        let source = fs::read_to_string(&swift).unwrap();
        let line = source
            .lines()
            .find(|line| line.contains("static let images ="))
            .unwrap_or_else(|| panic!("Formats.images not found in {}", swift.display()));
        let listed: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
        assert_eq!(listed, SUPPORTED_IMAGE_EXTS);
    }

    #[test]
    fn every_selected_file_must_be_a_supported_image() {
        let paths = |names: &[&str]| -> Vec<PathBuf> {
            names
                .iter()
                .map(|name| PathBuf::from(format!("/tmp/{name}")))
                .collect()
        };
        assert!(supports_image_paths(&paths(&[
            "a.png", "b.JPG", "c.jpeg", "d.webp"
        ])));
        assert!(!supports_image_paths(&[]));
        assert!(!supports_image_paths(&paths(&["a.png", "b.heic"])));
        assert!(!supports_image_paths(&paths(&["a.png", "b.pdf"])));
    }

    #[test]
    fn open_images_are_separate_arguments_at_the_end_of_the_launcher_argv() {
        let root = tempdir().unwrap();
        let images = vec![
            PathBuf::from("/tmp/photo one.png"),
            PathBuf::from("/tmp/photo-two.jpg"),
        ];
        let command = launch_command(root.path(), &images);
        let args: Vec<&OsStr> = command.get_args().collect();
        #[cfg(target_os = "macos")]
        assert_eq!(
            args,
            [
                OsStr::new("Mesh Studio.command"),
                OsStr::new("--open-images"),
                OsStr::new("/tmp/photo one.png"),
                OsStr::new("/tmp/photo-two.jpg"),
            ]
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            args,
            [
                OsStr::new("-m"),
                OsStr::new("mesh_studio"),
                OsStr::new("--open-images"),
                OsStr::new("/tmp/photo one.png"),
                OsStr::new("/tmp/photo-two.jpg"),
            ]
        );
    }

    #[test]
    fn opening_without_images_forwards_no_extra_argument() {
        let root = tempdir().unwrap();
        let command = launch_command(root.path(), &[]);
        let args: Vec<&OsStr> = command.get_args().collect();
        #[cfg(target_os = "macos")]
        assert_eq!(args, [OsStr::new("Mesh Studio.command")]);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(args, [OsStr::new("-m"), OsStr::new("mesh_studio")]);
    }

    #[test]
    fn open_images_are_validated_before_launch() {
        let root = tempdir().unwrap();
        let photo = root.path().join("photo.png");
        write_file(&photo, "png");

        assert_eq!(
            validate_open_images(vec![photo.to_string_lossy().into_owned()]).unwrap(),
            std::slice::from_ref(&photo)
        );

        let relative = validate_open_images(vec!["photo.png".to_string()]).unwrap_err();
        assert!(relative.contains("absolute"), "{relative}");

        let missing = validate_open_images(vec![root
            .path()
            .join("gone.png")
            .to_string_lossy()
            .into_owned()])
        .unwrap_err();
        assert!(missing.contains("missing file"), "{missing}");

        let unsupported_path = root.path().join("model.obj");
        write_file(&unsupported_path, "obj");
        let unsupported =
            validate_open_images(vec![unsupported_path.to_string_lossy().into_owned()])
                .unwrap_err();
        assert!(unsupported.contains("model.obj"), "{unsupported}");
        assert!(
            unsupported.contains("PNG, JPG, JPEG, WEBP"),
            "{unsupported}"
        );
    }
}
