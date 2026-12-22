//! Portable, bundled Mesh Studio runtime.
//!
//! Mesh Studio ships as *data* resources (Python backend sources, the SwiftUI
//! interface and its setup scripts), never as a pre-built executable.
//!
//! * In release builds [`prepare`] materialises the trusted, explicitly listed
//!   files under `app_data_dir()/mesh-studio` and returns that root. The copy is
//!   written file by file with an atomic rename, so a crash or an update never
//!   leaves a half-written executable behind. The user-writable `.local/`
//!   directory (virtualenvs, downloaded weights) is created once and never
//!   touched again.
//! * In debug builds [`prepare`] returns the `tools/mesh-studio` checkout
//!   directly; the checkout path is compiled in only for debug builds, so a
//!   release binary never embeds the build machine's absolute paths.
//! * [`configure`] gives a child process a clean macOS GUI environment: a PATH
//!   that finds Homebrew, Cargo, uv and the Xcode command line tools, without
//!   an inherited developer shell's virtualenv or project variables.
//!
//! Shipped layout:
//!
//! * resources: `FLIP.app/Contents/Resources/mesh-studio/…`
//! * runtime copy: `~/Library/Application Support/<bundle id>/mesh-studio/…`
//! * writable state: `<runtime copy>/.local/…`

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

/// Directory name used both for the bundled resource folder and for the
/// runtime copy inside the app data directory.
const RUNTIME_DIR_NAME: &str = "mesh-studio";

/// Marker proving that a directory really is a Mesh Studio root.
#[cfg(debug_assertions)]
const MARKER_FILE: &str = "mesh_studio/__main__.py";

/// Bookkeeping file recording which files this module installed. It is the
/// only source of truth for pruning, so a stale executable can be removed
/// without ever deleting user files.
const MANIFEST_FILE: &str = ".flip-runtime-manifest";
const MANIFEST_HEADER: &str = "flip-mesh-studio-runtime\t1";

/// Every file bundled from `tools/mesh-studio`, as a relative path.
///
/// The list is intentionally explicit and mirrors the resource map in
/// `tauri.conf.json`. It must never contain `.local` virtualenvs, caches,
/// tests or model weights: those are machine-specific or too large, and
/// `.local` is recreated by the setup scripts on the user's machine.
pub(crate) const BUNDLED_FILES: &[&str] = &[
    "LICENSE",
    "THIRD_PARTY.md",
    "README.md",
    "Mesh Studio.command",
    "backends/bake.py",
    "backends/multiview.py",
    "backends/trellis.py",
    "backends/tripo.py",
    "backends/upscale.py",
    "macos/MeshStudio.swift",
    "mesh_studio/__init__.py",
    "mesh_studio/__main__.py",
    "mesh_studio/curio.py",
    "mesh_studio/fragments.py",
    "mesh_studio/lifecycle.py",
    "mesh_studio/parts.py",
    "mesh_studio/pipeline.py",
    "scripts/setup_curio.sh",
    "scripts/setup_multiview.sh",
    "scripts/setup_trellis.sh",
    "scripts/setup_tripo.sh",
    "scripts/setup_upscale.sh",
];

/// Environment variables that leak a developer shell's project into the child
/// process (a Python virtualenv, a conda environment, a stale tool root).
/// They are removed instead of being trusted.
const INHERITED_ENV_VARS: &[&str] = &[
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "CONDA_DEFAULT_ENV",
    "CONDA_SHLVL",
    "PYTHONHOME",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONEXECUTABLE",
    "__PYVENV_LAUNCHER__",
    "MESH_STUDIO_ROOT",
    "UV_PROJECT_ENVIRONMENT",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Return the Mesh Studio root that the app should use.
///
/// Debug builds use the checkout in `tools/mesh-studio`; release builds use a
/// verified copy in the app data directory, created on first use.
pub(crate) fn prepare(app: &AppHandle) -> Result<PathBuf, String> {
    #[cfg(debug_assertions)]
    if let Some(checkout) = dev_checkout_dir() {
        return Ok(checkout);
    }
    prepare_bundled(app)
}

fn prepare_bundled(app: &AppHandle) -> Result<PathBuf, String> {
    let resource_root = app
        .path()
        .resolve(RUNTIME_DIR_NAME, tauri::path::BaseDirectory::Resource)
        .map_err(|err| format!("Mesh Studio resources are missing from this build: {err}"))?;
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|err| format!("Cannot resolve the FLIP data directory: {err}"))?;
    materialize(&resource_root, &data_dir.join(RUNTIME_DIR_NAME))
}

/// Development-only checkout. `CARGO_MANIFEST_DIR` is compiled in only for
/// debug builds, exactly like `engines::bridge::dev_checkout_dir`, so release
/// builds contain no absolute development path.
#[cfg(debug_assertions)]
fn dev_checkout_dir() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("tools")
        .join(RUNTIME_DIR_NAME);
    let dir = dir.canonicalize().ok()?;
    dir.join(MARKER_FILE).is_file().then_some(dir)
}

/// Give `command` a GUI-safe environment.
///
/// Finder and launchd start apps with a minimal PATH, so tools installed by
/// Homebrew, Cargo, uv or the Xcode command line tools would otherwise be
/// invisible. Inherited virtualenv/project variables are removed so a stale
/// environment cannot shadow the bundled runtime.
pub(crate) fn configure(command: &mut Command) {
    command.env("PATH", gui_path());
    for key in INHERITED_ENV_VARS {
        command.env_remove(key);
    }
}

fn gui_path() -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    gui_path_for_home(home.as_deref())
}

/// Build the PATH used by child processes.
///
/// User toolchains come before the system directories so a Homebrew Python
/// wins over the system one, while `/usr/bin` stays available for the `swiftc`
/// shim installed by the Xcode command line tools. Entries are deduplicated.
fn gui_path_for_home(home: Option<&Path>) -> String {
    #[cfg(target_os = "linux")]
    {
        linux_gui_search_path(home)
    }
    #[cfg(not(target_os = "linux"))]
    {
        macos_gui_search_path(home)
    }
}

/// Linux GUI PATH for child processes: user bins first (`uv`, cargo, mise shims),
/// then the system directories. No Homebrew/Xcode entries.
#[cfg(target_os = "linux")]
fn linux_gui_search_path(home: Option<&Path>) -> String {
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        entries.push(home.join(".local/bin"));
        entries.push(home.join(".cargo/bin"));
        entries.push(home.join(".local/share/mise/shims"));
    }
    for system in ["/usr/local/bin", "/usr/bin", "/bin"] {
        entries.push(PathBuf::from(system));
    }

    let mut unique: Vec<String> = Vec::new();
    for entry in entries {
        let text = entry.to_string_lossy().into_owned();
        if !text.is_empty() && !unique.contains(&text) {
            unique.push(text);
        }
    }
    unique.join(":")
}

#[cfg(not(target_os = "linux"))]
fn macos_gui_search_path(home: Option<&Path>) -> String {
    let mut entries: Vec<PathBuf> = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/opt/homebrew/sbin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/local/sbin"),
    ];
    if let Some(home) = home {
        // Cargo (and a cargo-installed uv), the uv/pipx user bin directory.
        entries.push(home.join(".cargo/bin"));
        entries.push(home.join(".local/bin"));
    }
    for system in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        entries.push(PathBuf::from(system));
    }

    let mut unique: Vec<String> = Vec::new();
    for entry in entries {
        let text = entry.to_string_lossy().into_owned();
        if !text.is_empty() && !unique.contains(&text) {
            unique.push(text);
        }
    }
    unique.join(":")
}

/// Copy the trusted bundle into `runtime_root` and return it.
///
/// Only files in [`BUNDLED_FILES`] are ever read from `resource_root` or
/// written to `runtime_root`. Every source is validated and hashed before the
/// runtime directory is touched, so a broken bundle changes nothing.
fn materialize(resource_root: &Path, runtime_root: &Path) -> Result<PathBuf, String> {
    if !resource_root.is_dir() {
        return Err(format!(
            "Mesh Studio resource directory not found: {}",
            resource_root.display()
        ));
    }
    let resource_root = resource_root.canonicalize().map_err(|err| {
        format!(
            "Cannot read the Mesh Studio resource directory {}: {err}",
            resource_root.display()
        )
    })?;

    let previous = read_manifest(runtime_root);
    let mut current: BTreeMap<String, String> = BTreeMap::new();
    let mut pending: Vec<CopyJob> = Vec::new();

    for rel in BUNDLED_FILES {
        let rel_path = safe_relative(rel)?;
        let source = resource_root.join(&rel_path);
        let metadata = fs::metadata(&source)
            .map_err(|err| format!("Bundled Mesh Studio file {} is missing: {err}", *rel))?;
        if !metadata.is_file() {
            return Err(format!(
                "Bundled Mesh Studio path {} is not a regular file",
                *rel
            ));
        }
        let hash = hash_file(&source)?;
        let destination = runtime_root.join(&rel_path);
        // A symlinked destination is deliberately treated as stale: the atomic
        // rename replaces the link itself, never the file it points at.
        let up_to_date = previous.get(*rel) == Some(&hash)
            && is_regular_file(&destination)
            && hash_file(&destination).ok().as_deref() == Some(hash.as_str());
        if !up_to_date {
            pending.push(CopyJob {
                rel,
                source,
                destination,
            });
        }
        current.insert((*rel).to_string(), hash);
    }

    ensure_runtime_root(runtime_root)?;

    for job in &pending {
        atomic_copy(&job.source, &job.destination, is_executable(job.rel))?;
    }

    // Prune only files recorded by a previous run of this module. Directories,
    // unknown files and everything below `.local/` are never deleted.
    for rel in previous.keys() {
        if current.contains_key(rel) || !is_prunable(rel) {
            continue;
        }
        let Ok(rel_path) = safe_relative(rel) else {
            continue;
        };
        let stale = runtime_root.join(rel_path);
        match fs::symlink_metadata(&stale) {
            Ok(metadata) if metadata.file_type().is_file() || metadata.file_type().is_symlink() => {
                fs::remove_file(&stale).map_err(|err| {
                    format!(
                        "Cannot remove stale Mesh Studio file {}: {err}",
                        stale.display()
                    )
                })?;
            }
            _ => {}
        }
    }

    if previous != current {
        write_manifest(runtime_root, &current)?;
    }

    Ok(runtime_root.to_path_buf())
}

struct CopyJob {
    rel: &'static str,
    source: PathBuf,
    destination: PathBuf,
}

/// Create the runtime root and the writable `.local` directory.
fn ensure_runtime_root(runtime_root: &Path) -> Result<(), String> {
    match fs::symlink_metadata(runtime_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "Refusing to use a symlinked Mesh Studio runtime directory: {}",
                runtime_root.display()
            ));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(format!(
                "Mesh Studio runtime path is not a directory: {}",
                runtime_root.display()
            ));
        }
        _ => {}
    }
    fs::create_dir_all(runtime_root.join(".local")).map_err(|err| {
        format!(
            "Cannot create the Mesh Studio runtime directory {}: {err}",
            runtime_root.display()
        )
    })
}

/// Copy one file to a temporary sibling and rename it over the destination.
fn atomic_copy(source: &Path, destination: &Path, executable: bool) -> Result<(), String> {
    let parent = destination.parent().ok_or_else(|| {
        format!(
            "Mesh Studio destination has no parent directory: {}",
            destination.display()
        )
    })?;
    fs::create_dir_all(parent).map_err(|err| {
        format!(
            "Cannot create Mesh Studio directory {}: {err}",
            parent.display()
        )
    })?;
    let temp = unique_temp_path(parent, "file");

    let result = (|| -> std::io::Result<()> {
        fs::copy(source, &temp)?;
        fs::File::open(&temp)?.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&temp, fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = executable;
        fs::rename(&temp, destination)?;
        Ok(())
    })();

    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "Cannot install Mesh Studio file {}: {err}",
            destination.display()
        ));
    }
    Ok(())
}

fn unique_temp_path(dir: &Path, tag: &str) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".flip-tmp-{}-{counter}-{tag}", std::process::id()))
}

fn hash_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path)
        .map_err(|err| format!("Cannot read Mesh Studio file {}: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| format!("Cannot read Mesh Studio file {}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// `true` only for a real file: symlinks are reported by `symlink_metadata`
/// as links, so they are treated as stale and replaced by the atomic rename.
fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

fn is_executable(rel: &str) -> bool {
    rel == "Mesh Studio.command" || (rel.starts_with("scripts/") && rel.ends_with(".sh"))
}

fn is_prunable(rel: &str) -> bool {
    rel != MANIFEST_FILE && !rel.split('/').next().is_some_and(|first| first == ".local")
}

/// Reject absolute paths and `..` components. Every path handled by this module
/// is a constant from [`BUNDLED_FILES`] or an entry of a manifest this module
/// wrote, so anything else is treated as untrusted.
fn safe_relative(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err("Empty Mesh Studio resource path".to_string());
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!("Absolute Mesh Studio resource path: {rel}"));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return Err(format!("Unsafe Mesh Studio resource path: {rel}")),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("Empty Mesh Studio resource path: {rel}"));
    }
    Ok(out)
}

fn read_manifest(runtime_root: &Path) -> BTreeMap<String, String> {
    let Ok(raw) = fs::read_to_string(runtime_root.join(MANIFEST_FILE)) else {
        return BTreeMap::new();
    };
    let mut lines = raw.lines();
    if lines.next() != Some(MANIFEST_HEADER) {
        return BTreeMap::new();
    }
    let mut files = BTreeMap::new();
    for line in lines {
        if let Some((hash, rel)) = line.split_once('\t') {
            if hash.len() == 64 && !rel.is_empty() {
                files.insert(rel.to_string(), hash.to_string());
            }
        }
    }
    files
}

fn write_manifest(runtime_root: &Path, files: &BTreeMap<String, String>) -> Result<(), String> {
    let mut text = String::from(MANIFEST_HEADER);
    text.push('\n');
    for (rel, hash) in files {
        text.push_str(hash);
        text.push('\t');
        text.push_str(rel);
        text.push('\n');
    }
    let destination = runtime_root.join(MANIFEST_FILE);
    let temp = unique_temp_path(runtime_root, "manifest");
    let result = (|| -> std::io::Result<()> {
        fs::write(&temp, text.as_bytes())?;
        fs::File::open(&temp)?.sync_all()?;
        fs::rename(&temp, &destination)?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "Cannot write the Mesh Studio runtime manifest {}: {err}",
            destination.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(unique_temp_path(Path::new(""), tag));
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir(path)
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

    fn write_bundle(root: &Path) -> Vec<(&'static str, String)> {
        let mut written = Vec::new();
        for rel in BUNDLED_FILES {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            let content = format!("// bundled {rel}\n");
            fs::write(&path, &content).expect("write bundle file");
            written.push((*rel, content));
        }
        // Machine-specific, cached, test-only or weight files that sit in the
        // checkout but must never be bundled or copied.
        for (rel, content) in [
            (".local/venv/bin/python", "#!/bin/sh\n"),
            ("mesh_studio/__pycache__/pipeline.cpython-311.pyc", "cache"),
            ("tests/test_pipeline.py", "test"),
            ("backends/weights.safetensors", "weights"),
        ] {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, content).expect("write extra file");
        }
        written
    }

    fn assert_no_temp_files(root: &Path) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).expect("read dir") {
                let entry = entry.expect("entry");
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.starts_with(".flip-tmp-"), "leftover temp file {name}");
                if entry.file_type().expect("file type").is_dir() {
                    stack.push(entry.path());
                }
            }
        }
    }

    #[test]
    fn bundled_list_is_safe_and_minimal() {
        assert!(!BUNDLED_FILES.is_empty());
        for rel in BUNDLED_FILES {
            safe_relative(rel).unwrap_or_else(|err| panic!("{rel}: {err}"));
            let lower = rel.to_ascii_lowercase();
            for forbidden in [
                ".local/",
                "tests/",
                "__pycache__",
                "weights",
                ".pyc",
                ".onnx",
                ".safetensors",
                ".ckpt",
                ".pth",
            ] {
                assert!(
                    !lower.contains(forbidden),
                    "{rel} must not be bundled (contains {forbidden})"
                );
            }
        }
        for required in [
            "LICENSE",
            "THIRD_PARTY.md",
            "README.md",
            "macos/MeshStudio.swift",
            "Mesh Studio.command",
            "mesh_studio/__main__.py",
            "mesh_studio/fragments.py",
        ] {
            assert!(BUNDLED_FILES.contains(&required), "missing {required}");
        }
        assert!(BUNDLED_FILES
            .iter()
            .any(|rel| rel.starts_with("scripts/setup_")));
        assert!(BUNDLED_FILES.contains(&"backends/tripo.py"));
        assert!(BUNDLED_FILES.contains(&"backends/upscale.py"));
        assert!(BUNDLED_FILES.contains(&"backends/trellis.py"));
        assert!(BUNDLED_FILES.contains(&"scripts/setup_trellis.sh"));
    }

    #[test]
    fn tauri_resource_map_lists_exactly_the_bundled_files() {
        // The bundle list and the resource map in tauri.conf.json are two
        // hand-kept copies of the same set: a file added to one but not the
        // other is either missing at runtime or shipped without being copied.
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json");
        let raw = fs::read_to_string(&config_path).expect("read tauri.conf.json");
        let config: serde_json::Value = serde_json::from_str(&raw).expect("parse tauri.conf.json");
        let resources = config["bundle"]["resources"]
            .as_object()
            .expect("bundle.resources is an object");

        let prefix = "../tools/mesh-studio/";
        let mut mapped: Vec<(String, String)> = resources
            .iter()
            .filter_map(|(source, target)| {
                let rel = source.strip_prefix(prefix)?;
                Some((
                    rel.to_string(),
                    target.as_str().unwrap_or_default().to_string(),
                ))
            })
            .collect();
        mapped.sort();

        let mut expected: Vec<(String, String)> = BUNDLED_FILES
            .iter()
            .map(|rel| ((*rel).to_string(), format!("mesh-studio/{rel}")))
            .collect();
        expected.sort();

        assert_eq!(mapped, expected);
    }

    #[test]
    fn safe_relative_rejects_absolute_and_parent_paths() {
        for bad in ["", "/etc/passwd", "../escape", "a/../../b", "./a"] {
            assert!(safe_relative(bad).is_err(), "{bad:?} must be rejected");
        }
        assert_eq!(
            safe_relative("mesh_studio/__main__.py").unwrap(),
            PathBuf::from("mesh_studio").join("__main__.py")
        );
    }

    #[test]
    fn materialize_copies_only_trusted_files() {
        let bundle = TempDir::new("bundle");
        let parent = TempDir::new("parent");
        let runtime = parent.path().join("mesh-studio");
        let written = write_bundle(bundle.path());

        let root = materialize(bundle.path(), &runtime).expect("materialize");
        assert_eq!(root, runtime);

        for (rel, content) in &written {
            assert_eq!(
                fs::read_to_string(runtime.join(rel)).expect("read installed file"),
                *content,
                "{rel}"
            );
        }
        assert!(runtime.join(".local").is_dir());
        assert!(!runtime.join(".local/venv").exists());
        assert!(!runtime.join("tests").exists());
        assert!(!runtime.join("mesh_studio/__pycache__").exists());
        assert!(!runtime.join("backends/weights.safetensors").exists());
        assert_no_temp_files(&runtime);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let launcher = fs::metadata(runtime.join("Mesh Studio.command"))
                .expect("launcher")
                .permissions()
                .mode();
            assert_ne!(launcher & 0o111, 0, "launcher must stay executable");
            let setup = fs::metadata(runtime.join("scripts/setup_tripo.sh"))
                .expect("setup script")
                .permissions()
                .mode();
            assert_ne!(setup & 0o111, 0, "setup scripts must stay executable");
            let readme = fs::metadata(runtime.join("README.md"))
                .expect("readme")
                .permissions()
                .mode();
            assert_eq!(readme & 0o777, 0o644);
        }
    }

    #[cfg(unix)]
    #[test]
    fn materialize_is_idempotent_and_preserves_local_state() {
        use std::os::unix::fs::MetadataExt;

        let bundle = TempDir::new("bundle");
        let parent = TempDir::new("parent");
        let runtime = parent.path().join("mesh-studio");
        write_bundle(bundle.path());

        materialize(bundle.path(), &runtime).expect("first materialize");
        let before = fs::metadata(runtime.join("README.md"))
            .expect("readme")
            .ino();

        fs::create_dir_all(runtime.join(".local/upscale/bin")).expect("mkdir");
        fs::write(runtime.join(".local/upscale/bin/python"), "local venv").expect("write");
        fs::write(runtime.join("user-notes.txt"), "keep me").expect("write");

        materialize(bundle.path(), &runtime).expect("second materialize");

        let after = fs::metadata(runtime.join("README.md"))
            .expect("readme")
            .ino();
        assert_eq!(before, after, "unchanged files must not be rewritten");
        assert_eq!(
            fs::read_to_string(runtime.join(".local/upscale/bin/python")).expect("read"),
            "local venv"
        );
        assert_eq!(
            fs::read_to_string(runtime.join("user-notes.txt")).expect("read"),
            "keep me"
        );
    }

    #[test]
    fn materialize_repairs_tampered_files_and_prunes_only_its_own_stale_files() {
        let bundle = TempDir::new("bundle");
        let parent = TempDir::new("parent");
        let runtime = parent.path().join("mesh-studio");
        write_bundle(bundle.path());
        materialize(bundle.path(), &runtime).expect("first materialize");

        fs::write(runtime.join("backends/bake.py"), "tampered").expect("tamper");
        fs::write(runtime.join("backends/removed_backend.py"), "old").expect("write stale");

        let mut manifest = fs::read_to_string(runtime.join(MANIFEST_FILE)).expect("manifest");
        manifest.push_str(&format!(
            "{}\tbackends/removed_backend.py\n",
            "0".repeat(64)
        ));
        // A hostile or legacy entry must never delete outside the runtime root.
        fs::write(parent.path().join("outside.txt"), "keep").expect("write outside");
        manifest.push_str(&format!("{}\t../outside.txt\n", "0".repeat(64)));
        fs::write(runtime.join(MANIFEST_FILE), manifest).expect("write manifest");

        materialize(bundle.path(), &runtime).expect("second materialize");

        assert_eq!(
            fs::read_to_string(runtime.join("backends/bake.py")).expect("read"),
            fs::read_to_string(bundle.path().join("backends/bake.py")).expect("read bundle"),
            "tampered files are restored from the trusted bundle"
        );
        assert!(!runtime.join("backends/removed_backend.py").exists());
        assert!(parent.path().join("outside.txt").exists());
    }

    #[test]
    fn materialize_fails_without_partial_runtime_when_a_bundled_file_is_missing() {
        let bundle = TempDir::new("bundle");
        let parent = TempDir::new("parent");
        let runtime = parent.path().join("mesh-studio");
        write_bundle(bundle.path());
        fs::remove_file(bundle.path().join("mesh_studio/pipeline.py")).expect("remove");

        let err = materialize(bundle.path(), &runtime).expect_err("must fail");
        assert!(err.contains("pipeline.py"), "{err}");
        assert!(
            !runtime.exists(),
            "the runtime directory must not be created before the bundle is validated"
        );
    }

    #[cfg(unix)]
    #[test]
    fn materialize_refuses_a_symlinked_runtime_root() {
        let bundle = TempDir::new("bundle");
        let parent = TempDir::new("parent");
        let elsewhere = parent.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("mkdir");
        let runtime = parent.path().join("mesh-studio");
        std::os::unix::fs::symlink(&elsewhere, &runtime).expect("symlink");
        write_bundle(bundle.path());

        let err = materialize(bundle.path(), &runtime).expect_err("must fail");
        assert!(err.contains("symlink"), "{err}");
        assert!(
            fs::read_dir(&elsewhere).expect("read").next().is_none(),
            "nothing may be written through the symlink"
        );
    }

    #[test]
    fn gui_path_prefers_user_toolchains_and_deduplicates() {
        let home = Path::new("/Users/example");
        let path = gui_path_for_home(Some(home));
        let entries: Vec<&str> = path.split(':').collect();

        #[cfg(target_os = "linux")]
        {
            assert_eq!(entries.first().copied(), Some("/Users/example/.local/bin"));
            assert!(entries.contains(&"/Users/example/.cargo/bin"));
            assert!(entries.contains(&"/Users/example/.local/share/mise/shims"));
            assert!(entries.contains(&"/usr/local/bin"));
            assert!(entries.contains(&"/usr/bin"));
            assert!(entries.contains(&"/bin"));
            assert!(!entries.contains(&"/opt/homebrew/bin"));
            assert_eq!(entries.last().copied(), Some("/bin"));
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(entries.first().copied(), Some("/opt/homebrew/bin"));
            let cargo = entries
                .iter()
                .position(|entry| *entry == "/Users/example/.cargo/bin")
                .expect("cargo bin");
            let local = entries
                .iter()
                .position(|entry| *entry == "/Users/example/.local/bin")
                .expect("local bin");
            let system = entries
                .iter()
                .position(|entry| *entry == "/usr/bin")
                .expect("system bin");
            assert!(cargo < system && local < system);
            assert_eq!(entries.last().copied(), Some("/sbin"));
            // swiftc from the Xcode command line tools lives in /usr/bin.
            assert!(entries.contains(&"/usr/bin"));
        }

        let mut sorted = entries.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), entries.len(), "no duplicate entries");
    }

    #[test]
    fn gui_path_without_home_still_has_system_and_brew_dirs() {
        let path = gui_path_for_home(None);
        #[cfg(target_os = "linux")]
        let expected = ["/usr/local/bin", "/usr/bin", "/bin"];
        #[cfg(not(target_os = "linux"))]
        let expected = [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ];
        for expected in expected {
            assert!(
                path.split(':').any(|entry| entry == expected),
                "{expected} missing from {path}"
            );
        }
        assert!(!path.is_empty());
        assert!(!path.ends_with(':'));
    }

    #[test]
    fn configure_sets_a_gui_safe_path_and_drops_project_environment() {
        let mut command = Command::new("/bin/sh");
        configure(&mut command);

        let envs: Vec<(OsString, Option<OsString>)> = command
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(|value| value.to_os_string())))
            .collect();

        let path = envs
            .iter()
            .find(|(key, _)| key.to_string_lossy() == "PATH")
            .and_then(|(_, value)| value.as_ref())
            .expect("PATH is set")
            .to_string_lossy()
            .into_owned();
        #[cfg(target_os = "macos")]
        let expected_dirs = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];
        #[cfg(not(target_os = "macos"))]
        let expected_dirs = ["/usr/local/bin", "/usr/bin", "/bin"];
        for expected in expected_dirs {
            assert!(path.split(':').any(|entry| entry == expected), "{expected}");
        }
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            assert!(path
                .split(':')
                .any(|entry| Path::new(entry) == home.join(".cargo/bin")));
            assert!(path
                .split(':')
                .any(|entry| Path::new(entry) == home.join(".local/bin")));
        }

        for key in [
            "VIRTUAL_ENV",
            "CONDA_PREFIX",
            "PYTHONPATH",
            "PYTHONHOME",
            "MESH_STUDIO_ROOT",
            "__PYVENV_LAUNCHER__",
        ] {
            let entry = envs
                .iter()
                .find(|(name, _)| name.to_string_lossy() == key)
                .unwrap_or_else(|| panic!("{key} must be explicitly cleared"));
            assert!(entry.1.is_none(), "{key} must be removed, not set");
        }
    }
}
