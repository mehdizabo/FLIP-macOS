use crate::core::logging::log_event;
use crate::core::policy::{ext_lower, MAX_CONTAINER_EXPANDED_BYTES};
use crate::engines::bridge::{
    clamp_audio_peaks_buckets, run_external_command, AudioPeaksResult, BridgeError,
    ClipboardInspect, FinderContext, PermissionsStatus, PickFileResult, RevealResult,
    ThumbnailResult,
};
use crate::engines::{audio_linux, document, image_tools};
use ::image::codecs::jpeg::JpegEncoder;
use ::image::imageops::FilterType;
use ::image::{DynamicImage, GenericImageView, ImageBuffer, ImageFormat, Rgb, Rgba};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Dictionary, Document, Object, Stream};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Cursor, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::sync::Arc;
use uuid::Uuid;
use zip::ZipArchive;

const MAX_IMAGE_PIXELS: u64 = 40_000_000;
const MAX_SVG_BYTES: u64 = 20 * 1024 * 1024;
const MAX_HTML_BYTES: u64 = 20 * 1024 * 1024;
const MAX_PDF_PAGES: usize = 200;

struct TempWorkDir {
    path: PathBuf,
}

impl TempWorkDir {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("flip-linux-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn find_tool(binary_name: &str) -> Option<PathBuf> {
    for prefix in ["/usr/local/bin", "/usr/bin", "/bin", "/snap/bin"] {
        let p = Path::new(prefix).join(binary_name);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(binary_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

pub fn permissions(
    _prompt_ax: bool,
    _open_ax: bool,
    _open_automation: bool,
) -> Result<PermissionsStatus, BridgeError> {
    Ok(PermissionsStatus {
        accessibility: true,
        automation_finder: "granted".to_string(),
        input_monitoring: true,
        backend: None,
    })
}

// ---------------------------------------------------------------------------
// Linux "finder context": resolve the folder of the file-manager window the
// user is interacting with, so `flip wheel` targets THERE instead of always
// falling back to the configured fallback folder (Desktop).
//
// folio (and most Linux file managers) expose no API for their current
// folder: no AT-SPI accessibility tree on this machine, and
// org.freedesktop.FileManager1 has no "current folder" method. Hyprland does
// report every window (class, title, geometry, focus history) via
// `hyprctl clients -j`, and folio's title is the current folder's NAME.
// Strategy:
//   1. read Hyprland windows + cursor position (best-effort, time-boxed);
//   2. pick the file-manager window under the cursor, else the focused
//      file-manager window;
//   3. resolve its title to a REAL existing directory: absolute-path titles
//      directly; otherwise the title as a child of $HOME, of the XDG user
//      dirs and of the file-manager bookmarks — accepted ONLY when exactly
//      one existing directory matches (never guess between two);
//   4. on any failure return an empty target_folder so the caller falls back
//      exactly as before, and log the reason so the fallback is diagnosable.
// This module is cfg(target_os = "linux")-gated upstream, so macOS keeps its
// native Finder bridge untouched. The parsing/resolution helpers below are
// pure (strings/paths in, Option out) and unit-tested at the end of this
// file; process spawning is confined to `resolve_linux_finder_folder` and
// `run_hyprctl_capture`.

const HYPRCTL_TIMEOUT: Duration = Duration::from_secs(2);

/// Window classes treated as file managers. Matched case-insensitively, plus
/// `.name` / `-name` app-id suffixes for the well-known managers.
pub(crate) const FILE_MANAGER_CLASSES: &[&str] = &[
    "folio",
    "nautilus",
    "org.gnome.nautilus",
    "dolphin",
    "org.kde.dolphin",
    "thunar",
    "nemo",
    "caja",
    "pcmanfm",
    "pcmanfm-qt",
    "org.pantheon.files",
    "io.elementary.files",
    "krusader",
];

/// One Hyprland toplevel window as reported by `hyprctl clients -j`.
#[derive(Debug, Clone, PartialEq)]
pub struct HyprWindow {
    pub address: String,
    pub class: String,
    pub title: String,
    pub at: (f64, f64),
    pub size: (f64, f64),
    pub focus_history_id: Option<i64>,
    pub hidden: bool,
    pub pid: Option<i64>,
}

fn hypr_xy(value: Option<&Value>) -> Option<(f64, f64)> {
    let arr = value?.as_array()?;
    if arr.len() < 2 {
        return None;
    }
    Some((arr[0].as_f64()?, arr[1].as_f64()?))
}

fn hypr_window_from_json(item: &Value) -> Option<HyprWindow> {
    if item.get("mapped").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let class = item.get("class")?.as_str()?.trim().to_string();
    if class.is_empty() {
        return None;
    }
    Some(HyprWindow {
        address: item
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        class,
        title: item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        at: hypr_xy(item.get("at"))?,
        size: hypr_xy(item.get("size"))?,
        focus_history_id: item.get("focusHistoryID").and_then(Value::as_i64),
        hidden: item.get("hidden").and_then(Value::as_bool).unwrap_or(false),
        pid: item.get("pid").and_then(Value::as_i64),
    })
}

/// Parses `hyprctl clients -j` output. `None` on empty/garbage/non-array
/// input; entries without a usable class/geometry are skipped, never fatal.
pub fn parse_hyprctl_clients(json_text: &str) -> Option<Vec<HyprWindow>> {
    let value: Value = serde_json::from_str(json_text.trim()).ok()?;
    let arr = value.as_array()?;
    let mut out = Vec::new();
    for item in arr {
        if let Some(window) = hypr_window_from_json(item) {
            out.push(window);
        }
    }
    Some(out)
}

/// Parses a single `hyprctl activewindow -j` object. `None` on
/// empty/garbage input (Hyprland prints `{}` when nothing is focused).
pub fn parse_hyprctl_activewindow(json_text: &str) -> Option<HyprWindow> {
    let value: Value = serde_json::from_str(json_text.trim()).ok()?;
    if value.as_object().is_some_and(|obj| obj.is_empty()) {
        return None;
    }
    hypr_window_from_json(&value)
}

/// Parses `hyprctl cursorpos` output (`"X, Y"`, logical compositor coords).
pub fn parse_hyprctl_cursorpos(output: &str) -> Option<(f64, f64)> {
    let (x_str, y_str) = output.trim().split_once(',')?;
    Some((x_str.trim().parse().ok()?, y_str.trim().parse().ok()?))
}

pub fn is_file_manager_class(class: &str) -> bool {
    let lower = class.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "flip" {
        return false;
    }
    if FILE_MANAGER_CLASSES.contains(&lower.as_str()) {
        return true;
    }
    // App-id variants such as org.gnome.Nautilus / org.kde.dolphin.
    ["nautilus", "dolphin", "thunar", "pcmanfm", "folio"]
        .iter()
        .any(|name| {
            lower == *name
                || lower.ends_with(&format!(".{name}"))
                || lower.ends_with(&format!("-{name}"))
        })
}

fn point_in_window(window: &HyprWindow, x: f64, y: f64) -> bool {
    window.size.0 > 0.0
        && window.size.1 > 0.0
        && x >= window.at.0
        && x < window.at.0 + window.size.0
        && y >= window.at.1
        && y < window.at.1 + window.size.1
}

fn window_priority(window: &HyprWindow) -> (i64, i64) {
    (
        window.focus_history_id.unwrap_or(i64::MAX),
        (window.size.0 * window.size.1) as i64,
    )
}

/// Picks the file-manager window to interrogate: the one under the cursor
/// (most recently focused, then smallest, wins overlaps), else the focused
/// (`focusHistoryID == 0`) file-manager window. `None` when a file manager is
/// neither under the cursor nor focused — the caller then falls back, exactly
/// as before, instead of targeting some unrelated background window.
pub fn pick_file_manager_window(
    windows: &[HyprWindow],
    cursor: Option<(f64, f64)>,
) -> Option<&HyprWindow> {
    let managers: Vec<&HyprWindow> = windows
        .iter()
        .filter(|w| !w.hidden && is_file_manager_class(&w.class))
        .collect();
    if let Some((cx, cy)) = cursor {
        let mut best: Option<&HyprWindow> = None;
        for window in &managers {
            if point_in_window(window, cx, cy)
                && best.is_none_or(|b| window_priority(window) < window_priority(b))
            {
                best = Some(window);
            }
        }
        if best.is_some() {
            return best;
        }
    }
    let mut best: Option<&HyprWindow> = None;
    for window in &managers {
        if window.focus_history_id == Some(0)
            && best.is_none_or(|b| window_priority(window) < window_priority(b))
        {
            best = Some(window);
        }
    }
    best
}

fn same_directory(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn push_unique_dir(matches: &mut Vec<PathBuf>, candidate: PathBuf) {
    if candidate.is_dir() && !matches.iter().any(|m| same_directory(m, &candidate)) {
        matches.push(candidate);
    }
}

/// Resolves a file-manager window title (folio shows the folder NAME only,
/// e.g. "Documents") to a real existing directory. Deterministic rules:
/// an absolute-path title must itself be an existing directory; "Home"
/// resolves to $HOME; otherwise the title is tried as a child of $HOME, of
/// each `search_roots` entry (XDG user dirs, file-manager bookmarks) and of
/// every ancestor of `known_folder` (when a known folder is available).
/// The result is accepted ONLY when exactly one existing directory matches;
/// zero or several matches return `None` so the caller falls back rather
/// than guessing. Relative-path titles (containing '/') are rejected.
pub fn resolve_title_to_directory(
    title: &str,
    home: Option<&Path>,
    search_roots: &[PathBuf],
    known_folder: Option<&Path>,
) -> Option<PathBuf> {
    let title = title.trim();
    if title.is_empty() {
        return None;
    }
    let title_path = Path::new(title);
    if title_path.is_absolute() {
        return title_path.is_dir().then(|| title_path.to_path_buf());
    }
    if title.contains('/') {
        return None;
    }
    if title.eq_ignore_ascii_case("home") {
        if let Some(home) = home.filter(|h| h.is_dir()) {
            return Some(home.to_path_buf());
        }
        return None;
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        push_unique_dir(&mut matches, home.join(title));
    }
    for root in search_roots {
        push_unique_dir(&mut matches, root.join(title));
    }
    if let Some(known) = known_folder {
        let mut ancestor: Option<&Path> = Some(known);
        let mut depth = 0usize;
        while let Some(dir) = ancestor {
            push_unique_dir(&mut matches, dir.join(title));
            depth += 1;
            if depth > 16 {
                break;
            }
            ancestor = dir.parent();
        }
    }
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

/// Accepts a file manager's working directory as its current folder, but only
/// when it agrees with the window title. Folio changes its working directory as
/// it navigates and titles its window with the folder name ("Home" for $HOME);
/// the comparison rejects managers whose working directory never moves.
pub fn folder_from_working_directory(
    cwd: &Path,
    title: &str,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let title = title.trim();
    if title.is_empty() || !cwd.is_dir() {
        return None;
    }
    let is_home = home.is_some_and(|h| same_directory(h, cwd));
    let matches_title = cwd.file_name().is_some_and(|name| name.to_string_lossy() == title)
        || Path::new(title) == cwd
        || (is_home && title.eq_ignore_ascii_case("home"));
    matches_title.then(|| cwd.to_path_buf())
}

/// Parses `~/.config/user-dirs.dirs` content into the existing directories
/// it names (expanding `$HOME` / `${HOME}`), in file order, de-duplicated.
pub fn parse_user_dirs_conf(content: &str, home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().ends_with("_DIR") {
            continue;
        }
        let home_str = home.to_string_lossy();
        let expanded = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .replace("${HOME}", home_str.as_ref())
            .replace("$HOME", home_str.as_ref());
        let path = PathBuf::from(expanded);
        if path.is_absolute() && path.is_dir() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
        {
            if let Ok(byte) = u8::from_str_radix(
                std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""),
                16,
            ) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let path_str = if let Some(stripped) = rest.strip_prefix("localhost/") {
        format!("/{stripped}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        // file://host/path — drop the host segment.
        let slash = rest.find('/')?;
        rest[slash..].to_string()
    };
    if path_str.is_empty() {
        return None;
    }
    Some(PathBuf::from(percent_decode(&path_str)))
}

/// Parses folio's `bookmarks.json` ([{"label": ..., "uri": "file:///..."}])
/// into directories. Garbage in, empty vec out.
pub fn parse_folio_bookmarks_json(text: &str) -> Vec<PathBuf> {
    let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
        return Vec::new();
    };
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for item in arr {
        if let Some(uri) = item.get("uri").and_then(Value::as_str) {
            if let Some(path) = file_uri_to_path(uri) {
                if !out.contains(&path) {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// Parses a GTK bookmarks file (one `file:///... [label]` per line).
pub fn parse_gtk_bookmarks(text: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        let token = line.split_whitespace().next().unwrap_or_default();
        if let Some(path) = file_uri_to_path(token) {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

struct LinuxFinderResolution {
    folder: Option<PathBuf>,
    source: &'static str,
    window_class: String,
    window_title: String,
}

impl LinuxFinderResolution {
    fn unresolved(source: &'static str) -> Self {
        Self {
            folder: None,
            source,
            window_class: String::new(),
            window_title: String::new(),
        }
    }
}

/// Runs `hyprctl` capturing stdout, time-boxed, never panicking. Sets
/// `HYPRLAND_INSTANCE_SIGNATURE` from the live socket directory when the
/// process environment lacks it (bind-launched `flip wheel` invocations),
/// reusing linux_session's helper. Returns `None` on any failure.
pub(crate) fn run_hyprctl_capture(exe: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::host::linux_session::apply_hyprland_signature_env(&mut command);
    let mut child = command.spawn().ok()?;
    let mut stdout_pipe = child.stdout.take()?;
    let read_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout_pipe.read_to_string(&mut buf);
        buf
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= HYPRCTL_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = read_handle.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    };
    let text = read_handle.join().unwrap_or_default();
    if !status.success() || text.trim().is_empty() {
        return None;
    }
    Some(text)
}

fn bookmark_search_files(home: Option<&Path>) -> Vec<(PathBuf, bool)> {
    // (path, is_folio_json)
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".config")));
    let Some(config_home) = config_home else {
        return Vec::new();
    };
    vec![
        (config_home.join("folio").join("bookmarks.json"), true),
        (config_home.join("gtk-3.0").join("bookmarks"), false),
    ]
}

/// Impure shell: ask Hyprland for windows/cursor, pick the relevant
/// file-manager window and resolve its title. Every failure path returns
/// `folder: None` with a machine-readable `source` for the events log.
fn resolve_linux_finder_folder() -> LinuxFinderResolution {
    let Some(hyprctl) = find_tool("hyprctl") else {
        return LinuxFinderResolution::unresolved("hyprctl-missing");
    };
    let Some(clients_text) = run_hyprctl_capture(&hyprctl, &["clients", "-j"]) else {
        return LinuxFinderResolution::unresolved("hyprctl-clients-failed");
    };
    let Some(windows) = parse_hyprctl_clients(&clients_text) else {
        return LinuxFinderResolution::unresolved("hyprctl-clients-unparseable");
    };
    if !windows.iter().any(|w| is_file_manager_class(&w.class)) {
        return LinuxFinderResolution::unresolved("no-file-manager-window");
    }
    let cursor = run_hyprctl_capture(&hyprctl, &["cursorpos"])
        .and_then(|text| parse_hyprctl_cursorpos(&text));
    let picked = pick_file_manager_window(&windows, cursor).cloned().or_else(|| {
        // No focused file manager in the clients list (older Hyprland may
        // omit focusHistoryID): ask the compositor directly, best-effort.
        run_hyprctl_capture(&hyprctl, &["activewindow", "-j"])
            .and_then(|text| parse_hyprctl_activewindow(&text))
            .filter(|w| is_file_manager_class(&w.class))
    });
    let Some(window) = picked else {
        return LinuxFinderResolution::unresolved("no-file-manager-window-at-cursor-or-focused");
    };

    let home = dirs::home_dir();
    let working_dir = window
        .pid
        .filter(|pid| *pid > 0)
        .and_then(|pid| fs::read_link(format!("/proc/{pid}/cwd")).ok());
    if let Some(folder) = working_dir
        .and_then(|cwd| folder_from_working_directory(&cwd, &window.title, home.as_deref()))
    {
        return LinuxFinderResolution {
            folder: Some(folder),
            source: "file-manager-working-directory",
            window_class: window.class,
            window_title: window.title,
        };
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push_root = |path: PathBuf| {
        if path.is_dir() && !roots.contains(&path) {
            roots.push(path);
        }
    };
    if let Some(home_dir) = &home {
        if let Ok(conf) = fs::read_to_string(home_dir.join(".config").join("user-dirs.dirs")) {
            for dir in parse_user_dirs_conf(&conf, home_dir) {
                push_root(dir);
            }
        }
    }
    for key in [
        "XDG_DOCUMENTS_DIR",
        "XDG_DOWNLOAD_DIR",
        "XDG_PICTURES_DIR",
        "XDG_VIDEOS_DIR",
        "XDG_MUSIC_DIR",
        "XDG_DESKTOP_DIR",
    ] {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                push_root(PathBuf::from(value));
            }
        }
    }
    for (path, is_folio) in bookmark_search_files(home.as_deref()) {
        if let Ok(text) = fs::read_to_string(&path) {
            let dirs = if is_folio {
                parse_folio_bookmarks_json(&text)
            } else {
                parse_gtk_bookmarks(&text)
            };
            for dir in dirs {
                push_root(dir);
            }
        }
    }

    let folder = resolve_title_to_directory(
        &window.title,
        home.as_deref(),
        &roots,
        None,
    );
    LinuxFinderResolution {
        source: if folder.is_some() {
            "hyprland-window-title"
        } else {
            "window-title-unresolved"
        },
        folder,
        window_class: window.class,
        window_title: window.title,
    }
}

pub fn finder_context() -> Result<FinderContext, BridgeError> {
    let resolution = resolve_linux_finder_folder();
    match &resolution.folder {
        Some(folder) => log_event(
            "finder.context.resolved",
            Some(json!({
                "source": resolution.source,
                "windowClass": resolution.window_class,
                "windowTitle": resolution.window_title,
                "targetFolder": folder.to_string_lossy(),
            })),
        ),
        None => log_event(
            "finder.context.unresolved",
            Some(json!({
                "reason": resolution.source,
                "windowClass": resolution.window_class,
                "windowTitle": resolution.window_title,
            })),
        ),
    }
    Ok(FinderContext {
        frontmost_bundle_id: resolution.window_class.clone(),
        // folio exposes no selection API on Linux today; stays empty so the
        // drag/wheel paths behave exactly as before.
        selected_files: Vec::new(),
        target_folder: resolution
            .folder
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        automation_granted: true,
        error: None,
    })
}


fn path_to_file_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let bytes = abs.as_os_str().as_bytes();
    let mut out = String::from("file://");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Picks the file-manager window already showing `folder`, most recently
/// focused first. `cwd_of` maps a window's process to its working directory.
pub fn window_showing_folder<'a>(
    windows: &'a [HyprWindow],
    folder: &Path,
    home: Option<&Path>,
    cwd_of: impl Fn(i64) -> Option<PathBuf>,
) -> Option<&'a HyprWindow> {
    windows
        .iter()
        .filter(|w| !w.hidden && is_file_manager_class(&w.class))
        .filter(|w| {
            w.pid
                .filter(|pid| *pid > 0)
                .and_then(&cwd_of)
                .and_then(|cwd| folder_from_working_directory(&cwd, &w.title, home))
                .is_some_and(|shown| same_directory(&shown, folder))
        })
        .min_by_key(|w| w.focus_history_id.unwrap_or(i64::MAX))
}

/// Focuses an open window on `folder` instead of revealing it again: Folio
/// opens one more window for every request, even for a folder on screen.
fn focus_window_showing(folder: &Path) -> bool {
    let Some(hyprctl) = find_tool("hyprctl") else {
        return false;
    };
    let Some(windows) = run_hyprctl_capture(&hyprctl, &["clients", "-j"])
        .and_then(|text| parse_hyprctl_clients(&text))
    else {
        return false;
    };
    let home = dirs::home_dir();
    let Some(window) = window_showing_folder(&windows, folder, home.as_deref(), |pid| {
        fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }) else {
        return false;
    };
    let selector = format!("address:{}", window.address);
    let lua = format!("hl.dispatch(hl.dsp.focus({{window=\"{selector}\"}}))");
    let answered_ok = |args: &[&str]| {
        run_hyprctl_capture(&hyprctl, args).is_some_and(|reply| reply.trim() == "ok")
    };
    // Lua configuration first, then the classic dispatcher syntax.
    answered_ok(&["eval", &lua]) || answered_ok(&["dispatch", "focuswindow", &selector])
}

pub fn finder_reveal(paths: &[&Path], _rename: bool) -> Result<RevealResult, BridgeError> {
    if paths.is_empty() {
        return Ok(RevealResult {
            ok: false,
            rename_triggered: false,
            error: Some("No paths supplied".to_string()),
        });
    }

    if paths[0].parent().is_some_and(focus_window_showing) {
        return Ok(RevealResult {
            ok: true,
            rename_triggered: false,
            error: None,
        });
    }

    if let Some(gdbus) = find_tool("gdbus") {
        let uris: Vec<String> = paths
            .iter()
            .map(|p| format!("'{}'", path_to_file_uri(p)))
            .collect();
        let gvariant_array = format!("[{}]", uris.join(","));
        let args = vec![
            "call".to_string(),
            "--session".to_string(),
            "--dest".to_string(),
            "org.freedesktop.FileManager1".to_string(),
            "--object-path".to_string(),
            "/org/freedesktop/FileManager1".to_string(),
            "--method".to_string(),
            "org.freedesktop.FileManager1.ShowItems".to_string(),
            gvariant_array,
            String::new(),
        ];
        if run_external_command(&gdbus, &args, None, 5, None).is_ok() {
            return Ok(RevealResult {
                ok: true,
                rename_triggered: false,
                error: None,
            });
        }
    }

    let target_dir = if paths[0].is_dir() {
        paths[0]
    } else {
        paths[0].parent().unwrap_or(paths[0])
    };
    if let Some(xdg_open) = find_tool("xdg-open") {
        match Command::new(&xdg_open)
            .arg(target_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(RevealResult {
                    ok: true,
                    rename_triggered: false,
                    error: None,
                });
            }
            Err(err) => {
                return Ok(RevealResult {
                    ok: false,
                    rename_triggered: false,
                    error: Some(err.to_string()),
                });
            }
        }
    }

    Ok(RevealResult {
        ok: false,
        rename_triggered: false,
        error: Some("Neither org.freedesktop.FileManager1 nor xdg-open is available".to_string()),
    })
}

#[derive(Clone, Copy)]
enum ClipboardBackend {
    Wayland,
    X11,
}

fn detect_clipboard_backend() -> Option<(ClipboardBackend, PathBuf)> {
    let wayland_set = std::env::var("WAYLAND_DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if wayland_set {
        if let Some(wl_paste) = find_tool("wl-paste") {
            return Some((ClipboardBackend::Wayland, wl_paste));
        }
    }
    let x11_set = std::env::var("DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if x11_set {
        if let Some(xclip) = find_tool("xclip") {
            return Some((ClipboardBackend::X11, xclip));
        }
    }
    None
}

fn read_clipboard_types(backend: ClipboardBackend, exe: &Path) -> Vec<String> {
    let args: Vec<String> = match backend {
        ClipboardBackend::Wayland => vec!["--list-types".to_string()],
        ClipboardBackend::X11 => vec![
            "-selection".to_string(),
            "clipboard".to_string(),
            "-t".to_string(),
            "TARGETS".to_string(),
            "-o".to_string(),
        ],
    };
    let Ok((stdout, _)) = run_external_command(exe, &args, None, 4, None) else {
        return Vec::new();
    };
    stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn read_clipboard_bytes(
    backend: ClipboardBackend,
    exe: &Path,
    mime: &str,
) -> Result<Vec<u8>, BridgeError> {
    let mut cmd = Command::new(exe);
    match backend {
        ClipboardBackend::Wayland => {
            cmd.args(["--no-newline", "--type", mime]);
        }
        ClipboardBackend::X11 => {
            cmd.args(["-selection", "clipboard", "-t", mime, "-o"]);
        }
    }
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(BridgeError::CommandFailed(
            "clipboard-save".to_string(),
            if err.is_empty() {
                format!("Clipboard read failed for {mime}")
            } else {
                err
            },
        ));
    }
    Ok(out.stdout)
}

fn classify_clipboard_targets(types: &[String]) -> Option<(&'static str, &'static str, String)> {
    let find_exact = |candidates: &[&str]| -> Option<String> {
        for cand in candidates {
            if let Some(found) = types.iter().find(|t| t.eq_ignore_ascii_case(cand)) {
                return Some(found.clone());
            }
        }
        None
    };

    if let Some(mime) = find_exact(&[
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/bmp",
        "image/tiff",
    ]) {
        return Some(("image", "png", mime));
    }
    if let Some(mime) = find_exact(&["application/pdf"]) {
        return Some(("pdf", "pdf", mime));
    }
    if let Some(mime) = find_exact(&["text/rtf", "application/rtf"]) {
        return Some(("rtf", "rtf", mime));
    }
    if let Some(mime) = find_exact(&["text/uri-list"]) {
        return Some(("uri-list", "txt", mime));
    }
    if let Some(mime) = find_exact(&[
        "text/plain;charset=utf-8",
        "text/plain",
        "UTF8_STRING",
        "STRING",
        "TEXT",
    ]) {
        return Some(("text", "txt", mime));
    }
    None
}

pub fn clipboard_inspect() -> Result<ClipboardInspect, BridgeError> {
    let Some((backend, exe)) = detect_clipboard_backend() else {
        return Ok(ClipboardInspect {
            available: false,
            kind: "empty".to_string(),
            extension: String::new(),
            types: Vec::new(),
        });
    };

    let types = read_clipboard_types(backend, &exe);
    if let Some((kind, ext, _)) = classify_clipboard_targets(&types) {
        Ok(ClipboardInspect {
            available: true,
            kind: kind.to_string(),
            extension: ext.to_string(),
            types,
        })
    } else {
        Ok(ClipboardInspect {
            available: false,
            kind: "empty".to_string(),
            extension: String::new(),
            types,
        })
    }
}

pub fn clipboard_save(output_path: &Path) -> Result<Value, BridgeError> {
    if output_path.symlink_metadata().is_ok() {
        return Err(BridgeError::CommandFailed(
            "clipboard-save".to_string(),
            format!("Target path already exists: {}", output_path.display()),
        ));
    }
    let Some((backend, exe)) = detect_clipboard_backend() else {
        return Err(BridgeError::CommandFailed(
            "clipboard-save".to_string(),
            "No Wayland/X11 clipboard tool available (install wl-clipboard or xclip)".to_string(),
        ));
    };

    let types = read_clipboard_types(backend, &exe);
    let Some((kind, _ext, mime)) = classify_clipboard_targets(&types) else {
        return Err(BridgeError::CommandFailed(
            "clipboard-save".to_string(),
            "Clipboard does not contain supported image, PDF, RTF, or text data".to_string(),
        ));
    };

    let raw_bytes = read_clipboard_bytes(backend, &exe, &mime)?;
    if raw_bytes.is_empty() {
        return Err(BridgeError::CommandFailed(
            "clipboard-save".to_string(),
            "Clipboard payload is empty".to_string(),
        ));
    }

    let final_bytes = if kind == "image" && !mime.eq_ignore_ascii_case("image/png") {
        let img = ::image::load_from_memory(&raw_bytes).map_err(|e| {
            BridgeError::CommandFailed(
                "clipboard-save".to_string(),
                format!("Failed to decode clipboard image ({mime}): {e}"),
            )
        })?;
        let mut png_buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_buf), ImageFormat::Png)
            .map_err(|e| {
                BridgeError::CommandFailed(
                    "clipboard-save".to_string(),
                    format!("Failed to encode clipboard image as PNG: {e}"),
                )
            })?;
        png_buf
    } else {
        raw_bytes
    };

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output_path)?;
    file.write_all(&final_bytes)?;
    file.sync_all()?;

    Ok(json!({
        "ok": true,
        "kind": kind,
        "path": output_path.to_string_lossy(),
    }))
}

fn check_image_dimensions_40mp(path: &Path) -> Result<(u32, u32), BridgeError> {
    let reader = ::image::ImageReader::open(path)?
        .with_guessed_format()
        .map_err(|e| BridgeError::CommandFailed("image".into(), format!("Failed to inspect image: {e}")))?;
    if reader.format().is_some() {
        let (w, h) = reader.into_dimensions().map_err(|e| {
            BridgeError::CommandFailed("image".into(), format!("Failed to read image dimensions: {e}"))
        })?;
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
            return Err(BridgeError::CommandFailed(
                "image".into(),
                format!("Image exceeds 40 megapixel safety limit ({w}x{h})"),
            ));
        }
        return Ok((w, h));
    }
    Ok((0, 0))
}

fn apply_exif_orientation(img: DynamicImage, orientation: u16) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn strip_tag_blocks(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}");
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < input.len() {
        if let Some(rel) = lower[i..].find(&open_pat) {
            let start = i + rel;
            let after_name = start + open_pat.len();
            let boundary_ok = lower
                .as_bytes()
                .get(after_name)
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'));
            if !boundary_ok {
                out.push_str(&input[i..after_name]);
                i = after_name;
                continue;
            }
            out.push_str(&input[i..start]);
            let Some(gt_rel) = lower[after_name..].find('>') else {
                break;
            };
            let tag_end = after_name + gt_rel + 1;
            let self_closing = input[after_name..after_name + gt_rel].trim_end().ends_with('/');
            if self_closing {
                i = tag_end;
                continue;
            }
            if let Some(close_rel) = lower[tag_end..].find(&close_pat) {
                let after_close = tag_end + close_rel + close_pat.len();
                if let Some(end_gt) = lower[after_close..].find('>') {
                    i = after_close + end_gt + 1;
                    continue;
                }
            }
            i = tag_end;
        } else {
            out.push_str(&input[i..]);
            break;
        }
    }
    out
}

fn strip_self_closing_tags(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if let Some(rel) = lower[i..].find(&open_pat) {
            let start = i + rel;
            let after_name = start + open_pat.len();
            let boundary_ok = lower
                .as_bytes()
                .get(after_name)
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'));
            if !boundary_ok {
                out.push_str(&input[i..after_name]);
                i = after_name;
                continue;
            }
            out.push_str(&input[i..start]);
            if let Some(gt_rel) = lower[after_name..].find('>') {
                i = after_name + gt_rel + 1;
            } else {
                break;
            }
        } else {
            out.push_str(&input[i..]);
            break;
        }
    }
    out
}

fn strip_bang_directives(input: &str, prefix: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let pat = prefix.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if let Some(rel) = lower[i..].find(&pat) {
            let start = i + rel;
            out.push_str(&input[i..start]);
            if let Some(gt_rel) = input[start..].find('>') {
                i = start + gt_rel + 1;
            } else {
                break;
            }
        } else {
            out.push_str(&input[i..]);
            break;
        }
    }
    out
}

fn is_safe_svg_uri(uri: &str) -> bool {
    let t = uri.trim();
    if t.starts_with('#') {
        return true;
    }
    let low = t.to_ascii_lowercase();
    low.starts_with("data:image/png")
        || low.starts_with("data:image/jpeg")
        || low.starts_with("data:image/jpg")
        || low.starts_with("data:image/gif")
        || low.starts_with("data:image/webp")
        || low.starts_with("data:image/bmp")
        || low.starts_with("data:image/tiff")
}

fn is_safe_html_src_uri(uri: &str) -> bool {
    let low = uri.trim().to_ascii_lowercase();
    low.starts_with("data:image/")
}

fn sanitize_quoted_attrs(
    input: &str,
    attr_names: &[&str],
    replacement: &str,
    keep_if: fn(&str) -> bool,
) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let mut matched_attr: Option<usize> = None;
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'-';
        if prev_ok {
            for name in attr_names {
                if lower[i..].starts_with(name) {
                    let after = i + name.len();
                    let mut j = after;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'=' {
                        matched_attr = Some(j + 1);
                        break;
                    }
                }
            }
        }
        if let Some(mut val_start) = matched_attr {
            while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                val_start += 1;
            }
            if val_start < bytes.len() && (bytes[val_start] == b'"' || bytes[val_start] == b'\'') {
                let q = bytes[val_start];
                let content_start = val_start + 1;
                if let Some(end_rel) = input[content_start..].find(q as char) {
                    let content_end = content_start + end_rel;
                    let val = &input[content_start..content_end];
                    out.push_str(&input[i..content_start]);
                    if keep_if(val) {
                        out.push_str(val);
                    } else {
                        out.push_str(replacement);
                    }
                    out.push(q as char);
                    i = content_end + 1;
                    continue;
                }
            } else {
                let mut val_end = val_start;
                while val_end < bytes.len() && !bytes[val_end].is_ascii_whitespace() && bytes[val_end] != b'>' {
                    val_end += 1;
                }
                let val = &input[val_start..val_end];
                out.push_str(&input[i..val_start]);
                if keep_if(val) {
                    out.push_str(val);
                } else {
                    out.push('"');
                    out.push_str(replacement);
                    out.push('"');
                }
                i = val_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn sanitize_css_imports_and_urls(input: &str, keep_if: fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let mut i = 0;
    while i < input.len() {
        if lower[i..].starts_with("@import") {
            let after = i + 7;
            if lower.as_bytes().get(after).is_some_and(|b| b.is_ascii_whitespace()) {
                let mut j = after;
                let mut quote: Option<u8> = None;
                let bytes = input.as_bytes();
                while j < bytes.len() {
                    let b = bytes[j];
                    if let Some(q) = quote {
                        if b == q {
                            quote = None;
                        }
                    } else if b == b'"' || b == b'\'' {
                        quote = Some(b);
                    } else if b == b';' || b == b'\n' {
                        j += 1;
                        break;
                    } else if b == b'<' {
                        // Stop before closing </style> if @import had no semicolon
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        if lower[i..].starts_with("url(") {
            if let Some(close_rel) = input[i + 4..].find(')') {
                let inner = input[i + 4..i + 4 + close_rel]
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'');
                if !keep_if(inner) {
                    out.push_str("url()");
                    i = i + 4 + close_rel + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn sanitize_svg_for_offline_rasterization(svg: &str) -> String {
    const TRANSPARENT_1X1: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
    let mut out = strip_bang_directives(svg, "<!DOCTYPE");
    out = strip_bang_directives(&out, "<!ENTITY");
    out = strip_bang_directives(&out, "<?xml-stylesheet");
    for tag in ["script", "foreignobject", "iframe", "object"] {
        out = strip_tag_blocks(&out, tag);
    }
    out = strip_self_closing_tags(&out, "embed");
    out = sanitize_quoted_attrs(
        &out,
        &[
            "xlink:href",
            "href",
            "xlink:src",
            "src",
            "srcset",
            "poster",
            "data",
        ],
        TRANSPARENT_1X1,
        is_safe_svg_uri,
    );
    sanitize_css_imports_and_urls(&out, is_safe_svg_uri)
}

fn sanitize_html_for_offline_import(html: &str) -> String {
    let mut out = html.to_string();
    for tag in ["script", "iframe", "object", "frameset"] {
        out = strip_tag_blocks(&out, tag);
    }
    for tag in ["embed", "frame", "link", "base"] {
        out = strip_self_closing_tags(&out, tag);
    }
    out = sanitize_quoted_attrs(
        &out,
        &["srcset", "src", "background", "poster", "data"],
        "#blocked",
        is_safe_html_src_uri,
    );
    out = sanitize_quoted_attrs(&out, &["href"], "#blocked", |uri| {
        !uri.trim().to_ascii_lowercase().starts_with("file:")
    });
    sanitize_css_imports_and_urls(&out, is_safe_html_src_uri)
}

fn parse_svg_dimensions(svg: &str) -> Option<(f64, f64)> {
    let lower = svg.to_ascii_lowercase();
    let svg_start = lower.find("<svg")?;
    let svg_gt = svg[svg_start..].find('>')?;
    let header = &svg[svg_start..svg_start + svg_gt];

    let parse_len_attr = |attr: &str| -> Option<f64> {
        let hlow = header.to_ascii_lowercase();
        let pos = hlow.find(attr)?;
        let after = &header[pos + attr.len()..];
        let eq = after.find('=')?;
        let rest = after[eq + 1..].trim_start();
        let quote = rest.chars().next()?;
        let val = if quote == '"' || quote == '\'' {
            let inner = &rest[1..];
            let end = inner.find(quote)?;
            &inner[..end]
        } else {
            rest.split_whitespace().next()?
        };
        let num_str: String = val
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        num_str.parse::<f64>().ok().filter(|v| *v > 0.0)
    };

    if let (Some(w), Some(h)) = (parse_len_attr("width"), parse_len_attr("height")) {
        return Some((w, h));
    }

    let hlow = header.to_ascii_lowercase();
    if let Some(vb_pos) = hlow.find("viewbox") {
        let after = &header[vb_pos + 7..];
        if let Some(eq) = after.find('=') {
            let rest = after[eq + 1..].trim_start();
            let q = rest.chars().next()?;
            if q == '"' || q == '\'' {
                if let Some(end) = rest[1..].find(q) {
                    let nums: Vec<f64> = rest[1..1 + end]
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .filter(|s| !s.is_empty())
                        .filter_map(|s| s.parse::<f64>().ok())
                        .collect();
                    if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                        return Some((nums[2], nums[3]));
                    }
                }
            }
        }
    }
    None
}

fn rasterize_svg_to_image(
    path: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<DynamicImage, BridgeError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(BridgeError::CommandFailed(
            "svg".into(),
            format!("Refusing symlinked SVG image: {}", path.display()),
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_SVG_BYTES {
        return Err(BridgeError::CommandFailed(
            "svg".into(),
            "SVG image is empty or exceeds 20 MiB limit".to_string(),
        ));
    }

    let raw = fs::read_to_string(path).map_err(|e| {
        BridgeError::CommandFailed("svg".into(), format!("Could not read SVG: {e}"))
    })?;
    if !raw.to_ascii_lowercase().contains("<svg") {
        return Err(BridgeError::CommandFailed(
            "svg".into(),
            "Input is not a valid SVG document".to_string(),
        ));
    }

    let sanitized = sanitize_svg_for_offline_rasterization(&raw);
    let (raw_w, raw_h) = parse_svg_dimensions(&sanitized).unwrap_or((1024.0, 1024.0));
    let max_side = raw_w.max(raw_h);
    let scale = if max_side < 1024.0 {
        1024.0 / max_side
    } else {
        1.0
    };
    let mut out_w = (raw_w * scale).round().max(1.0) as u32;
    let mut out_h = (raw_h * scale).round().max(1.0) as u32;
    if u64::from(out_w) * u64::from(out_h) > MAX_IMAGE_PIXELS {
        let down = (MAX_IMAGE_PIXELS as f64 / (f64::from(out_w) * f64::from(out_h))).sqrt() * 0.99;
        out_w = (f64::from(out_w) * down).floor().max(1.0) as u32;
        out_h = (f64::from(out_h) * down).floor().max(1.0) as u32;
    }

    let tmp = TempWorkDir::new()?;
    let tmp_svg = tmp.path().join("sanitized.svg");
    let tmp_png = tmp.path().join("raster.png");
    fs::write(&tmp_svg, sanitized.as_bytes())?;

    if let Some(rsvg) = find_tool("rsvg-convert") {
        let args = vec![
            "-w".to_string(),
            out_w.to_string(),
            "-h".to_string(),
            out_h.to_string(),
            "-o".to_string(),
            tmp_png.to_string_lossy().into_owned(),
            tmp_svg.to_string_lossy().into_owned(),
        ];
        if run_external_command(&rsvg, &args, None, 30, cancel).is_ok() && tmp_png.is_file() {
            return ::image::open(&tmp_png).map_err(|e| {
                BridgeError::CommandFailed("svg".into(), format!("Failed to open rasterized SVG: {e}"))
            });
        }
    }

    if let Some(inkscape) = find_tool("inkscape") {
        let args = vec![
            tmp_svg.to_string_lossy().into_owned(),
            "--export-type=png".to_string(),
            format!("--export-filename={}", tmp_png.display()),
            format!("--export-width={out_w}"),
            format!("--export-height={out_h}"),
        ];
        if run_external_command(&inkscape, &args, None, 30, cancel).is_ok() && tmp_png.is_file() {
            return ::image::open(&tmp_png).map_err(|e| {
                BridgeError::CommandFailed("svg".into(), format!("Failed to open rasterized SVG: {e}"))
            });
        }
    }

    if let Some(resvg) = find_tool("resvg") {
        let args = vec![
            "--width".to_string(),
            out_w.to_string(),
            "--height".to_string(),
            out_h.to_string(),
            tmp_svg.to_string_lossy().into_owned(),
            tmp_png.to_string_lossy().into_owned(),
        ];
        if run_external_command(&resvg, &args, None, 30, cancel).is_ok() && tmp_png.is_file() {
            return ::image::open(&tmp_png).map_err(|e| {
                BridgeError::CommandFailed("svg".into(), format!("Failed to open rasterized SVG: {e}"))
            });
        }
    }

    if let Some(magick) = find_tool("magick").or_else(|| find_tool("convert")) {
        let args = vec![
            "-background".to_string(),
            "none".to_string(),
            tmp_svg.to_string_lossy().into_owned(),
            "-resize".to_string(),
            format!("{out_w}x{out_h}!"),
            format!("png:{}", tmp_png.display()),
        ];
        run_external_command(&magick, &args, None, 30, cancel)?;
        return ::image::open(&tmp_png).map_err(|e| {
            BridgeError::CommandFailed("svg".into(), format!("Failed to open rasterized SVG: {e}"))
        });
    }

    Err(BridgeError::CommandFailed(
        "svg".into(),
        "SVG rasterization on Linux requires 'rsvg-convert', 'inkscape', 'resvg', or ImageMagick"
            .to_string(),
    ))
}

fn decode_upright_image(
    path: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<DynamicImage, BridgeError> {
    let ext = ext_lower(path);
    if ext == "svg" {
        return rasterize_svg_to_image(path, cancel);
    }

    check_image_dimensions_40mp(path)?;

    if matches!(ext.as_str(), "heic" | "heif" | "avif") {
        let tmp = TempWorkDir::new()?;
        let tmp_png = tmp.path().join("decoded.png");
        if let Some(heif_conv) = find_tool("heif-convert") {
            let args = vec![
                path.to_string_lossy().into_owned(),
                tmp_png.to_string_lossy().into_owned(),
            ];
            if run_external_command(&heif_conv, &args, None, 30, cancel).is_ok() && tmp_png.is_file() {
                let img = ::image::open(&tmp_png).map_err(|e| {
                    BridgeError::CommandFailed("image".into(), format!("Failed to decode PNG: {e}"))
                })?;
                return Ok(img);
            }
        }
        if let Some(magick) = find_tool("magick").or_else(|| find_tool("convert")) {
            let args = vec![
                path.to_string_lossy().into_owned(),
                format!("png:{}", tmp_png.display()),
            ];
            run_external_command(&magick, &args, None, 30, cancel)?;
            let img = ::image::open(&tmp_png).map_err(|e| {
                BridgeError::CommandFailed("image".into(), format!("Failed to decode PNG: {e}"))
            })?;
            return Ok(img);
        }
        return Err(BridgeError::CommandFailed(
            "image".into(),
            format!("Decoding .{ext} on Linux requires 'heif-convert' or ImageMagick"),
        ));
    }

    let orientation = if matches!(ext.as_str(), "jpg" | "jpeg") {
        fs::read(path)
            .ok()
            .and_then(|bytes| image_tools::jpeg_exif_orientation(&bytes))
            .unwrap_or(1)
    } else {
        1
    };

    let decoded = match ::image::ImageReader::open(path)?
        .with_guessed_format()
        .map_err(|e| BridgeError::CommandFailed("image".into(), format!("Failed to inspect image: {e}")))?
        .decode()
    {
        Ok(img) => img,
        Err(first_err) => {
            if let Some(magick) = find_tool("magick").or_else(|| find_tool("convert")) {
                let tmp = TempWorkDir::new()?;
                let tmp_png = tmp.path().join("fallback.png");
                let args = vec![
                    path.to_string_lossy().into_owned(),
                    format!("png:{}", tmp_png.display()),
                ];
                if run_external_command(&magick, &args, None, 30, cancel).is_ok() && tmp_png.is_file() {
                    ::image::open(&tmp_png).map_err(|e| {
                        BridgeError::CommandFailed("image".into(), format!("Failed to decode image: {e}"))
                    })?
                } else {
                    return Err(BridgeError::CommandFailed(
                        "image".into(),
                        format!("Failed to decode image: {first_err}"),
                    ));
                }
            } else {
                return Err(BridgeError::CommandFailed(
                    "image".into(),
                    format!("Failed to decode image: {first_err}"),
                ));
            }
        }
    };

    let upright = apply_exif_orientation(decoded, orientation);
    let (w, h) = upright.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
        return Err(BridgeError::CommandFailed(
            "image".into(),
            format!("Image exceeds 40 megapixel safety limit ({w}x{h})"),
        ));
    }
    Ok(upright)
}

fn flatten_alpha_onto_white(img: &DynamicImage) -> ImageBuffer<Rgb<u8>, Vec<u8>> {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = ImageBuffer::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        let alpha = u16::from(a);
        let inv = 255u16 - alpha;
        let rr = ((u16::from(r) * alpha + 255 * inv + 127) / 255) as u8;
        let gg = ((u16::from(g) * alpha + 255 * inv + 127) / 255) as u8;
        let bb = ((u16::from(b) * alpha + 255 * inv + 127) / 255) as u8;
        rgb.put_pixel(x, y, Rgb([rr, gg, bb]));
    }
    rgb
}

pub fn thumbnail(path: &Path, size: u32) -> Result<ThumbnailResult, BridgeError> {
    if !path.exists() {
        return Err(BridgeError::CommandFailed(
            "thumbnail".to_string(),
            format!("File does not exist: {}", path.display()),
        ));
    }
    let size = size.clamp(16, 1024);
    let ext = ext_lower(path);

    if matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "bmp"
            | "gif"
            | "tif"
            | "tiff"
            | "ico"
            | "heic"
            | "heif"
            | "avif"
            | "svg"
    ) {
        let img = decode_upright_image(path, None)?;
        let thumb = img.thumbnail(size, size);
        let (w, h) = thumb.dimensions();
        let mut png_bytes = Vec::new();
        thumb
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .map_err(|e| {
                BridgeError::CommandFailed("thumbnail".into(), format!("PNG encode failed: {e}"))
            })?;
        return Ok(ThumbnailResult {
            ok: true,
            png_base64: Some(base64_encode(&png_bytes)),
            width: Some(w),
            height: Some(h),
            error: None,
        });
    }

    if ext == "pdf" {
        if let Some(pdftoppm) = find_tool("pdftoppm") {
            let tmp = TempWorkDir::new()?;
            let prefix = tmp.path().join("thumb");
            let args = vec![
                "-png".to_string(),
                "-f".to_string(),
                "1".to_string(),
                "-l".to_string(),
                "1".to_string(),
                "-scale-to".to_string(),
                size.to_string(),
                path.to_string_lossy().into_owned(),
                prefix.to_string_lossy().into_owned(),
            ];
            if run_external_command(&pdftoppm, &args, None, 15, None).is_ok() {
                if let Some(png_path) = fs::read_dir(tmp.path())
                    .ok()
                    .and_then(|rd| {
                        rd.flatten()
                            .map(|e| e.path())
                            .find(|p| p.extension().and_then(|s| s.to_str()) == Some("png"))
                    })
                {
                    let (w, h) = ::image::image_dimensions(&png_path).unwrap_or((size, size));
                    let bytes = fs::read(&png_path)?;
                    return Ok(ThumbnailResult {
                        ok: true,
                        png_base64: Some(base64_encode(&bytes)),
                        width: Some(w),
                        height: Some(h),
                        error: None,
                    });
                }
            }
        }
    }

    if matches!(
        ext.as_str(),
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "m4v"
    ) {
        if let Some(ffmpeg) = find_tool("ffmpeg") {
            let tmp = TempWorkDir::new()?;
            let out_png = tmp.path().join("frame.png");
            let vf = format!("scale={size}:-1");
            let args_seek = vec![
                "-y".to_string(),
                "-ss".to_string(),
                "00:00:01".to_string(),
                "-i".to_string(),
                path.to_string_lossy().into_owned(),
                "-frames:v".to_string(),
                "1".to_string(),
                "-vf".to_string(),
                vf.clone(),
                out_png.to_string_lossy().into_owned(),
            ];
            let ok_seek = run_external_command(&ffmpeg, &args_seek, None, 15, None).is_ok()
                && out_png.is_file();
            if !ok_seek {
                let args_start = vec![
                    "-y".to_string(),
                    "-i".to_string(),
                    path.to_string_lossy().into_owned(),
                    "-frames:v".to_string(),
                    "1".to_string(),
                    "-vf".to_string(),
                    vf,
                    out_png.to_string_lossy().into_owned(),
                ];
                let _ = run_external_command(&ffmpeg, &args_start, None, 15, None);
            }
            if out_png.is_file() {
                let (w, h) = ::image::image_dimensions(&out_png).unwrap_or((size, size));
                let bytes = fs::read(&out_png)?;
                return Ok(ThumbnailResult {
                    ok: true,
                    png_base64: Some(base64_encode(&bytes)),
                    width: Some(w),
                    height: Some(h),
                    error: None,
                });
            }
        }
    }

    Ok(ThumbnailResult {
        ok: false,
        png_base64: None,
        width: None,
        height: None,
        error: Some(format!("No thumbnail preview available for .{ext}")),
    })
}

fn run_tesseract(
    tesseract: &Path,
    img_path: &Path,
    tsv: bool,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, BridgeError> {
    let build_args = |lang: &str| {
        let mut args = vec![
            img_path.to_string_lossy().into_owned(),
            "stdout".to_string(),
            "-l".to_string(),
            lang.to_string(),
        ];
        if tsv {
            args.push("tsv".to_string());
        }
        args
    };

    match run_external_command(tesseract, &build_args("eng+ita"), None, 90, cancel) {
        Ok((stdout, _)) => Ok(stdout),
        Err(BridgeError::Cancelled) => Err(BridgeError::Cancelled),
        Err(first_err) => {
            match run_external_command(tesseract, &build_args("eng"), None, 90, cancel) {
                Ok((stdout, _)) => Ok(stdout),
                Err(BridgeError::Cancelled) => Err(BridgeError::Cancelled),
                Err(_) => Err(first_err),
            }
        }
    }
}

fn upscale_2x_on_white(img: &DynamicImage) -> Option<DynamicImage> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || w.max(h) > 3200 {
        return None;
    }
    let out_w = w.checked_mul(2)?;
    let out_h = h.checked_mul(2)?;
    if u64::from(out_w) * u64::from(out_h) > MAX_IMAGE_PIXELS {
        return None;
    }
    let flattened = DynamicImage::ImageRgb8(flatten_alpha_onto_white(img));
    Some(flattened.resize_exact(out_w, out_h, FilterType::Lanczos3))
}

pub fn ocr(
    image_path: &Path,
    out_txt_path: Option<&Path>,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    let tesseract = find_tool("tesseract").ok_or_else(|| {
        BridgeError::CommandFailed(
            "ocr".to_string(),
            "Tesseract OCR ('tesseract') is not installed in PATH".to_string(),
        )
    })?;

    let upright = decode_upright_image(image_path, cancel)?;
    let tmp = TempWorkDir::new()?;
    let flat_rgb = DynamicImage::ImageRgb8(flatten_alpha_onto_white(&upright));
    let png_path = tmp.path().join("ocr-input.png");
    flat_rgb.save_with_format(&png_path, ImageFormat::Png).map_err(|e| {
        BridgeError::CommandFailed("ocr".to_string(), format!("Failed to stage PNG for OCR: {e}"))
    })?;

    let mut text = run_tesseract(&tesseract, &png_path, false, cancel)?;
    if text.trim().is_empty() {
        if let Some(upscaled) = upscale_2x_on_white(&flat_rgb) {
            let up_path = tmp.path().join("ocr-input-2x.png");
            if upscaled.save_with_format(&up_path, ImageFormat::Png).is_ok() {
                if let Ok(up_text) = run_tesseract(&tesseract, &up_path, false, cancel) {
                    if !up_text.trim().is_empty() {
                        text = up_text;
                    }
                }
            }
        }
    }

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(BridgeError::CommandFailed(
            "ocr".to_string(),
            "Tesseract OCR found no readable text in image".to_string(),
        ));
    }

    if let Some(out) = out_txt_path {
        fs::write(out, text.as_bytes())?;
    }

    Ok(json!({
        "ok": true,
        "text": text,
        "characters": text.chars().count(),
    }))
}

pub fn ocr_boxes(
    image: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    let tesseract = find_tool("tesseract").ok_or_else(|| {
        BridgeError::CommandFailed(
            "ocr-boxes".to_string(),
            "Tesseract OCR ('tesseract') is not installed in PATH".to_string(),
        )
    })?;

    let upright = decode_upright_image(image, cancel)?;
    let (upright_w, upright_h) = upright.dimensions();
    let tmp = TempWorkDir::new()?;
    let png_path = tmp.path().join("ocr-boxes.png");
    let flat_rgb = DynamicImage::ImageRgb8(flatten_alpha_onto_white(&upright));
    flat_rgb.save_with_format(&png_path, ImageFormat::Png).map_err(|e| {
        BridgeError::CommandFailed(
            "ocr-boxes".to_string(),
            format!("Failed to stage PNG for OCR: {e}"),
        )
    })?;

    let tsv = run_tesseract(&tesseract, &png_path, true, cancel)?;
    let wf = f64::from(upright_w.max(1));
    let hf = f64::from(upright_h.max(1));

    let mut grouped: BTreeMap<(u32, u32, u32, u32), Vec<Value>> = BTreeMap::new();
    for line in tsv.lines().skip(1) {
        let cols: Vec<&str> = line.splitn(12, '\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let Ok(level) = cols[0].trim().parse::<u32>() else {
            continue;
        };
        if level != 5 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let Ok(page_num) = cols[1].trim().parse::<u32>() else {
            continue;
        };
        let Ok(block_num) = cols[2].trim().parse::<u32>() else {
            continue;
        };
        let Ok(par_num) = cols[3].trim().parse::<u32>() else {
            continue;
        };
        let Ok(line_num) = cols[4].trim().parse::<u32>() else {
            continue;
        };
        let Ok(left) = cols[6].trim().parse::<f64>() else {
            continue;
        };
        let Ok(top) = cols[7].trim().parse::<f64>() else {
            continue;
        };
        let Ok(width) = cols[8].trim().parse::<f64>() else {
            continue;
        };
        let Ok(height) = cols[9].trim().parse::<f64>() else {
            continue;
        };

        grouped
            .entry((page_num, block_num, par_num, line_num))
            .or_default()
            .push(json!({
                "text": text,
                "box": [left / wf, top / hf, width / wf, height / hf],
            }));
    }

    let lines: Vec<Value> = grouped
        .into_values()
        .filter(|words| !words.is_empty())
        .map(|words| json!({ "words": words }))
        .collect();

    Ok(json!({
        "ok": true,
        "width": upright_w,
        "height": upright_h,
        "lines": lines,
    }))
}

fn encode_icns(img: &DynamicImage, output: &Path) -> Result<(), BridgeError> {
    let (w, h) = img.dimensions();
    let max_dim = w.max(h);
    let (target_side, chunk_type): (u32, [u8; 4]) = if max_dim <= 128 {
        (128, *b"ic07")
    } else if max_dim <= 256 {
        (256, *b"ic08")
    } else {
        (512, *b"ic09")
    };

    let resized = img.resize(target_side, target_side, FilterType::Lanczos3);
    let rgba = resized.to_rgba8();
    let (rw, rh) = rgba.dimensions();
    let mut canvas: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(target_side, target_side, Rgba([0, 0, 0, 0]));
    let x_off = i64::from(target_side.saturating_sub(rw)) / 2;
    let y_off = i64::from(target_side.saturating_sub(rh)) / 2;
    ::image::imageops::replace(&mut canvas, &rgba, x_off, y_off);

    let mut png_bytes = Vec::new();
    DynamicImage::ImageRgba8(canvas)
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .map_err(|e| BridgeError::CommandFailed("icns".into(), format!("PNG encode failed: {e}")))?;

    let chunk_len = (8 + png_bytes.len()) as u32;
    let total_len = 8 + chunk_len;
    let mut file = File::create(output)?;
    file.write_all(b"icns")?;
    file.write_all(&total_len.to_be_bytes())?;
    file.write_all(&chunk_type)?;
    file.write_all(&chunk_len.to_be_bytes())?;
    file.write_all(&png_bytes)?;
    file.sync_all()?;
    Ok(())
}

pub fn convert_image(
    input: &Path,
    format: &str,
    output: &Path,
    quality_01: f64,
    _preserve_exif: bool,
    _strip_gps: bool,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    let img = decode_upright_image(input, cancel)?;
    let (w, h) = img.dimensions();
    let fmt_upper = format.trim().to_ascii_uppercase();
    let quality_pct = (quality_01 * 100.0).round().clamp(10.0, 100.0) as u8;

    match fmt_upper.as_str() {
        "PNG" => {
            img.save_with_format(output, ImageFormat::Png).map_err(|e| {
                BridgeError::CommandFailed("convert-image".into(), format!("PNG encode failed: {e}"))
            })?;
        }
        "JPG" | "JPEG" => {
            let rgb = flatten_alpha_onto_white(&img);
            let file = File::create(output)?;
            let mut writer = BufWriter::new(file);
            let encoder = JpegEncoder::new_with_quality(&mut writer, quality_pct);
            DynamicImage::ImageRgb8(rgb)
                .write_with_encoder(encoder)
                .map_err(|e| {
                    BridgeError::CommandFailed(
                        "convert-image".into(),
                        format!("JPEG encode failed: {e}"),
                    )
                })?;
        }
        "WEBP" => {
            img.save_with_format(output, ImageFormat::WebP).map_err(|e| {
                BridgeError::CommandFailed("convert-image".into(), format!("WebP encode failed: {e}"))
            })?;
        }
        "BMP" => {
            let rgb = flatten_alpha_onto_white(&img);
            DynamicImage::ImageRgb8(rgb)
                .save_with_format(output, ImageFormat::Bmp)
                .map_err(|e| {
                    BridgeError::CommandFailed(
                        "convert-image".into(),
                        format!("BMP encode failed: {e}"),
                    )
                })?;
        }
        "TIFF" | "TIF" => {
            img.save_with_format(output, ImageFormat::Tiff).map_err(|e| {
                BridgeError::CommandFailed("convert-image".into(), format!("TIFF encode failed: {e}"))
            })?;
        }
        "GIF" => {
            img.save_with_format(output, ImageFormat::Gif).map_err(|e| {
                BridgeError::CommandFailed("convert-image".into(), format!("GIF encode failed: {e}"))
            })?;
        }
        "ICO" => {
            let side = w.max(h).clamp(1, 256);
            let resized = if w > side || h > side {
                img.resize(side, side, FilterType::Lanczos3)
            } else {
                img.clone()
            };
            let rgba = resized.to_rgba8();
            let (rw, rh) = rgba.dimensions();
            let mut canvas: ImageBuffer<Rgba<u8>, Vec<u8>> =
                ImageBuffer::from_pixel(side, side, Rgba([0, 0, 0, 0]));
            let x_off = i64::from(side.saturating_sub(rw)) / 2;
            let y_off = i64::from(side.saturating_sub(rh)) / 2;
            ::image::imageops::replace(&mut canvas, &rgba, x_off, y_off);
            DynamicImage::ImageRgba8(canvas)
                .save_with_format(output, ImageFormat::Ico)
                .map_err(|e| {
                    BridgeError::CommandFailed(
                        "convert-image".into(),
                        format!("ICO encode failed: {e}"),
                    )
                })?;
        }
        "ICNS" => {
            encode_icns(&img, output)?;
        }
        "HEIC" | "HEIF" | "AVIF" => {
            let tmp = TempWorkDir::new()?;
            let tmp_png = tmp.path().join("heif-src.png");
            img.save_with_format(&tmp_png, ImageFormat::Png).map_err(|e| {
                BridgeError::CommandFailed("convert-image".into(), format!("PNG staging failed: {e}"))
            })?;

            let has_iso_bmff_header = |path: &Path| -> bool {
                let Ok(mut f) = File::open(path) else {
                    return false;
                };
                let mut hdr = [0u8; 12];
                f.read_exact(&mut hdr).is_ok() && &hdr[4..8] == b"ftyp"
            };

            let mut encoded = false;
            if let Some(heif_enc) = find_tool("heif-enc") {
                let mut args = vec!["-q".to_string(), quality_pct.to_string()];
                if fmt_upper == "AVIF" {
                    args.push("-A".to_string());
                }
                args.push("-o".to_string());
                args.push(output.to_string_lossy().into_owned());
                args.push(tmp_png.to_string_lossy().into_owned());
                if run_external_command(&heif_enc, &args, None, 60, cancel).is_ok()
                    && has_iso_bmff_header(output)
                {
                    encoded = true;
                } else {
                    let _ = fs::remove_file(output);
                }
            }
            if !encoded && fmt_upper == "AVIF" {
                if let Some(ffmpeg) = find_tool("ffmpeg") {
                    let args = vec![
                        "-y".to_string(),
                        "-i".to_string(),
                        tmp_png.to_string_lossy().into_owned(),
                        "-c:v".to_string(),
                        "libaom-av1".to_string(),
                        "-still-picture".to_string(),
                        "1".to_string(),
                        output.to_string_lossy().into_owned(),
                    ];
                    if run_external_command(&ffmpeg, &args, None, 60, cancel).is_ok()
                        && has_iso_bmff_header(output)
                    {
                        encoded = true;
                    } else {
                        let _ = fs::remove_file(output);
                    }
                }
            }
            if !encoded {
                if let Some(magick) = find_tool("magick").or_else(|| find_tool("convert")) {
                    let args = vec![
                        tmp_png.to_string_lossy().into_owned(),
                        "-quality".to_string(),
                        quality_pct.to_string(),
                        format!("{}:{}", fmt_upper.to_ascii_lowercase(), output.display()),
                    ];
                    if run_external_command(&magick, &args, None, 60, cancel).is_ok()
                        && has_iso_bmff_header(output)
                    {
                        encoded = true;
                    } else {
                        let _ = fs::remove_file(output);
                    }
                }
            }
            if !encoded {
                return Err(BridgeError::CommandFailed(
                    "convert-image".into(),
                    format!(
                        "Encoding {fmt_upper} on Linux requires 'heif-enc' with an HEVC/AV1 encoder plugin or ImageMagick with {fmt_upper} delegate"
                    ),
                ));
            }
        }
        other => {
            return Err(BridgeError::CommandFailed(
                "convert-image".into(),
                format!("Unsupported target image format: {other}"),
            ));
        }
    }

    Ok(json!({
        "ok": true,
        "output": output.to_string_lossy(),
        "width": w,
        "height": h,
    }))
}

pub fn remove_bg(
    input: &Path,
    output_png: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    if output_png.symlink_metadata().is_ok() {
        return Err(BridgeError::CommandFailed(
            "remove-bg".to_string(),
            format!(
                "Refusing to overwrite existing output PNG: {}",
                output_png.display()
            ),
        ));
    }
    let rembg = find_tool("rembg").ok_or_else(|| {
        BridgeError::CommandFailed(
            "remove-bg".to_string(),
            "Background removal on Linux requires 'rembg' CLI installed in PATH".to_string(),
        )
    })?;

    let args = vec![
        "i".to_string(),
        input.to_string_lossy().into_owned(),
        output_png.to_string_lossy().into_owned(),
    ];
    run_external_command(&rembg, &args, None, 120, cancel)?;

    Ok(json!({
        "ok": true,
        "output": output_png.to_string_lossy(),
    }))
}

fn load_unlocked_pdf_pages(pdf: &Path, cmd: &str) -> Result<usize, BridgeError> {
    let doc = match Document::load(pdf) {
        Ok(d) => d,
        Err(err) => {
            let msg = err.to_string();
            let low = msg.to_ascii_lowercase();
            if low.contains("encrypt") || low.contains("decrypt") || low.contains("password") {
                return Err(BridgeError::CommandFailed(
                    cmd.to_string(),
                    "PDF is password-protected or encrypted".to_string(),
                ));
            }
            return Err(BridgeError::CommandFailed(
                cmd.to_string(),
                format!("Failed to open PDF: {msg}"),
            ));
        }
    };

    if doc.is_encrypted() {
        let mut unlocked = doc;
        if unlocked.decrypt("").is_err() {
            return Err(BridgeError::CommandFailed(
                cmd.to_string(),
                "PDF is password-protected or encrypted".to_string(),
            ));
        }
        let pages = unlocked.get_pages().len();
        return validate_pdf_page_count(pages, cmd);
    }

    let pages = doc.get_pages().len();
    validate_pdf_page_count(pages, cmd)
}

fn validate_pdf_page_count(pages: usize, cmd: &str) -> Result<usize, BridgeError> {
    if pages == 0 {
        return Err(BridgeError::CommandFailed(
            cmd.to_string(),
            "PDF has 0 pages".to_string(),
        ));
    }
    if pages > MAX_PDF_PAGES {
        return Err(BridgeError::CommandFailed(
            cmd.to_string(),
            format!("PDF exceeds {MAX_PDF_PAGES}-page safety limit ({pages} pages)"),
        ));
    }
    Ok(pages)
}

pub fn optimize_pdf(
    input: &Path,
    output_pdf: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    if output_pdf.symlink_metadata().is_ok() {
        return Err(BridgeError::CommandFailed(
            "optimize-pdf".to_string(),
            format!(
                "Refusing to overwrite existing output PDF: {}",
                output_pdf.display()
            ),
        ));
    }
    let pages = load_unlocked_pdf_pages(input, "optimize-pdf")?;

    if let Some(gs) = find_tool("gs") {
        let args = vec![
            "-q".to_string(),
            "-dSAFER".to_string(),
            "-dBATCH".to_string(),
            "-dNOPAUSE".to_string(),
            "-sDEVICE=pdfwrite".to_string(),
            "-dCompatibilityLevel=1.4".to_string(),
            "-dPDFSETTINGS=/ebook".to_string(),
            format!("-sOutputFile={}", output_pdf.to_string_lossy().replace('%', "%%")),
            input.to_string_lossy().into_owned(),
        ];
        run_external_command(&gs, &args, None, 120, cancel)?;
    } else if let Some(qpdf) = find_tool("qpdf") {
        let args = vec![
            "--linearize".to_string(),
            "--compress-streams=y".to_string(),
            input.to_string_lossy().into_owned(),
            output_pdf.to_string_lossy().into_owned(),
        ];
        run_external_command(&qpdf, &args, None, 120, cancel)?;
    } else {
        return Err(BridgeError::CommandFailed(
            "optimize-pdf".to_string(),
            "PDF optimization on Linux requires Ghostscript ('gs') or 'qpdf'".to_string(),
        ));
    }

    Ok(json!({
        "ok": true,
        "output": output_pdf.to_string_lossy(),
        "pages": pages,
    }))
}

pub fn create_iwork(_kind: &str, _output: &Path) -> Result<Value, BridgeError> {
    Err(BridgeError::CommandFailed(
        "create-iwork".to_string(),
        "Apple iWork document creation is only available on macOS".to_string(),
    ))
}

fn page_number_from_ppm_filename(path: &Path) -> u32 {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit('-').next())
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0)
}

pub fn convert_pdf_render(
    pdf: &Path,
    out_dir: &Path,
    format: &str,
    dpi: u16,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Vec<PathBuf>, BridgeError> {
    let _pages = load_unlocked_pdf_pages(pdf, "convert-pdf")?;
    let pdftoppm = find_tool("pdftoppm").ok_or_else(|| {
        BridgeError::CommandFailed(
            "convert-pdf".to_string(),
            "PDF rendering on Linux requires 'pdftoppm' (poppler-utils)".to_string(),
        )
    })?;

    fs::create_dir_all(out_dir)?;
    let prefix = out_dir.join("raw-page");
    let args = vec![
        "-png".to_string(),
        "-r".to_string(),
        dpi.max(36).to_string(),
        pdf.to_string_lossy().into_owned(),
        prefix.to_string_lossy().into_owned(),
    ];
    run_external_command(&pdftoppm, &args, None, 120, cancel)?;

    let mut raw_pngs: Vec<PathBuf> = fs::read_dir(out_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("raw-page-") && n.ends_with(".png"))
        })
        .collect();
    raw_pngs.sort_by_key(|p| page_number_from_ppm_filename(p));

    if raw_pngs.is_empty() {
        return Err(BridgeError::CommandFailed(
            "convert-pdf".to_string(),
            "pdftoppm produced zero pages".to_string(),
        ));
    }

    let fmt_upper = format.trim().to_ascii_uppercase();
    let ext = match fmt_upper.as_str() {
        "PNG" => "png",
        "JPG" | "JPEG" => "jpg",
        "TIFF" | "TIF" => "tiff",
        "WEBP" => "webp",
        "HEIC" => "heic",
        "BMP" => "bmp",
        "GIF" => "gif",
        other => {
            return Err(BridgeError::CommandFailed(
                "convert-pdf".to_string(),
                format!("Unsupported PDF render format: {other}"),
            ))
        }
    };

    let mut outputs = Vec::with_capacity(raw_pngs.len());
    for (idx, png_path) in raw_pngs.into_iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BridgeError::Cancelled);
        }
        let dest = out_dir.join(format!("page-{:03}.{ext}", idx + 1));
        if fmt_upper == "PNG" {
            fs::rename(&png_path, &dest)?;
        } else {
            convert_image(&png_path, &fmt_upper, &dest, 0.92, false, true, cancel)?;
            let _ = fs::remove_file(&png_path);
        }
        outputs.push(dest);
    }

    Ok(outputs)
}

pub fn convert_pdf_extract_text(
    pdf: &Path,
    out_txt: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    let pages = load_unlocked_pdf_pages(pdf, "convert-pdf")?;

    let mut extracted = if let Some(pdftotext) = find_tool("pdftotext") {
        let args = vec![
            "-layout".to_string(),
            pdf.to_string_lossy().into_owned(),
            "-".to_string(),
        ];
        run_external_command(&pdftotext, &args, None, 120, cancel)
            .map(|(out, _)| out)
            .unwrap_or_default()
    } else {
        Document::load(pdf)
            .ok()
            .and_then(|d| {
                let nums: Vec<u32> = d.get_pages().keys().copied().collect();
                d.extract_text(&nums).ok()
            })
            .unwrap_or_default()
    };

    if extracted.trim().is_empty() {
        if let (Some(_), Some(_)) = (find_tool("tesseract"), find_tool("pdftoppm")) {
            let tmp = TempWorkDir::new()?;
            let rendered = convert_pdf_render(pdf, tmp.path(), "PNG", 200, cancel)?;
            let mut ocr_parts = Vec::new();
            for page_png in rendered {
                match ocr(&page_png, None, cancel) {
                    Ok(val) => {
                        if let Some(txt) = val.get("text").and_then(Value::as_str) {
                            if !txt.trim().is_empty() {
                                ocr_parts.push(txt.trim().to_string());
                            }
                        }
                    }
                    Err(BridgeError::Cancelled) => return Err(BridgeError::Cancelled),
                    Err(_) => {}
                }
            }
            extracted = ocr_parts.join("\n\n");
        }
    }

    if extracted.trim().is_empty() {
        return Err(BridgeError::CommandFailed(
            "convert-pdf".to_string(),
            "PDF contains no extractable text; OCR found no readable text".to_string(),
        ));
    }

    fs::write(out_txt, extracted.as_bytes())?;
    Ok(json!({
        "ok": true,
        "pages": pages,
        "characters": extracted.chars().count(),
    }))
}

pub fn convert_pdf_from_images(
    out_pdf: &Path,
    images: &[PathBuf],
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    if images.is_empty() || images.len() > 128 {
        return Err(BridgeError::CommandFailed(
            "convert-pdf".to_string(),
            "Select between 1 and 128 images for PDF".to_string(),
        ));
    }
    if out_pdf.symlink_metadata().is_ok() {
        return Err(BridgeError::CommandFailed(
            "convert-pdf".to_string(),
            format!(
                "Refusing to overwrite existing output PDF: {}",
                out_pdf.display()
            ),
        ));
    }

    // Pass 1: Pre-decode 40 MP validation across all images before decoding/writing.
    for img_path in images {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BridgeError::Cancelled);
        }
        check_image_dimensions_40mp(img_path)?;
    }

    const A4_W: f32 = 595.0;
    const A4_H: f32 = 842.0;
    const MARGIN: f32 = 30.0;
    let avail_w = A4_W - 2.0 * MARGIN;
    let avail_h = A4_H - 2.0 * MARGIN;

    let mut doc = Document::with_version("1.4");
    let pages_id = doc.new_object_id();
    let mut page_ids = Vec::with_capacity(images.len());

    for img_path in images {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BridgeError::Cancelled);
        }
        let img = decode_upright_image(img_path, cancel)?;
        let rgb = flatten_alpha_onto_white(&img);
        let (w, h) = rgb.dimensions();

        let mut jpeg_bytes = Vec::new();
        {
            let encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, 92);
            DynamicImage::ImageRgb8(rgb)
                .write_with_encoder(encoder)
                .map_err(|e| {
                    BridgeError::CommandFailed(
                        "convert-pdf".into(),
                        format!("Failed to encode image for PDF: {e}"),
                    )
                })?;
        }

        let img_stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => i64::from(w),
                "Height" => i64::from(h),
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8i64,
                "Filter" => "DCTDecode",
            },
            jpeg_bytes,
        );
        let img_id = doc.add_object(img_stream);

        let scale = (avail_w / w as f32).min(avail_h / h as f32);
        let draw_w = w as f32 * scale;
        let draw_h = h as f32 * scale;
        let x = (A4_W - draw_w) / 2.0;
        let y = (A4_H - draw_h) / 2.0;

        let content = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![
                        draw_w.into(),
                        0.0.into(),
                        0.0.into(),
                        draw_h.into(),
                        x.into(),
                        y.into(),
                    ],
                ),
                Operation::new("Do", vec![Object::Name(b"Im1".to_vec())]),
                Operation::new("Q", vec![]),
            ],
        };
        let content_bytes = content.encode().map_err(|e| {
            BridgeError::CommandFailed("convert-pdf".into(), format!("PDF content encode: {e}"))
        })?;
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Im1" => img_id,
            },
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        page_ids.push(page_id);
    }

    let kids: Vec<Object> = page_ids.iter().copied().map(Object::Reference).collect();
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => page_ids.len() as i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out_bytes = Vec::new();
    doc.save_to(&mut out_bytes).map_err(|e| {
        BridgeError::CommandFailed("convert-pdf".into(), format!("Failed to write PDF: {e}"))
    })?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out_pdf)?;
    file.write_all(&out_bytes)?;
    file.sync_all()?;

    Ok(json!({
        "ok": true,
        "pages": images.len(),
        "output": out_pdf.to_string_lossy(),
    }))
}

pub fn convert_pdf_merge(
    out_pdf: &Path,
    pdfs: &[PathBuf],
    page_size: Option<&str>,
    orientation: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    const CMD: &str = "convert-pdf";
    if pdfs.is_empty() {
        return Err(pdf_cmd_failed(CMD, "No input PDFs provided for merge"));
    }
    // Normalize like the Swift bridge: only original|a4|a3 and portrait|landscape.
    let size_raw = page_size.map(str::trim).filter(|s| !s.is_empty());
    let orient_raw = orientation.map(str::trim).filter(|s| !s.is_empty());
    let size_key = size_raw.map(|s| s.to_ascii_lowercase());
    let orient_key = orient_raw.map(|s| s.to_ascii_lowercase());
    if let Some(s) = &size_key {
        if !matches!(s.as_str(), "original" | "a4" | "a3" | "letter") {
            return Err(pdf_cmd_failed(CMD, format!("Unsupported merge page size: {s}")));
        }
    }
    if let Some(o) = &orient_key {
        if !matches!(o.as_str(), "portrait" | "landscape") {
            return Err(pdf_cmd_failed(CMD, format!("Unsupported merge orientation: {o}")));
        }
    }
    let requested = size_key.as_deref().is_some_and(|s| s != "original");
    let target_size: Option<(f64, f64)> = if !requested {
        None
    } else {
        let landscape = orient_key.as_deref() == Some("landscape");
        Some(match size_key.as_deref().unwrap_or("a4") {
            "a3" => (841.89, 1190.55),
            "letter" => (612.0, 792.0),
            _ => (595.28, 841.89),
        })
        .map(|(w, h)| if landscape { (h, w) } else { (w, h) })
    };
    let page_total: usize;

    if let Some((tw, th)) = target_size {
        // Normalized merge: import every page into a fresh document and refit
        // its box to the target size (centred, aspect preserved) with lopdf.
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BridgeError::Cancelled);
        }
        let mut out_doc = Document::with_version("1.4");
        let pages_id = out_doc.new_object_id();
        let mut page_ids: Vec<lopdf::ObjectId> = Vec::new();
        let mut total = 0usize;
        for pdf in pdfs {
            let mut src = Document::load(pdf).map_err(|_e| {
                pdf_cmd_failed(CMD, format!("Failed to open PDF: {}", pdf.display()))
            })?;
            if src.is_encrypted() && src.decrypt("").is_err() {
                return Err(pdf_cmd_failed(CMD, format!("PDF is password-protected or encrypted: {}", pdf.display())));
            }
            let mut src_pages: Vec<lopdf::ObjectId> = src.get_pages().into_values().collect();
            src_pages.sort_unstable();
            for page_id in src_pages {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(BridgeError::Cancelled);
                }
                let imported_ids = import_page_into(&mut src, &mut out_doc, page_id, pages_id, tw, th)?;
                page_ids.extend(imported_ids);
                total += 1;
            }
        }
        if total == 0 {
            return Err(pdf_cmd_failed(CMD, "Failed to write merged PDF"));
        }
        let kids: Vec<Object> = page_ids.iter().copied().map(Object::Reference).collect();
        out_doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => page_ids.len() as i64,
            }),
        );
        let catalog_id = out_doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        out_doc.trailer.set("Root", catalog_id);
        let mut bytes: Vec<u8> = Vec::new();
        out_doc.save_to(&mut bytes).map_err(|e| pdf_cmd_failed(CMD, format!("Failed to write merged PDF: {e}")))?;
        if bytes.is_empty() {
            return Err(pdf_cmd_failed(CMD, "Failed to write merged PDF"));
        }
        let mut file = OpenOptions::new().write(true).create_new(true).open(out_pdf).map_err(BridgeError::Io)?;
        file.write_all(&bytes).map_err(BridgeError::Io)?;
        file.sync_all().map_err(BridgeError::Io)?;
        page_total = total;
    } else if size_key.as_deref() == Some("original") {
        // Explicit original: preserve pages verbatim (qpdf/pdfunite/gs).
        page_total = merge_pdf_preserve(pdfs, out_pdf, cancel)?;
    } else {
        // No size requested: preserve pages verbatim.
        page_total = merge_pdf_preserve(pdfs, out_pdf, cancel)?;
    }

    Ok(json!({
        "ok": true,
        "pages": page_total,
        "output": out_pdf.to_string_lossy(),
        "pageSize": size_key.as_deref().unwrap_or("original"),
        "orientation": orient_key.as_deref().unwrap_or("portrait"),
    }))
}

/// lopdf import of one page tree into the output document, refitting the page
/// box to (target_w, target_h) points. Returns the new page id(s).
fn import_page_into(
    src: &mut Document,
    out: &mut Document,
    page_id: lopdf::ObjectId,
    pages_id: lopdf::ObjectId,
    target_w: f64,
    target_h: f64,
) -> Result<Vec<lopdf::ObjectId>, BridgeError> {
    const CMD: &str = "convert-pdf";
    // Read source box + contents before borrowing both docs mutably.
    let (src_w, src_h) = pdf_page_box_size(src, page_id).unwrap_or((612.0, 792.0));
    let contents_ids = src.get_page_contents(page_id);
    let mut contents_bytes: Vec<u8> = Vec::new();
    for cid in &contents_ids {
        if let Ok(Object::Stream(stream)) = src.get_object(*cid) {
            if let Ok(bytes) = stream.get_plain_content() {
                contents_bytes.extend_from_slice(&bytes);
                contents_bytes.push(b'\n');
            }
        }
    }
    let scale = (target_w / src_w.max(1.0)).min(target_h / src_h.max(1.0));
    let fitted_w = src_w * scale;
    let fitted_h = src_h * scale;
    let tx = (target_w - fitted_w) / 2.0;
    let ty = (target_h - fitted_h) / 2.0;
    // Resources: copy the source page resources dictionary verbatim.
    let resources_obj = match src.get_object(page_id) {
        Ok(Object::Dictionary(page)) => page.get(b"Resources").cloned().ok(),
        _ => None,
    };
    let mut resources_dict = Dictionary::new();
    if let Some(obj) = resources_obj {
        let _ = out.add_object(obj.clone());
        resources_dict = dictionary! {}; // placeholder replaced below
    }
    let _ = resources_dict;
    // Simpler correct approach: clone resources object graph via copy_object.
    let resources_id = copy_object_into(src, out, page_id, b"Resources");
    let content_ops = format!(
        "q {scale} 0 0 {scale} {tx} {ty} cm\n",
    );
    let mut content = Vec::new();
    content.extend_from_slice(content_ops.as_bytes());
    content.extend_from_slice(&contents_bytes);
    content.extend_from_slice(b"\nQ\n");
    let content_stream = Stream::new(dictionary! {}, content);
    let content_id = out.add_object(content_stream);
    let mut page_dict = dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(target_w as f32), Object::Real(target_h as f32)],
        "Contents" => content_id,
    };
    if let Some(rid) = resources_id {
        page_dict.set(b"Resources", Object::Reference(rid));
    }
    let new_page_id = out.add_object(page_dict);
    let _ = CMD;
    Ok(vec![new_page_id])
}

fn copy_object_into(src: &mut Document, out: &mut Document, page_id: lopdf::ObjectId, key: &[u8]) -> Option<lopdf::ObjectId> {
    let obj = match src.get_object(page_id) {
        Ok(Object::Dictionary(page)) => page.get(key).cloned().ok()?,
        _ => return None,
    };
    Some(out.add_object(obj))
}

fn pdf_page_box_size(doc: &Document, page_id: lopdf::ObjectId) -> Option<(f64, f64)> {
    let page = doc.get_dictionary(page_id).ok()?;
    let get_size = |key: &[u8]| -> Option<(f64, f64)> {
        let arr = page.get(key).ok()?.as_array().ok()?;
        if arr.len() < 4 {
            return None;
        }
        let num = |o: &Object| -> Option<f64> {
            match o {
                Object::Integer(i) => Some(*i as f64),
                Object::Real(r) => Some(*r as f64),
                _ => None,
            }
        };
        let x0 = num(&arr[0])?;
        let y0 = num(&arr[1])?;
        let x1 = num(&arr[2])?;
        let y1 = num(&arr[3])?;
        Some(((x1 - x0).abs().max(1.0), (y1 - y0).abs().max(1.0)))
    };
    get_size(b"MediaBox").or_else(|| get_size(b"CropBox"))
}

fn merge_pdf_preserve(pdfs: &[PathBuf], out_pdf: &Path, cancel: Option<&Arc<AtomicBool>>) -> Result<usize, BridgeError> {
    const CMD: &str = "convert-pdf";
    if let Some(qpdf) = find_tool("qpdf") {
        let mut args = vec!["--empty".to_string(), "--pages".to_string()];
        for p in pdfs {
            args.push(p.to_string_lossy().into_owned());
        }
        args.push("--".to_string());
        args.push(out_pdf.to_string_lossy().into_owned());
        run_external_command(&qpdf, &args, None, 90, cancel)?;
    } else if let Some(pdfunite) = find_tool("pdfunite") {
        let mut args: Vec<String> = pdfs.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        args.push(out_pdf.to_string_lossy().into_owned());
        run_external_command(&pdfunite, &args, None, 90, cancel)?;
    } else if let Some(gs) = find_tool("gs") {
        let mut args = vec![
            "-q".to_string(), "-dSAFER".to_string(), "-dBATCH".to_string(),
            "-dNOPAUSE".to_string(), "-sDEVICE=pdfwrite".to_string(),
            format!("-sOutputFile={}", out_pdf.to_string_lossy().replace('%', "%%")),
        ];
        for p in pdfs {
            args.push(p.to_string_lossy().into_owned());
        }
        run_external_command(&gs, &args, None, 90, cancel)?;
    } else {
        // Pure-Rust fallback (lopdf import, no refit).
        let mut out_doc = Document::with_version("1.4");
        let pages_id = out_doc.new_object_id();
        let mut page_ids: Vec<lopdf::ObjectId> = Vec::new();
        let mut total = 0usize;
        for pdf in pdfs {
            let mut src = Document::load(pdf).map_err(|_e| pdf_cmd_failed(CMD, format!("Failed to open PDF: {}", pdf.display())))?;
            if src.is_encrypted() && src.decrypt("").is_err() {
                return Err(pdf_cmd_failed(CMD, format!("PDF is password-protected or encrypted: {}", pdf.display())));
            }
            let mut src_pages: Vec<lopdf::ObjectId> = src.get_pages().into_values().collect();
            src_pages.sort_unstable();
            for page_id in src_pages {
                let (w, h) = pdf_page_box_size(&src, page_id).unwrap_or((612.0, 792.0));
                let ids = import_page_into(&mut src, &mut out_doc, page_id, pages_id, w, h)?;
                page_ids.extend(ids);
                total += 1;
            }
        }
        if total == 0 {
            return Err(pdf_cmd_failed(CMD, "Failed to write merged PDF"));
        }
        let kids: Vec<Object> = page_ids.iter().copied().map(Object::Reference).collect();
        out_doc.objects.insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => page_ids.len() as i64 }));
        let catalog_id = out_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        out_doc.trailer.set("Root", catalog_id);
        let mut bytes: Vec<u8> = Vec::new();
        out_doc.save_to(&mut bytes).map_err(|e| pdf_cmd_failed(CMD, format!("Failed to write merged PDF: {e}")))?;
        let mut file = OpenOptions::new().write(true).create_new(true).open(out_pdf).map_err(BridgeError::Io)?;
        file.write_all(&bytes).map_err(BridgeError::Io)?;
        file.sync_all().map_err(BridgeError::Io)?;
        return Ok(total);
    }
    // Page count for the payload: sum lopdf page counts of the inputs.
    let mut total = 0usize;
    for pdf in pdfs {
        if let Ok(d) = Document::load(pdf) {
            total += d.get_pages().len();
        }
    }
    Ok(total)
}

fn char_to_winansi(ch: char) -> u8 {
    let code = ch as u32;
    if (0x20..=0x7E).contains(&code) {
        return code as u8;
    }
    match ch {
        '€' => 0x80,
        '‚' => 0x82,
        'ƒ' => 0x83,
        '„' => 0x84,
        '…' => 0x85,
        '†' => 0x86,
        '‡' => 0x87,
        'ˆ' => 0x88,
        '‰' => 0x89,
        'Š' => 0x8A,
        '‹' => 0x8B,
        'Œ' => 0x8C,
        'Ž' => 0x8E,
        '‘' => 0x91,
        '’' => 0x92,
        '“' => 0x93,
        '”' => 0x94,
        '•' => 0x95,
        '–' => 0x96,
        '—' => 0x97,
        '˜' => 0x98,
        '™' => 0x99,
        'š' => 0x9A,
        '›' => 0x9B,
        'œ' => 0x9C,
        'ž' => 0x9E,
        'Ÿ' => 0x9F,
        '\u{00A0}'..='\u{00FF}' => code as u8,
        _ => b'?',
    }
}

fn wrap_text_lines(text: &str, max_chars: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for raw_line in text.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        if raw_line.is_empty() {
            wrapped.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_len = 0usize;
        for ch in raw_line.chars() {
            let expanded = if ch == '\t' { "    " } else { "" };
            if !expanded.is_empty() {
                for _ in 0..4 {
                    if current_len >= max_chars {
                        wrapped.push(current);
                        current = String::new();
                        current_len = 0;
                    }
                    current.push(' ');
                    current_len += 1;
                }
                continue;
            }
            if current_len >= max_chars {
                wrapped.push(current);
                current = String::new();
                current_len = 0;
            }
            current.push(ch);
            current_len += 1;
        }
        wrapped.push(current);
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    wrapped
}

fn render_plain_text_to_pdf(text: &str, output: &Path, page_size: &str) -> Result<usize, BridgeError> {
    let (page_w, page_h) = if page_size.eq_ignore_ascii_case("letter") {
        (612.0_f32, 792.0_f32)
    } else {
        (595.28_f32, 841.89_f32)
    };
    let margin = 48.0_f32;
    let font_size = 11.0_f32;
    let line_height = 14.5_f32;
    let lines_per_page = (((page_h - 2.0 * margin) / line_height).floor() as usize).max(1);
    let max_chars = (((page_w - 2.0 * margin) / (font_size * 0.56)).floor() as usize).max(30);

    let all_lines = wrap_text_lines(text, max_chars);
    let chunks: Vec<&[String]> = all_lines.chunks(lines_per_page).collect();
    if chunks.len() > MAX_PDF_PAGES {
        return Err(BridgeError::CommandFailed(
            "convert-doc".to_string(),
            format!("PDF output exceeds {MAX_PDF_PAGES}-page safety limit"),
        ));
    }

    let mut doc = Document::with_version("1.4");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });

    let mut page_ids = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let mut ops = Vec::with_capacity(chunk.len() * 2 + 4);
        ops.push(Operation::new("BT", vec![]));
        ops.push(Operation::new(
            "Tf",
            vec![Object::Name(b"F1".to_vec()), font_size.into()],
        ));
        let start_y = page_h - margin - font_size;
        ops.push(Operation::new(
            "Td",
            vec![margin.into(), start_y.into()],
        ));
        ops.push(Operation::new("TL", vec![line_height.into()]));

        for (idx, line) in chunk.iter().enumerate() {
            let encoded: Vec<u8> = line.chars().map(char_to_winansi).collect();
            if idx == 0 {
                ops.push(Operation::new("Tj", vec![Object::string_literal(encoded)]));
            } else {
                ops.push(Operation::new("T*", vec![]));
                ops.push(Operation::new("Tj", vec![Object::string_literal(encoded)]));
            }
        }
        ops.push(Operation::new("ET", vec![]));

        let content_bytes = Content { operations: ops }.encode().map_err(|e| {
            BridgeError::CommandFailed("convert-doc".into(), format!("PDF encode error: {e}"))
        })?;
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), page_w.into(), page_h.into()],
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        page_ids.push(page_id);
    }

    let kids: Vec<Object> = page_ids.iter().copied().map(Object::Reference).collect();
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => page_ids.len() as i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    doc.save(output).map_err(|e| {
        BridgeError::CommandFailed("convert-doc".into(), format!("Failed to save PDF: {e}"))
    })?;
    Ok(page_ids.len())
}

fn extract_iwork_preview_pdf(input: &Path, output: &Path) -> Result<Value, BridgeError> {
    if output.symlink_metadata().is_ok() {
        return Err(BridgeError::CommandFailed(
            "convert-doc".into(),
            format!("Refusing to overwrite existing output: {}", output.display()),
        ));
    }
    let meta = fs::symlink_metadata(input)?;
    if meta.file_type().is_symlink() {
        return Err(BridgeError::CommandFailed(
            "convert-doc".into(),
            "Refusing symlinked iWork input".into(),
        ));
    }

    if meta.is_dir() {
        let preview = input.join("QuickLook/Preview.pdf");
        let pmeta = fs::symlink_metadata(&preview).map_err(|_| {
            BridgeError::CommandFailed(
                "convert-doc".into(),
                "iWork bundle is missing QuickLook/Preview.pdf".into(),
            )
        })?;
        if pmeta.file_type().is_symlink() || pmeta.len() > MAX_CONTAINER_EXPANDED_BYTES {
            return Err(BridgeError::CommandFailed(
                "convert-doc".into(),
                "Invalid or oversized QuickLook/Preview.pdf".into(),
            ));
        }
        let data = fs::read(&preview)?;
        if !data.starts_with(b"%PDF-") {
            return Err(BridgeError::CommandFailed(
                "convert-doc".into(),
                "iWork Preview.pdf is not a valid PDF".into(),
            ));
        }
        fs::write(output, data)?;
        return Ok(json!({ "ok": true, "engine": "iwork-preview", "output": output.to_string_lossy() }));
    }

    let file = File::open(input)?;
    let mut archive = ZipArchive::new(file).map_err(|e| {
        BridgeError::CommandFailed("convert-doc".into(), format!("Invalid iWork archive: {e}"))
    })?;
    let entry = archive.by_name("QuickLook/Preview.pdf").map_err(|_| {
        BridgeError::CommandFailed(
            "convert-doc".into(),
            "iWork archive has no QuickLook/Preview.pdf (full iWork export requires macOS)".into(),
        )
    })?;
    if entry.size() > MAX_CONTAINER_EXPANDED_BYTES {
        return Err(BridgeError::CommandFailed(
            "convert-doc".into(),
            "iWork QuickLook/Preview.pdf exceeds 256 MiB safety limit".into(),
        ));
    }
    let mut buf = Vec::new();
    entry
        .take(MAX_CONTAINER_EXPANDED_BYTES + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_CONTAINER_EXPANDED_BYTES || !buf.starts_with(b"%PDF-") {
        return Err(BridgeError::CommandFailed(
            "convert-doc".into(),
            "Invalid or oversized iWork Preview.pdf".into(),
        ));
    }
    fs::write(output, buf)?;
    Ok(json!({ "ok": true, "engine": "iwork-preview", "output": output.to_string_lossy() }))
}

pub fn convert_doc(
    input: &Path,
    format: &str,
    output: &Path,
    page_size: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    let in_ext = ext_lower(input);
    let fmt_upper = format.trim().to_ascii_uppercase();

    if matches!(in_ext.as_str(), "pages" | "numbers" | "key") {
        if fmt_upper == "PDF" {
            return extract_iwork_preview_pdf(input, output);
        }
        return Err(BridgeError::CommandFailed(
            "convert-doc".into(),
            format!("Exporting .{in_ext} to {fmt_upper} is only available on macOS"),
        ));
    }

    let tmp = TempWorkDir::new()?;
    let effective_input: PathBuf = if matches!(in_ext.as_str(), "html" | "htm") {
        let meta = fs::metadata(input)?;
        if meta.len() > MAX_HTML_BYTES {
            return Err(BridgeError::CommandFailed(
                "convert-doc".into(),
                "HTML document exceeds 20 MiB safety limit".into(),
            ));
        }
        let raw = fs::read_to_string(input).map_err(|e| {
            BridgeError::CommandFailed("convert-doc".into(), format!("Could not read HTML: {e}"))
        })?;
        let sanitized = sanitize_html_for_offline_import(&raw);
        let safe_html = tmp.path().join("sanitized.html");
        fs::write(&safe_html, sanitized.as_bytes())?;
        safe_html
    } else {
        input.to_path_buf()
    };

    if fmt_upper == "PDF" {
        if in_ext != "txt" && find_tool("soffice").is_some() {
            if let Some(soffice) = find_tool("soffice").or_else(|| find_tool("libreoffice")) {
                let out_dir = tmp.path().join("lo-out");
                fs::create_dir_all(&out_dir)?;
                let args = vec![
                    "--headless".to_string(),
                    "--norestore".to_string(),
                    "--nodefault".to_string(),
                    "--nolockcheck".to_string(),
                    "--convert-to".to_string(),
                    "pdf".to_string(),
                    "--outdir".to_string(),
                    out_dir.to_string_lossy().into_owned(),
                    effective_input.to_string_lossy().into_owned(),
                ];
                if run_external_command(&soffice, &args, None, 120, cancel).is_ok() {
                    if let Some(produced) = fs::read_dir(&out_dir)
                        .ok()
                        .and_then(|rd| {
                            rd.flatten()
                                .map(|e| e.path())
                                .find(|p| p.extension().and_then(|s| s.to_str()) == Some("pdf"))
                        })
                    {
                        let pages = load_unlocked_pdf_pages(&produced, "convert-doc").unwrap_or(1);
                        fs::copy(&produced, output)?;
                        return Ok(json!({
                            "ok": true,
                            "output": output.to_string_lossy(),
                            "pages": pages,
                        }));
                    }
                }
            }
        }

        let plain_text = if in_ext == "txt" {
            fs::read_to_string(&effective_input)?
        } else if matches!(in_ext.as_str(), "html" | "htm") {
            let html = fs::read_to_string(&effective_input)?;
            document::html_to_plain_text(&html)
        } else if let Some(pandoc) = find_tool("pandoc") {
            let from = match in_ext.as_str() {
                "docx" => "docx",
                "odt" => "odt",
                "rtf" => "rtf",
                "md" | "markdown" => "markdown",
                other => other,
            };
            let args = vec![
                "--from".to_string(),
                from.to_string(),
                "--to".to_string(),
                "plain".to_string(),
                effective_input.to_string_lossy().into_owned(),
            ];
            run_external_command(&pandoc, &args, Some(tmp.path()), 120, cancel)?.0
        } else {
            return Err(BridgeError::CommandFailed(
                "convert-doc".into(),
                format!("Converting .{in_ext} to PDF on Linux requires LibreOffice or Pandoc"),
            ));
        };

        let pages = render_plain_text_to_pdf(&plain_text, output, page_size)?;
        return Ok(json!({
            "ok": true,
            "output": output.to_string_lossy(),
            "pages": pages,
        }));
    }

    if let Some(soffice) = find_tool("soffice").or_else(|| find_tool("libreoffice")) {
        let target_ext = match fmt_upper.as_str() {
            "DOCX" => "docx",
            "ODT" => "odt",
            "RTF" => "rtf",
            "HTML" => "html",
            "TXT" => "txt",
            other => {
                return Err(BridgeError::CommandFailed(
                    "convert-doc".into(),
                    format!("Unsupported document target format: {other}"),
                ))
            }
        };
        let out_dir = tmp.path().join("lo-out");
        fs::create_dir_all(&out_dir)?;
        let args = vec![
            "--headless".to_string(),
            "--norestore".to_string(),
            "--nodefault".to_string(),
            "--nolockcheck".to_string(),
            "--convert-to".to_string(),
            target_ext.to_string(),
            "--outdir".to_string(),
            out_dir.to_string_lossy().into_owned(),
            effective_input.to_string_lossy().into_owned(),
        ];
        if run_external_command(&soffice, &args, None, 120, cancel).is_ok() {
            if let Some(produced) = fs::read_dir(&out_dir)
                .ok()
                .and_then(|rd| {
                    rd.flatten()
                        .map(|e| e.path())
                        .find(|p| p.extension().and_then(|s| s.to_str()) == Some(target_ext))
                })
            {
                fs::copy(&produced, output)?;
                return Ok(json!({
                    "ok": true,
                    "output": output.to_string_lossy(),
                }));
            }
        }
    }

    if in_ext == "txt" && fmt_upper == "TXT" {
        fs::copy(&effective_input, output)?;
        return Ok(json!({ "ok": true, "output": output.to_string_lossy() }));
    }
    if matches!(in_ext.as_str(), "html" | "htm") && fmt_upper == "TXT" {
        let html = fs::read_to_string(&effective_input)?;
        fs::write(output, document::html_to_plain_text(&html).as_bytes())?;
        return Ok(json!({ "ok": true, "output": output.to_string_lossy() }));
    }

    let pandoc = find_tool("pandoc").ok_or_else(|| {
        BridgeError::CommandFailed(
            "convert-doc".into(),
            format!("Converting .{in_ext} to {fmt_upper} on Linux requires LibreOffice ('soffice') or 'pandoc'"),
        )
    })?;

    let (pandoc_input, from_fmt): (PathBuf, &str) = if in_ext == "txt" {
        let raw = fs::read_to_string(&effective_input)?;
        let html = document::plain_text_to_html("FLIP Document", &raw);
        let html_path = tmp.path().join("txt-wrap.html");
        fs::write(&html_path, html.as_bytes())?;
        (html_path, "html")
    } else {
        let from = match in_ext.as_str() {
            "html" | "htm" => "html",
            "docx" => "docx",
            "odt" => "odt",
            "rtf" => "rtf",
            "md" | "markdown" => "markdown",
            "doc" => {
                return Err(BridgeError::CommandFailed(
                    "convert-doc".into(),
                    "Converting legacy .doc files on Linux requires LibreOffice ('soffice')".into(),
                ))
            }
            other => other,
        };
        (effective_input, from)
    };

    let to_fmt = match fmt_upper.as_str() {
        "TXT" => "plain",
        "HTML" => "html5",
        "DOCX" => "docx",
        "ODT" => "odt",
        "RTF" => "rtf",
        other => {
            return Err(BridgeError::CommandFailed(
                "convert-doc".into(),
                format!("Unsupported document target format: {other}"),
            ))
        }
    };

    let args = vec![
        "--standalone".to_string(),
        "--from".to_string(),
        from_fmt.to_string(),
        "--to".to_string(),
        to_fmt.to_string(),
        "--output".to_string(),
        output.to_string_lossy().into_owned(),
        "--metadata".to_string(),
        "title=FLIP Document".to_string(),
        pandoc_input.to_string_lossy().into_owned(),
    ];
    run_external_command(&pandoc, &args, Some(tmp.path()), 120, cancel)?;

    Ok(json!({
        "ok": true,
        "output": output.to_string_lossy(),
    }))
}

pub fn convert_av(
    input: &Path,
    format: &str,
    output: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    let ffmpeg = find_tool("ffmpeg").ok_or_else(|| {
        BridgeError::CommandFailed(
            "convert-av".to_string(),
            "FFmpeg is required for media conversion on Linux. Install ffmpeg.".to_string(),
        )
    })?;

    let fmt = format.trim().to_ascii_uppercase();
    let mut args = vec![
        "-y".to_string(),
        "-nostdin".to_string(),
        "-hide_banner".to_string(),
        "-i".to_string(),
        input.to_string_lossy().into_owned(),
    ];
    match fmt.as_str() {
        "WAV" => args.extend(["-vn".into(), "-acodec".into(), "pcm_s16le".into()]),
        "AIFF" => args.extend(["-vn".into(), "-acodec".into(), "pcm_s16be".into()]),
        "ALAC" => args.extend(["-vn".into(), "-acodec".into(), "alac".into(), "-f".into(), "ipod".into()]),
        "CAF" => args.extend(["-vn".into(), "-acodec".into(), "pcm_s16le".into(), "-f".into(), "caf".into()]),
        "FLAC" => args.extend(["-vn".into(), "-acodec".into(), "flac".into()]),
        "M4A" => args.extend(["-vn".into(), "-acodec".into(), "aac".into(), "-b:a".into(), "192k".into(), "-f".into(), "ipod".into()]),
        "MP4" | "MOV" => args.extend([
            "-vf".into(),
            "scale=trunc(iw/2)*2:trunc(ih/2)*2".into(),
            "-c:v".into(),
            "libx264".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-c:a".into(),
            "aac".into(),
        ]),
        "M4V" => args.extend([
            "-vf".into(),
            "scale=trunc(iw/2)*2:trunc(ih/2)*2".into(),
            "-c:v".into(),
            "libx264".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-c:a".into(),
            "aac".into(),
            "-f".into(),
            "ipod".into(),
        ]),
        "GIF" => args.extend([
            "-t".into(),
            "15".into(),
            "-vf".into(),
            "fps=12,scale='min(480,iw)':-1:flags=lanczos".into(),
            "-loop".into(),
            "0".into(),
        ]),
        other => {
            return Err(BridgeError::CommandFailed(
                "convert-av".to_string(),
                format!("Unsupported media target format: {other}"),
            ))
        }
    }
    args.push(output.to_string_lossy().into_owned());
    run_external_command(&ffmpeg, &args, None, 300, cancel)?;

    Ok(json!({
        "ok": true,
        "output": output.to_string_lossy(),
    }))
}

pub fn feedback_with_intensity(
    kind: &str,
    wav_path: Option<&Path>,
    intensity: Option<&str>,
) -> Result<(), BridgeError> {
    audio_linux::play_feedback(kind, wav_path, intensity);
    Ok(())
}

pub fn notify(title: &str, body: &str, reveal_path: Option<&Path>) -> Result<Value, BridgeError> {
    let clean_title: String = title.trim().chars().take(160).collect();
    let clean_body: String = body.trim().chars().take(320).collect();
    if clean_title.is_empty() || clean_body.is_empty() {
        return Ok(json!({
            "ok": false,
            "method": "notify-rust",
            "error": "Notification title and body must be non-empty",
        }));
    }

    let res = notify_rust::Notification::new()
        .summary(&clean_title)
        .body(&clean_body)
        .appname("FLIP")
        .show();

    match res {
        Ok(_) => Ok(json!({
            "ok": true,
            "method": "notify-rust",
            "title": clean_title,
            "body": clean_body,
            "revealPath": reveal_path.map(|p| p.to_string_lossy().into_owned()),
        })),
        Err(err) => {
            // Headless environments (Docker / CI) may lack a D-Bus notification daemon;
            // degrade gracefully without failing conversions.
            Ok(json!({
                "ok": false,
                "method": "notify-rust",
                "error": err.to_string(),
            }))
        }
    }
}

// ---------------------------------------------------------------------------
// v1.0.0 helpers: pick-file / pick-hero / audio-peaks / waveform-png /
// strip-metadata / trash / restore-from-trash (Linux counterparts of the
// macOS bridge commands; JSON keys mirror the Swift payloads exactly).
// ---------------------------------------------------------------------------

const HERO_CHARACTER_EXTENSIONS: [&str; 5] = ["blend", "fbx", "glb", "gltf", "obj"];

fn pick_cancelled() -> PickFileResult {
    PickFileResult { ok: false, cancelled: true, path: None }
}

fn pick_selected(path: String) -> PickFileResult {
    PickFileResult { ok: true, cancelled: false, path: Some(path) }
}

fn no_dialog_error() -> BridgeError {
    BridgeError::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "No file dialog available (install zenity, kdialog or python3-tk)",
    ))
}

/// Runs a GUI file dialog: zenity -> kdialog -> python3 tkinter.
/// Ok(Some(path)) picked, Ok(None) cancelled.
fn run_gui_file_dialog(
    mode: &str,
    title: Option<&str>,
    default_name: Option<&str>,
    extensions: Option<&[&str]>,
    choose_dir: bool,
) -> Result<Option<String>, BridgeError> {
    if let Some(zenity) = find_tool("zenity") {
        let mut args: Vec<String> = Vec::new();
        if choose_dir {
            args.push("--file-selection".into());
            args.push("--directory".into());
        } else if mode == "save" {
            args.push("--save".into());
            args.push("--file-selection".into());
            if let Some(name) = default_name.filter(|s| !s.trim().is_empty()) {
                args.push(format!("--filename={name}"));
            }
        } else {
            args.push("--file-selection".into());
        }
        if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
            args.push(format!("--title={t}"));
        }
        if !choose_dir {
            if let Some(exts) = extensions.filter(|e| !e.is_empty()) {
                let pattern = exts.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(" ");
                args.push(format!("--file-filter={pattern}"));
            }
        }
        let (stdout, _stderr) = run_external_command(&zenity, &args, None, 600, None)?;
        let picked = stdout.trim();
        return Ok(if picked.is_empty() { None } else { Some(picked.to_string()) });
    }
    if let Some(kdialog) = find_tool("kdialog") {
        let mut args: Vec<String> = Vec::new();
        if choose_dir {
            args.push("--getexistingdirectory".into());
            args.push(".".into());
        } else if mode == "save" {
            args.push("--getsavefilename".into());
            args.push(default_name.filter(|s| !s.trim().is_empty()).unwrap_or("").to_string());
            if let Some(exts) = extensions.filter(|e| !e.is_empty()) {
                args.push(exts.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(" "));
            }
        } else {
            args.push("--getopenfilename".to_string());
            args.push(String::new());
            if let Some(exts) = extensions.filter(|e| !e.is_empty()) {
                args.push(exts.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(" "));
            }
        }
        if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
            args.push("--title".into());
            args.push(t.to_string());
        }
        let (stdout, _stderr) = run_external_command(&kdialog, &args, None, 600, None)?;
        let picked = stdout.trim();
        return Ok(if picked.is_empty() { None } else { Some(picked.to_string()) });
    }
    if let Some(python3) = find_tool("python3") {
        let script = r#"
import sys
mode, title, default_name, choose_dir = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4] == "1"
exts = sys.argv[5:] if len(sys.argv) > 5 else []
try:
    import tkinter
    from tkinter import filedialog
except Exception:
    sys.exit(3)
root = tkinter.Tk()
root.withdraw()
root.attributes("-topmost", True)
filetypes = [("Supported files", " ".join("*." + e for e in exts))] if exts else []
if choose_dir:
    result = filedialog.askdirectory(title=title or None, mustexist=False)
elif mode == "save":
    result = filedialog.asksaveasfilename(title=title or None, initialfile=default_name or None, filetypes=filetypes)
else:
    result = filedialog.askopenfilename(title=title or None, filetypes=filetypes)
root.destroy()
if result:
    print(result)
"#;
        let mut args: Vec<String> = vec![
            "-c".into(), script.into(), mode.to_string(),
            title.unwrap_or("").to_string(),
            default_name.unwrap_or("").to_string(),
            if choose_dir { "1".into() } else { "0".into() },
        ];
        if let Some(exts) = extensions {
            args.extend(exts.iter().map(|e| e.to_string()));
        }
        // tkinter needs a display; without one (headless/CI) a cancel would
        // look like a hard failure, so report cancelled instead.
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Ok(None);
        }
        match run_external_command(&python3, &args, None, 600, None) {
            Ok((stdout, _)) => {
                let picked = stdout.trim();
                return Ok(if picked.is_empty() { None } else { Some(picked.to_string()) });
            }
            Err(e) => {
                let msg = e.to_string();
                let low = msg.to_ascii_lowercase();
                if msg.contains("exit status 3")
                    || low.contains("no module")
                    || low.contains("can't connect")
                    || low.contains("cannot open display")
                    || low.contains("no display name")
                {
                    return Err(no_dialog_error());
                }
                return Err(e);
            }
        }
    }
    Err(no_dialog_error())
}

/// Linux counterpart of the macOS bridge `pick-file` command.
pub fn pick_file(
    mode: &str,
    title: Option<&str>,
    default_name: Option<&str>,
) -> Result<PickFileResult, BridgeError> {
    let mode = mode.trim().to_ascii_lowercase();
    if mode != "open" && mode != "save" {
        return Err(BridgeError::CommandFailed(
            "pick-file".to_string(),
            format!("Unknown pick-file mode: {mode}"),
        ));
    }
    match run_gui_file_dialog(&mode, title, default_name, None, false)? {
        Some(path) => Ok(pick_selected(path)),
        None => Ok(pick_cancelled()),
    }
}

/// Linux counterpart of the macOS bridge `pick-hero` command.
pub fn pick_hero(subcommand: &str) -> Result<PickFileResult, BridgeError> {
    match subcommand.trim().to_ascii_lowercase().as_str() {
        "character" => {
            let exts: Vec<&str> = HERO_CHARACTER_EXTENSIONS.to_vec();
            match run_gui_file_dialog("open", Some("Select a character or rig"), None, Some(&exts), false)? {
                Some(path) => Ok(pick_selected(path)),
                None => Ok(pick_cancelled()),
            }
        }
        "output" => match run_gui_file_dialog("open", Some("Choose an output folder"), None, None, true)? {
            Some(path) => Ok(pick_selected(path)),
            None => Ok(pick_cancelled()),
        },
        other => Err(BridgeError::CommandFailed(
            "pick-hero".to_string(),
            format!("Unknown pick-hero subcommand: {other}"),
        )),
    }
}

fn ffprobe_duration_seconds(ffprobe: &Path, path: &Path) -> f64 {
    let args = vec![
        "-v".to_string(), "error".to_string(),
        "-show_entries".to_string(), "format=duration".to_string(),
        "-of".to_string(), "default=noprint_wrappers=1:nokey=1".to_string(),
        path.to_string_lossy().into_owned(),
    ];
    match run_external_command(ffprobe, &args, None, 15, None) {
        Ok((out, _)) => out.trim().parse::<f64>().unwrap_or(0.0).max(0.0),
        Err(_) => 0.0,
    }
}

fn decode_audio_peaks_samples(path: &Path) -> Result<Vec<i16>, BridgeError> {
    let ffmpeg = find_tool("ffmpeg").ok_or_else(|| {
        BridgeError::CommandFailed(
            "audio-peaks".to_string(),
            "FFmpeg is required for audio peaks on Linux. Install ffmpeg.".to_string(),
        )
    })?;
    let args = vec![
        "-v".to_string(), "error".to_string(),
        "-i".to_string(), path.to_string_lossy().into_owned(),
        "-ac".to_string(), "1".to_string(),
        "-ar".to_string(), "8000".to_string(),
        "-f".to_string(), "s16le".to_string(),
        "-".to_string(),
    ];
    let mut child = Command::new(&ffmpeg)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(BridgeError::Io)?;
    let mut raw: Vec<u8> = Vec::new();
    if let Some(mut so) = child.stdout.take() {
        so.read_to_end(&mut raw).map_err(BridgeError::Io)?;
    }
    let status = child.wait().map_err(BridgeError::Io)?;
    if !status.success() || raw.is_empty() {
        return Err(BridgeError::CommandFailed(
            "audio-peaks".to_string(),
            format!("Could not decode audio file: {}", path.display()),
        ));
    }
    let mut samples = Vec::with_capacity(raw.len() / 2);
    for chunk in raw.as_chunks::<2>().0 {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok(samples)
}

/// Linux counterpart of the macOS bridge `audio-peaks` command.
pub fn audio_peaks(path: &Path, buckets: u32) -> Result<AudioPeaksResult, BridgeError> {
    let clamped = clamp_audio_peaks_buckets(buckets);
    let samples = decode_audio_peaks_samples(path)?;
    let duration_seconds = match find_tool("ffprobe") {
        Some(ffprobe) => {
            let d = ffprobe_duration_seconds(&ffprobe, path);
            if d > 0.0 { d } else { samples.len() as f64 / 8000.0 }
        }
        None => samples.len() as f64 / 8000.0,
    };
    let total = samples.len();
    let mut peaks = vec![0.0f64; clamped as usize];
    for (i, &sample) in samples.iter().enumerate() {
        let idx = (((i as u64) * (clamped as u64)) / (total.max(1) as u64)) as usize;
        let idx = idx.min((clamped.saturating_sub(1)) as usize);
        let amp = (sample.unsigned_abs() as f64 / 32768.0).min(1.0);
        if amp > peaks[idx] {
            peaks[idx] = amp;
        }
    }
    Ok(AudioPeaksResult {
        ok: true,
        peaks,
        duration_seconds,
        buckets: clamped,
        error: None,
    })
}

/// Linux counterpart of the macOS bridge `waveform-png` command. Returns the
/// Swift payload `{ ok, output, width, height, duration }`.
pub fn waveform_png(
    input: &Path,
    output_png: &Path,
    width: u32,
    height: u32,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
        return Err(BridgeError::CommandFailed(
            "waveform-png".to_string(),
            format!("waveform-png dimensions must be between 1 and 8192 pixels (got {width}x{height})"),
        ));
    }
    if output_png.symlink_metadata().is_ok() {
        return Err(BridgeError::CommandFailed(
            "waveform-png".to_string(),
            format!("Refusing to overwrite existing output PNG: {}", output_png.display()),
        ));
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(BridgeError::Cancelled);
    }
    let peaks_result = audio_peaks(input, width)?;
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(BridgeError::Cancelled);
    }
    let peaks = &peaks_result.peaks;
    let mut img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::new(width, height);
    let bar_color: Rgba<u8> = Rgba([255, 122, 0, 255]); // FLIP orange
    let mid_y = height as f64 / 2.0;
    let usable_h = ((height as f64) - 4.0).max(1.0);
    for x in 0..width {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BridgeError::Cancelled);
        }
        let idx = (((x as usize) * peaks.len()) / (width as usize).max(1)).min(peaks.len().saturating_sub(1));
        let peak = peaks.get(idx).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        let bar_h = (peak * usable_h).max(1.0);
        let y0 = (mid_y - bar_h / 2.0).floor().clamp(0.0, height as f64) as u32;
        let y1 = (mid_y + bar_h / 2.0).ceil().clamp(y0 as f64 + 1.0, height as f64) as u32;
        for y in y0..y1.min(height) {
            img.put_pixel(x, y, bar_color);
        }
    }
    img.save_with_format(output_png, ImageFormat::Png).map_err(|e| {
        BridgeError::CommandFailed(
            "waveform-png".to_string(),
            format!("Failed to finalize image file {}: {e}", output_png.display()),
        )
    })?;
    Ok(json!({
        "ok": true,
        "output": output_png.to_string_lossy(),
        "width": width,
        "height": height,
        "duration": peaks_result.duration_seconds,
    }))
}

fn pdf_cmd_failed(cmd: &str, msg: impl Into<String>) -> BridgeError {
    BridgeError::CommandFailed(cmd.to_string(), msg.into())
}

/// Borrow-safe per-page metadata cleanup for `strip_pdf_metadata`: removes page
/// `/Metadata` and `/PieceInfo`, and for every annotation dict removes `/T`,
/// `/Author`, `/NM` (Widget annotations keep `/T`: it is the form-field name).
fn strip_pdf_pages_metadata(
    doc: &mut Document,
    page_ids: &[lopdf::ObjectId],
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(usize, usize), BridgeError> {
    let mut annotations_cleared: usize = 0;
    let page_xmp_remaining: usize = 0;
    for &page_id in page_ids {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BridgeError::Cancelled);
        }
        let annot_ids: Vec<lopdf::ObjectId> = match doc.objects.get(&page_id) {
            Some(Object::Dictionary(page)) => {
                let has_page_xmp = page.get(b"Metadata").is_ok();
                if has_page_xmp {
                    // Swift reports pageXMP as the *remaining* page XMP count
                    // (0 once stripped); count removals separately below.
                    let _ = has_page_xmp;
                }
                match page.get(b"Annots") {
                    Ok(Object::Array(items)) => items.iter().filter_map(|o| o.as_reference().ok()).collect(),
                    Ok(Object::Reference(id)) => match doc.objects.get(id) {
                        Some(Object::Array(items)) => items.iter().filter_map(|o| o.as_reference().ok()).collect(),
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        };
        if let Some(Object::Dictionary(page)) = doc.objects.get_mut(&page_id) {
            page.remove(b"Metadata");
            page.remove(b"PieceInfo");
        }
        for annot_id in annot_ids {
            if let Some(Object::Dictionary(annot)) = doc.objects.get_mut(&annot_id) {
                let subtype = annot.get(b"Subtype").ok()
                    .and_then(|o| o.as_name().ok())
                    .map(|n| String::from_utf8_lossy(n).into_owned())
                    .unwrap_or_default();
                let is_widget = subtype.eq_ignore_ascii_case("Widget");
                let had_author = annot.get(b"T").is_ok() || annot.get(b"Author").is_ok() || annot.get(b"NM").is_ok();
                if had_author {
                    annotations_cleared += 1;
                }
                if !is_widget {
                    annot.remove(b"T");
                }
                annot.remove(b"Author");
                annot.remove(b"NM");
            }
        }
        if let Some(Object::Dictionary(page)) = doc.objects.get_mut(&page_id) {
            if let Ok(Object::Array(items)) = page.get_mut(b"Annots") {
                for item in items.iter_mut() {
                    if let Object::Dictionary(annot) = item {
                        let subtype = annot.get(b"Subtype").ok()
                            .and_then(|o| o.as_name().ok())
                            .map(|n| String::from_utf8_lossy(n).into_owned())
                            .unwrap_or_default();
                        let is_widget = subtype.eq_ignore_ascii_case("Widget");
                        let had_author = annot.get(b"T").is_ok() || annot.get(b"Author").is_ok() || annot.get(b"NM").is_ok();
                        if had_author {
                            annotations_cleared += 1;
                        }
                        if !is_widget {
                            annot.remove(b"T");
                        }
                        annot.remove(b"Author");
                        annot.remove(b"NM");
                    }
                }
            }
        }
    }
    Ok((annotations_cleared, page_xmp_remaining))
}

/// Deletes every object no longer reachable from the trailer (catalog/pages/
/// contents/annotations...) so removed Info/XMP objects cannot leak their
/// bytes into the saved file. lopdf's `Document::save_to` writes all objects.
fn prune_unreachable_objects(doc: &mut Document) {
    use std::collections::HashSet;
    fn collect(obj: &Object, doc: &Document, seen: &mut HashSet<lopdf::ObjectId>) {
        match obj {
            Object::Reference(id) => {
                if seen.insert(*id) {
                    if let Some(o) = doc.objects.get(id) {
                        collect(o, doc, seen);
                    }
                }
            }
            Object::Array(items) => {
                for it in items {
                    collect(it, doc, seen);
                }
            }
            Object::Dictionary(dict) => {
                for (_k, v) in dict.iter() {
                    collect(v, doc, seen);
                }
            }
            Object::Stream(stream) => {
                for (_k, v) in stream.dict.iter() {
                    collect(v, doc, seen);
                }
            }
            _ => {}
        }
    }
    let mut seen: HashSet<lopdf::ObjectId> = HashSet::new();
    collect(&Object::Dictionary(doc.trailer.clone()), doc, &mut seen);
    doc.objects.retain(|id, _| seen.contains(id));
}

/// Linux counterpart of the macOS bridge `strip-metadata` command: removes the
/// Info dictionary, catalog/page XMP, PieceInfo and annotation authors with
/// `lopdf`, verifies the output (readable, same page count, no Info / catalog
/// XMP) before writing it, and never overwrites.
pub fn strip_pdf_metadata(
    input: &Path,
    output_pdf: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, BridgeError> {
    const CMD: &str = "strip-metadata";
    if output_pdf.symlink_metadata().is_ok() {
        return Err(pdf_cmd_failed(CMD, format!("Refusing to overwrite existing output PDF: {}", output_pdf.display())));
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(BridgeError::Cancelled);
    }
    let mut doc = Document::load(input).map_err(|e| {
        let msg = e.to_string();
        let low = msg.to_ascii_lowercase();
        if low.contains("encrypt") || low.contains("decrypt") || low.contains("password") {
            pdf_cmd_failed(CMD, "PDF is password-protected or encrypted")
        } else {
            pdf_cmd_failed(CMD, format!("Failed to open PDF: {}", input.display()))
        }
    })?;
    if doc.is_encrypted() && doc.decrypt("").is_err() {
        return Err(pdf_cmd_failed(CMD, "PDF is password-protected or encrypted"));
    }
    let pages = doc.get_pages().len();
    validate_pdf_page_count(pages, CMD)?;
    let mut page_ids: Vec<lopdf::ObjectId> = doc.get_pages().into_values().collect();
    page_ids.sort_unstable();
    let input_bytes = fs::metadata(input).map(|m| m.len()).unwrap_or(0);

    doc.trailer.remove(b"Info");
    if let Ok(catalog) = doc.catalog_mut() {
        catalog.remove(b"Metadata");
        catalog.remove(b"PieceInfo");
    }
    let (annotations_cleared, page_xmp_removed) = strip_pdf_pages_metadata(&mut doc, &page_ids, cancel)?;

    prune_unreachable_objects(&mut doc);
    let mut out_bytes: Vec<u8> = Vec::new();
    doc.save_to(&mut out_bytes).map_err(|e| pdf_cmd_failed(CMD, format!("Failed to write stripped PDF: {e}")))?;
    if out_bytes.len() < 5 || &out_bytes[..5] != b"%PDF-" {
        return Err(pdf_cmd_failed(CMD, format!("Stripped PDF failed verification: invalid output {}", output_pdf.display())));
    }
    let check = Document::load_from(Cursor::new(&out_bytes)).map_err(|e| {
        pdf_cmd_failed(CMD, format!("Stripped PDF failed verification (reopen): {e}"))
    })?;
    if check.get_pages().len() != pages {
        return Err(pdf_cmd_failed(CMD, "Stripped PDF failed verification: page count changed"));
    }
    if check.trailer.get(b"Info").is_ok() {
        return Err(pdf_cmd_failed(CMD, "Stripped PDF failed verification: Info dictionary survived"));
    }
    let catalog_xmp_present = check.catalog().map(|c| c.get(b"Metadata").is_ok()).unwrap_or(false);
    if catalog_xmp_present {
        return Err(pdf_cmd_failed(CMD, "Stripped PDF failed verification: catalog XMP survived"));
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(output_pdf).map_err(BridgeError::Io)?;
    file.write_all(&out_bytes).map_err(BridgeError::Io)?;
    file.sync_all().map_err(BridgeError::Io)?;
    let output_bytes = out_bytes.len() as u64;

    Ok(json!({
        "ok": true,
        "output": output_pdf.to_string_lossy(),
        "pages": pages,
        "annotationsCleared": annotations_cleared,
        "catalogXMP": false,
        "pageXMP": page_xmp_removed,
        "catalogPieceInfo": false,
        "pagePieceInfo": 0,
        "images": 0,
        "gpsImages": 0,
        "gpsRemoved": 0,
        "gpsKept": 0,
        "inputBytes": input_bytes,
        "outputBytes": output_bytes,
    }))
}

fn trash_root() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("Trash");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/share/Trash")
}

fn trashinfo_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[allow(dead_code)]
fn trashinfo_unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    while i < bytes.len() {
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) => {
            let is_dir = src.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false);
            let copied = if is_dir { copy_dir_all(src, dst) } else { fs::copy(src, dst).map(|_| ()) };
            match copied {
                Ok(()) => {
                    let _ = fs::remove_dir_all(src);
                    let _ = fs::remove_file(src);
                    Ok(())
                }
                Err(_) => Err(e),
            }
        }
    }
}

/// Moves files to the Trash per the freedesktop.org spec. Returns the Swift
/// payload `{ ok, trashed: [trashedPath...], failed: [{path, error}...] }`.
pub fn trash_paths(paths: &[String]) -> Result<Value, BridgeError> {
    if paths.is_empty() {
        return Err(pdf_cmd_failed("trash", "trash <path>..."));
    }
    let root = trash_root();
    let files_dir = root.join("files");
    let info_dir = root.join("info");
    fs::create_dir_all(&files_dir).map_err(BridgeError::Io)?;
    fs::create_dir_all(&info_dir).map_err(BridgeError::Io)?;
    let timestamp = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let mut trashed: Vec<String> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    for raw in paths {
        let src = PathBuf::from(raw);
        let name = match src.file_name().and_then(|s| s.to_str()) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => {
                failed.push(json!({ "path": raw, "error": "invalid path" }));
                continue;
            }
        };
        let abs = if src.is_absolute() {
            src.clone()
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(&src)
        };
        let mut dest_name = name.clone();
        let mut dest = files_dir.join(&dest_name);
        let mut suffix = 1u32;
        while dest.symlink_metadata().is_ok()
            || info_dir.join(format!("{dest_name}.trashinfo")).symlink_metadata().is_ok()
        {
            dest_name = format!("{name}.{suffix}");
            dest = files_dir.join(&dest_name);
            suffix += 1;
        }
        let info_path = info_dir.join(format!("{dest_name}.trashinfo"));
        let info_content = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            trashinfo_escape(&abs.to_string_lossy()),
            timestamp
        );
        if let Err(e) = fs::write(&info_path, info_content) {
            failed.push(json!({ "path": raw, "error": e.to_string() }));
            continue;
        }
        match move_path(&src, &dest) {
            Ok(()) => trashed.push(dest.to_string_lossy().into_owned()),
            Err(e) => {
                let _ = fs::remove_file(&info_path);
                failed.push(json!({ "path": raw, "error": e.to_string() }));
            }
        }
    }
    Ok(json!({ "ok": failed.is_empty(), "trashed": trashed, "failed": failed }))
}

/// Restores items previously returned by `trash_paths` (array of
/// `{ trashed, original }`). Returns `{ ok, restored, failed }`.
pub fn restore_from_trash(items: &serde_json::Value) -> Result<Value, BridgeError> {
    let info_dir = trash_root().join("info");
    let arr = items.as_array().cloned().unwrap_or_default();
    let mut restored: u64 = 0;
    let mut failed: Vec<Value> = Vec::new();
    for item in &arr {
        let trashed_str = item.get("trashed").and_then(|v| v.as_str()).unwrap_or("");
        let original_str = item.get("original").and_then(|v| v.as_str()).unwrap_or("");
        if trashed_str.is_empty() || original_str.is_empty() {
            continue;
        }
        let src = PathBuf::from(trashed_str);
        let dst = PathBuf::from(original_str);
        if let Some(parent) = dst.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                failed.push(json!({ "path": original_str, "error": e.to_string() }));
                continue;
            }
        }
        if dst.symlink_metadata().is_ok() {
            failed.push(json!({ "path": original_str, "error": "destination exists" }));
            continue;
        }
        match move_path(&src, &dst) {
            Ok(()) => {
                restored += 1;
                if let Some(name) = src.file_name().and_then(|s| s.to_str()) {
                    let _ = fs::remove_file(info_dir.join(format!("{name}.trashinfo")));
                }
            }
            Err(e) => failed.push(json!({ "path": original_str, "error": e.to_string() })),
        }
    }
    Ok(json!({ "ok": failed.is_empty(), "restored": restored, "failed": failed }))
}


#[cfg(test)]
mod finder_context_tests {
    use super::*;
    use std::fs;

    fn window(class: &str, title: &str, at: (f64, f64), size: (f64, f64), focus: i64) -> HyprWindow {
        HyprWindow {
            address: String::new(),
            class: class.to_string(),
            title: title.to_string(),
            at,
            size,
            focus_history_id: Some(focus),
            hidden: false,
            pid: None,
        }
    }

    #[test]
    fn a_folder_already_on_screen_is_found_by_its_window() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("shots");
        let other = home.path().join("other");
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&other).unwrap();
        let at = |class: &str, title: &str, focus: i64, pid: i64| HyprWindow {
            pid: Some(pid),
            address: format!("0x{pid}"),
            ..window(class, title, (0.0, 0.0), (10.0, 10.0), focus)
        };
        let windows = [
            at("folio", "shots", 4, 1),
            at("folio", "shots", 2, 2),
            at("folio", "other", 1, 3),
            at("foot", "shots", 0, 4),
        ];
        let cwd_of = |pid: i64| Some(if pid == 3 { other.clone() } else { folder.clone() });
        let find = |dir: &Path| {
            window_showing_folder(&windows, dir, Some(home.path()), cwd_of)
                .map(|w| w.address.clone())
        };
        assert_eq!(find(&folder).as_deref(), Some("0x2"));
        assert_eq!(find(&other).as_deref(), Some("0x3"));
        assert_eq!(find(home.path()), None);
    }

    #[test]
    fn empty_and_garbage_hyprctl_output_never_panics() {
        assert_eq!(parse_hyprctl_clients(""), None);
        assert_eq!(parse_hyprctl_clients("  \n"), None);
        assert_eq!(parse_hyprctl_clients("not json"), None);
        assert_eq!(parse_hyprctl_clients("{}"), None);
        assert_eq!(parse_hyprctl_clients("[]").map(|v| v.len()), Some(0));
        assert_eq!(parse_hyprctl_activewindow(""), None);
        assert_eq!(parse_hyprctl_activewindow("{}"), None);
        assert_eq!(parse_hyprctl_activewindow("garbage"), None);
        assert_eq!(parse_hyprctl_cursorpos(""), None);
        assert_eq!(parse_hyprctl_cursorpos("960"), None);
        assert_eq!(parse_hyprctl_cursorpos("a, b"), None);
    }

    #[test]
    fn parses_clients_cursor_and_activewindow_like_hyprland() {
        let clients = r#"[
            {"address":"0x1","mapped":true,"hidden":false,"at":[851,398],"size":[1024,680],
             "class":"folio","title":"Documents","pid":45696,"focusHistoryID":1},
            {"address":"0x2","mapped":true,"hidden":false,"at":[10,10],"size":[200,100],
             "class":"foot","title":"~/Projects","pid":1,"focusHistoryID":0},
            {"address":"0x3","mapped":false,"hidden":false,"at":[0,0],"size":[10,10],
             "class":"folio","title":"Downloads","pid":2,"focusHistoryID":2}
        ]"#;
        let windows = parse_hyprctl_clients(clients).expect("clients parse");
        assert_eq!(windows.len(), 2, "unmapped window must be skipped");
        assert_eq!(windows[0].class, "folio");
        assert_eq!(windows[0].title, "Documents");
        assert_eq!(windows[0].at, (851.0, 398.0));
        assert_eq!(windows[0].focus_history_id, Some(1));

        assert_eq!(parse_hyprctl_cursorpos("954, 339\n"), Some((954.0, 339.0)));
        assert_eq!(parse_hyprctl_cursorpos(" 1595,125 "), Some((1595.0, 125.0)));

        let active = parse_hyprctl_activewindow(
            r#"{"address":"0x9","mapped":true,"at":[0,0],"size":[100,100],"class":"folio","title":"Home","focusHistoryID":0}"#,
        )
        .expect("activewindow parse");
        assert_eq!(active.class, "folio");
        assert_eq!(active.title, "Home");
    }

    #[test]
    fn picks_window_under_cursor_then_focused_file_manager() {
        let folio = window("folio", "Documents", (851.0, 398.0), (1024.0, 680.0), 1);
        let focused_other = window("foot", "shell", (0.0, 0.0), (2560.0, 1600.0), 0);
        let windows = vec![folio.clone(), focused_other];
        // Cursor inside the folio window wins even though the terminal is focused.
        let picked = pick_file_manager_window(&windows, Some((954.0, 500.0))).expect("cursor pick");
        assert_eq!(picked.class, "folio");
        // Cursor on the desktop: the folio window is neither under the cursor
        // nor focused, so nothing is picked (caller falls back, as before).
        assert!(pick_file_manager_window(&windows, Some((5.0, 5.0))).is_none());
        assert!(pick_file_manager_window(&windows, None).is_none());
        // Focused file manager with no cursor hit.
        let focused_folio = vec![window("folio", "Downloads", (0.0, 0.0), (800.0, 600.0), 0)];
        assert_eq!(
            pick_file_manager_window(&focused_folio, Some((9999.0, 9999.0)))
                .expect("focus pick")
                .title,
            "Downloads"
        );
        // FLIP's own wheel window is never mistaken for a file manager.
        let wheel = vec![window("flip", "FLIP", (0.0, 0.0), (2560.0, 1600.0), 0)];
        assert!(pick_file_manager_window(&wheel, Some((10.0, 10.0))).is_none());
    }

    #[test]
    fn title_resolving_to_existing_directory_is_accepted() {
        let base = tempfile::tempdir().expect("tempdir");
        let home = base.path().join("home");
        let documents = home.join("Documents");
        fs::create_dir_all(&documents).expect("mkdir");
        assert_eq!(
            resolve_title_to_directory("Documents", Some(&home), &[], None),
            Some(documents.clone())
        );
        // Absolute-path titles (e.g. Nautilus) are taken verbatim when real.
        assert_eq!(
            resolve_title_to_directory(
                documents.to_str().expect("utf8"),
                Some(&home),
                &[],
                None
            ),
            Some(documents.clone())
        );
        // folio shows "Home" for the home folder (initialTitle evidence).
        assert_eq!(
            resolve_title_to_directory("Home", Some(&home), &[], None),
            Some(home.clone())
        );
        // A nested folder resolves through the known-folder ancestor chain.
        let project = home.join("Projects").join("inner");
        fs::create_dir_all(&project).expect("mkdir nested");
        assert_eq!(
            resolve_title_to_directory("inner", Some(&home), &[], Some(&home.join("Projects"))),
            Some(project)
        );
    }

    #[test]
    fn working_directory_is_the_folder_only_when_the_title_agrees() {
        let home = tempfile::tempdir().unwrap();
        let nested = home.path().join("a").join("deep");
        fs::create_dir_all(&nested).unwrap();
        let resolve = |cwd: &Path, title: &str| {
            folder_from_working_directory(cwd, title, Some(home.path()))
        };
        assert_eq!(resolve(&nested, "deep"), Some(nested.clone()));
        assert_eq!(resolve(home.path(), "Home"), Some(home.path().to_path_buf()));
        // A manager that never changes directory must not redirect new files.
        assert_eq!(resolve(home.path(), "deep"), None);
        assert_eq!(resolve(&nested, "Home"), None);
        assert_eq!(resolve(&nested, ""), None);
    }

    #[test]
    fn title_resolving_to_nothing_or_ambiguously_returns_none() {
        let base = tempfile::tempdir().expect("tempdir");
        let home = base.path().join("home");
        fs::create_dir_all(home.join("Documents")).expect("mkdir");
        // No such directory anywhere -> None (caller falls back).
        assert_eq!(resolve_title_to_directory("NoSuchFolder", Some(&home), &[], None), None);
        assert_eq!(resolve_title_to_directory("", Some(&home), &[], None), None);
        assert_eq!(resolve_title_to_directory("   ", Some(&home), &[], None), None);
        // Relative-path titles are never guessed at.
        assert_eq!(resolve_title_to_directory("Documents/Sub", Some(&home), &[], None), None);
        // An absolute path that is not an existing directory -> None.
        assert_eq!(
            resolve_title_to_directory("/definitely/not/a/real/dir-flip-test", Some(&home), &[], None),
            None
        );
        // Two existing directories with the same name -> ambiguous -> None.
        let other_root = base.path().join("other");
        fs::create_dir_all(other_root.join("Documents")).expect("mkdir other");
        assert_eq!(
            resolve_title_to_directory("Documents", Some(&home), &[other_root], None),
            None
        );
    }

    #[test]
    fn parses_user_dirs_bookmarks_and_file_uris() {
        let base = tempfile::tempdir().expect("tempdir");
        let home = base.path().join("home");
        fs::create_dir_all(home.join("Documents")).expect("mkdir");
        fs::create_dir_all(home.join("Downloads")).expect("mkdir");
        let conf = "# comment\nXDG_DOCUMENTS_DIR=\"$HOME/Documents\"\nXDG_DOWNLOAD_DIR=\"${HOME}/Downloads\"\nXDG_PICTURES_DIR=\"$HOME/Pictures\"\nNOT_A_DIR=\"$HOME/Documents\"\n";
        assert_eq!(
            parse_user_dirs_conf(conf, &home),
            vec![home.join("Documents"), home.join("Downloads")]
        );

        let folio = r#"[{"label":"Downloads","uri":"file:///tmp/flip-test/Downloads"},{"label":"x","uri":"https://example.com/x"}]"#;
        assert_eq!(
            parse_folio_bookmarks_json(folio),
            vec![PathBuf::from("/tmp/flip-test/Downloads")]
        );
        assert!(parse_folio_bookmarks_json("garbage").is_empty());
        assert!(parse_folio_bookmarks_json("[]").is_empty());

        let gtk = "file:///home/tester/My%20Docs Notes\nfile:///home/tester/Downloads Downloads\n";
        assert_eq!(
            parse_gtk_bookmarks(gtk),
            vec![
                PathBuf::from("/home/tester/My Docs"),
                PathBuf::from("/home/tester/Downloads"),
            ]
        );
        assert_eq!(
            file_uri_to_path("file://localhost/home/tester/Documents"),
            Some(PathBuf::from("/home/tester/Documents"))
        );
        assert_eq!(file_uri_to_path("https://example.com/x"), None);
    }

    #[test]
    fn file_manager_class_detection_covers_known_managers() {
        for class in ["folio", "Folio", "org.gnome.Nautilus", "nautilus", "dolphin", "org.kde.dolphin", "thunar", "nemo"] {
            assert!(is_file_manager_class(class), "{class} must be a file manager");
        }
        for class in ["", "flip", "FLIP", "foot", "firefox", "com.nousresearch.hermes"] {
            assert!(!is_file_manager_class(class), "{class} must not be a file manager");
        }
    }
}
