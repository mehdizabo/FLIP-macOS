//! Cross-distro Linux session/compositor detection + Hyprland-only runtime hints.
//!
//! This module exists only on Linux (`#[cfg(target_os = "linux")]` in `host/mod.rs`), so
//! macOS behaviour is byte-equivalent: nothing here is compiled there.
//!
//! Terminology: Wayland is a display protocol, not a desktop. A Wayland session can be run
//! by Hyprland (wlroots-based tiling compositor), Sway/wlroots-family compositors,
//! GNOME/Mutter, KDE/KWin, or something generic. X11-Xorg sessions are separate again.
//! No single environment variable tells the whole story (`XDG_CURRENT_DESKTOP` may be
//! empty or unexpected), so detection combines session-type, socket and desktop hints in
//! a documented precedence order (see [`classify_from_env`]).
//!
//! Only Hyprland gets runtime window-rule hints, and only best-effort: the rules below
//! replicate, at runtime and without writing any user config file, the effect of the
//! equivalent `hl.window_rule` entries a user would put in their Hyprland Lua config
//! (float / no blur / full opacity, pinned wheel). On every other session this module is
//! a no-op and the pre-existing Tauri window flags do all the work.
//!
//! Verified on this machine against Hyprland 0.57.2: `hyprctl eval '<lua>'` accepts the
//! single-table form used below (`hl.window_rule({ name = ..., match = {...}, ... })`,
//! returning `ok`), while `hyprctl setprop` answers `unknown request` for every property
//! name tried, so no `setprop` fallback is attempted (we do not invent property names).

use crate::core::logging::log_event;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tauri::WebviewWindow;

/// Which display-server protocol the session is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxSessionKind {
    X11,
    Wayland,
    Unknown,
}

/// Which compositor / desktop shell, when it can be identified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxCompositor {
    X11,
    Hyprland,
    SwayOrWlroots,
    GnomeMutter,
    KdeKwin,
    WaylandGeneric,
    Unknown,
}

/// Snapshot of the Linux session signals FLIP adapts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxSessionInfo {
    pub kind: LinuxSessionKind,
    pub compositor: LinuxCompositor,
    pub current_desktop: Option<String>,
    pub desktop_session: Option<String>,
    pub wayland_display: Option<String>,
    pub hyprland_signature: Option<String>,
    pub sway_socket: Option<String>,
}

impl LinuxSessionInfo {
    pub fn is_hyprland(&self) -> bool {
        self.compositor == LinuxCompositor::Hyprland
    }

    pub fn is_wayland(&self) -> bool {
        self.kind == LinuxSessionKind::Wayland
    }

    pub fn is_x11(&self) -> bool {
        self.kind == LinuxSessionKind::X11
    }
}

fn kind_name(kind: LinuxSessionKind) -> &'static str {
    match kind {
        LinuxSessionKind::X11 => "x11",
        LinuxSessionKind::Wayland => "wayland",
        LinuxSessionKind::Unknown => "unknown",
    }
}

fn compositor_name(compositor: LinuxCompositor) -> &'static str {
    match compositor {
        LinuxCompositor::X11 => "x11",
        LinuxCompositor::Hyprland => "hyprland",
        LinuxCompositor::SwayOrWlroots => "sway-or-wlroots",
        LinuxCompositor::GnomeMutter => "gnome-mutter",
        LinuxCompositor::KdeKwin => "kde-kwin",
        LinuxCompositor::WaylandGeneric => "wayland-generic",
        LinuxCompositor::Unknown => "unknown",
    }
}

/// Pure classification of a session from an environment lookup.
///
/// `get` returns the (possibly untrimmed) value of an environment variable, or `None`.
/// This function never touches the real process environment, the filesystem, or any
/// subprocess, which keeps it unit-testable. [`detect_linux_session`] is the thin
/// real-environment wrapper (plus an optional `hyprctl version` probe).
///
/// Kind precedence (first match wins):
/// 1. `XDG_SESSION_TYPE` == `x11` (case-insensitive) → X11, even if `DISPLAY` is set.
/// 2. Any Wayland marker — `WAYLAND_DISPLAY`, `HYPRLAND_INSTANCE_SIGNATURE` or
///    `SWAYSOCK` present, or `XDG_SESSION_TYPE` == `wayland` → Wayland.
/// 3. `DISPLAY` present → X11 (fallback for sessions that export neither signal).
/// 4. Otherwise → Unknown.
///
/// Compositor precedence (first match wins): Hyprland (signature present, or a desktop
/// string containing "hyprland") → Sway/wlroots family (`SWAYSOCK`, or a desktop string
/// containing sway/labwc/wayfire/riverwl/niri) → GNOME/Mutter (desktop string containing
/// "gnome", or `GNOME_SHELL_SESSION_MODE` present) → KDE/KWin (`KDE_FULL_SESSION` /
/// `KDE_SESSION_VERSION` present, or a desktop string containing "kde"/"plasma") →
/// X11 when the kind is X11 → WaylandGeneric when the kind is Wayland → Unknown.
pub fn classify_from_env<F: Fn(&str) -> Option<String>>(get: F) -> LinuxSessionInfo {
    classify_inner(get, false, None)
}

/// Pure variant of [`classify_from_env`] with an injectable socket-derived
/// Hyprland signature (see [`hyprland_instance_signature`]).
///
/// A process launched from a Hyprland keybind may not inherit
/// `HYPRLAND_INSTANCE_SIGNATURE`, yet `hyprctl` still works through the
/// signature derived from `$XDG_RUNTIME_DIR/hypr/*/.socket.sock`. When such a
/// derived signature is supplied it is treated exactly like the environment
/// one for kind/compositor classification (an env signature still wins when
/// both are present). This stays pure and filesystem-free: callers inject the
/// derived value, and [`classify_from_env`] remains the no-derived-signature
/// variant. Only [`detect_linux_session`] injects a real derived signature.
pub fn classify_from_env_with_derived_signature<F: Fn(&str) -> Option<String>>(
    get: F,
    derived_hyprland_signature: Option<String>,
) -> LinuxSessionInfo {
    classify_inner(get, false, derived_hyprland_signature)
}

fn classify_inner<F: Fn(&str) -> Option<String>>(
    get: F,
    allow_hyprctl_probe: bool,
    derived_hyprland_signature: Option<String>,
) -> LinuxSessionInfo {
    // Empty/whitespace-only values count as absent: logind and some DMs export them.
    let present = |key: &str| {
        get(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };

    let session_type = present("XDG_SESSION_TYPE").map(|v| v.to_ascii_lowercase());
    let wayland_display = present("WAYLAND_DISPLAY");
    // Effective signature: the env var wins; otherwise the injected
    // socket-derived signature (real sessions only, see
    // `classify_from_env_with_derived_signature`) counts as present so a
    // bind-launched process without the env var still classifies as Hyprland.
    let hyprland_signature = present("HYPRLAND_INSTANCE_SIGNATURE").or_else(|| {
        derived_hyprland_signature
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    });
    let sway_socket = present("SWAYSOCK");
    let display = present("DISPLAY");

    let current_desktop = present("XDG_CURRENT_DESKTOP");
    let desktop_session =
        present("DESKTOP_SESSION").or_else(|| present("XDG_SESSION_DESKTOP"));

    let kind = if session_type.as_deref() == Some("x11") {
        LinuxSessionKind::X11
    } else if wayland_display.is_some()
        || hyprland_signature.is_some()
        || sway_socket.is_some()
        || session_type.as_deref() == Some("wayland")
    {
        LinuxSessionKind::Wayland
    } else if display.is_some() {
        LinuxSessionKind::X11
    } else {
        LinuxSessionKind::Unknown
    };

    // Desktop hints may arrive colon-separated (e.g. "ubuntu:GNOME"); substring-match
    // on the lowercased concatenation of every desktop-ish variable we have.
    let desktop_hints = [
        current_desktop.as_deref().unwrap_or(""),
        present("DESKTOP_SESSION").as_deref().unwrap_or(""),
        present("XDG_SESSION_DESKTOP").as_deref().unwrap_or(""),
    ]
    .join(" ")
    .to_ascii_lowercase();
    let desktop_contains = |needle: &str| desktop_hints.contains(needle);

    let compositor = if hyprland_signature.is_some() || desktop_contains("hyprland") {
        LinuxCompositor::Hyprland
    } else if sway_socket.is_some()
        || desktop_contains("sway")
        || desktop_contains("labwc")
        || desktop_contains("wayfire")
        || desktop_contains("river")
        || desktop_contains("niri")
        || desktop_contains("wlroots")
    {
        LinuxCompositor::SwayOrWlroots
    } else if desktop_contains("gnome") || present("GNOME_SHELL_SESSION_MODE").is_some() {
        LinuxCompositor::GnomeMutter
    } else if present("KDE_FULL_SESSION").is_some()
        || present("KDE_SESSION_VERSION").is_some()
        || desktop_contains("kde")
        || desktop_contains("plasma")
    {
        LinuxCompositor::KdeKwin
    } else if allow_hyprctl_probe
        && kind == LinuxSessionKind::Wayland
        && hyprctl_version_ok()
    {
        // Last resort for a Wayland session whose environment forgot every hint:
        // ask the compositor socket. Strictly best-effort and time-boxed.
        LinuxCompositor::Hyprland
    } else {
        match kind {
            LinuxSessionKind::X11 => LinuxCompositor::X11,
            LinuxSessionKind::Wayland => LinuxCompositor::WaylandGeneric,
            LinuxSessionKind::Unknown => LinuxCompositor::Unknown,
        }
    };

    LinuxSessionInfo {
        kind,
        compositor,
        current_desktop,
        desktop_session,
        wayland_display,
        hyprland_signature,
        sway_socket,
    }
}

/// Pure choice of the Hyprland instance signature from injected candidates.
///
/// Each candidate is `(name, usable_socket, mtime)` where `name` is the instance
/// directory name (a signature), `usable_socket` means the directory actually
/// contains `.socket.sock`, and `mtime` is that socket file's modification time
/// (`SystemTime::UNIX_EPOCH` when unknown/unreadable). Only candidates with a
/// socket are considered; when several qualify the one with the newest mtime
/// wins. `None` when no candidate qualifies.
pub fn hyprland_signature_candidates_choice(
    mut candidates: Vec<(String, bool, std::time::SystemTime)>,
) -> Option<String> {
    candidates.retain(|(_, socket_ok, _)| *socket_ok);
    candidates.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    candidates.pop().map(|(name, _, _)| name)
}

fn hypr_socket_base<F: Fn(&str) -> Option<String>>(get: F) -> PathBuf {
    if let Some(runtime) = get("XDG_RUNTIME_DIR").filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(runtime).join("hypr");
    }
    PathBuf::from(format!("/run/user/{}/hypr", unsafe { libc::geteuid() }))
}

static DERIVED_SIGNATURE_CACHE: OnceLock<Option<String>> = OnceLock::new();

/// Pure scan of a Hyprland socket base directory: returns the signature of the
/// instance with the newest live socket, or `None` when the directory is
/// missing or holds no `.socket.sock`. Tolerates unreadable entries.
fn derived_signature_from_base(base: &Path) -> Option<String> {
    let mut candidates: Vec<(String, bool, std::time::SystemTime)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(base) {
        for entry in entries.flatten() {
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) => continue,
            };
            let socket = entry.path().join(".socket.sock");
            let (socket_ok, mtime) = match std::fs::metadata(&socket) {
                Ok(meta) => (true, meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH)),
                Err(_) => (false, std::time::SystemTime::UNIX_EPOCH),
            };
            candidates.push((name, socket_ok, mtime));
        }
    }
    hyprland_signature_candidates_choice(candidates)
}

/// Scans `$XDG_RUNTIME_DIR/hypr/` (or `/run/user/<uid>/hypr` when unset) and derives
/// the running Hyprland instance signature from the live compositor socket directories.
fn derived_hyprland_signature<F: Fn(&str) -> Option<String>>(get: F) -> Option<String> {
    derived_signature_from_base(&hypr_socket_base(get))
}

/// Signature derived from the live compositor socket directory, ignoring
/// `HYPRLAND_INSTANCE_SIGNATURE` entirely. Cached for the process lifetime.
fn socket_derived_hyprland_signature() -> Option<String> {
    DERIVED_SIGNATURE_CACHE
        .get_or_init(|| derived_hyprland_signature(|key| std::env::var(key).ok()))
        .clone()
}

/// Returns the Hyprland instance signature usable by `hyprctl`: the environment
/// variable when present (non-empty), otherwise the signature derived from the
/// compositor socket directory. The derived value is cached for the process
/// lifetime; `None` outside Hyprland.
pub fn hyprland_instance_signature() -> Option<String> {
    if let Some(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        return Some(sig);
    }
    socket_derived_hyprland_signature()
}

/// Returns true when a Hyprland signature is available from the environment or
/// the socket directory, i.e. when the Hyprland `hyprctl` path should be tried.
pub fn hyprland_signature_available() -> bool {
    hyprland_instance_signature().is_some()
}

/// Sets `HYPRLAND_INSTANCE_SIGNATURE` on a `hyprctl` command when the current
/// process does not already carry it, using the signature derived from the
/// socket directory. Never overrides an existing environment variable.
pub fn apply_hyprland_signature_env(command: &mut Command) {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return;
    }
    if let Some(sig) = hyprland_instance_signature() {
        command.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
    }
}

/// Pure variant of [`apply_hyprland_signature_env`] for tests: given the env
/// signature (if any) and the derived signature (if any), returns the value to
/// set on the child command, or `None` to leave the environment untouched.
/// An existing env var always wins (never overridden); when it is absent the
/// derived signature is used.
pub fn hyprland_signature_env_choice(
    env_signature: Option<&str>,
    derived_signature: Option<&str>,
) -> Option<String> {
    if env_signature.is_some() {
        return None;
    }
    derived_signature.map(str::to_owned)
}

static SESSION_CACHE: OnceLock<LinuxSessionInfo> = OnceLock::new();

/// Detects the current Linux session once (cached) and logs the outcome a single time.
pub fn detect_linux_session() -> LinuxSessionInfo {
    SESSION_CACHE
        .get_or_init(|| {
            // A bind-launched process may lack `HYPRLAND_INSTANCE_SIGNATURE`;
            // inject the socket-derived signature so classification (and thus
            // the Hyprland runtime hints) still fires. The env var wins inside
            // `classify_inner`, so the derived value is only consulted when absent.
            let info = classify_inner(
                |key| std::env::var(key).ok(),
                true,
                socket_derived_hyprland_signature(),
            );
            log_event(
                "linux.session.detected",
                Some(json!({
                    "kind": kind_name(info.kind),
                    "compositor": compositor_name(info.compositor),
                    "currentDesktop": info.current_desktop,
                    "desktopSession": info.desktop_session,
                    "hasWaylandDisplay": info.wayland_display.is_some(),
                    "hasHyprlandSignature": info.hyprland_signature.is_some(),
                    "hasSwaySocket": info.sway_socket.is_some(),
                })),
            );
            info
        })
        .clone()
}

/// Runs `hyprctl` with an argument array (never through a shell), bounded by `timeout`.
/// Stdio is discarded; the child is killed when the deadline passes. Returns whether
/// the command exited successfully before the deadline.
fn run_hyprctl(args: &[&str], timeout: Duration) -> bool {
    let mut command = Command::new("hyprctl");
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    apply_hyprland_signature_env(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return false, // hyprctl not installed / not spawnable: silent no-op.
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return false,
        }
    }
}

fn hyprctl_version_ok() -> bool {
    run_hyprctl(&["version"], Duration::from_millis(500))
}

/// Hyprland 0.57 Lua window rules for every FLIP toplevel (all share `class = "flip"`):
/// float + no compositor blur + forced full opacity; the wheel (`title = "FLIP"`) is
/// additionally pinned to every workspace with border and shadow off; standard windows
/// are centered. Titles match `tauri.conf.json`. Named rules make re-application
/// idempotent in the compositor.
///
/// Verified live on Hyprland 0.57.2 + Omarchy: rules registered after the wheel
/// has mapped (via `hyprctl eval`) flip `no_shadow` to true and drop the visible
/// rectangular compositor shadow at once, whereas a rule first seen at map time
/// can leave `no_shadow=false` and a soft square halo. [`hyprland_apply_window_rules`]
/// therefore re-registers the wheel rule on every show (see
/// [`hyprland_reassert_wheel_rules`]), not only once per process.
const HYPR_WINDOW_RULES_LUA: &str = concat!(
    "hl.window_rule({name=\"flip-runtime-class\", match={class=\"^flip$\"}, float=true, no_blur=true, opacity=\"1.0 override 1.0 override\"})\n",
    "hl.window_rule({name=\"flip-runtime-wheel\", match={class=\"^flip$\", title=\"^FLIP$\"}, float=true, pin=true, no_blur=true, border_size=0, no_shadow=true})\n",
    "hl.window_rule({name=\"flip-runtime-onboarding\", match={class=\"^flip$\", title=\"^Welcome to FLIP$\"}, float=true, center=true, size={620,480}, no_blur=true})\n",
    "hl.window_rule({name=\"flip-runtime-settings\", match={class=\"^flip$\", title=\"^FLIP Settings$\"}, float=true, center=true, no_blur=true})\n",
    "hl.window_rule({name=\"flip-runtime-batch\", match={class=\"^flip$\", title=\"^FLIP — Batch Converter$\"}, float=true, center=true, no_blur=true})",
);

/// Wheel-only re-assertion payload, re-registered after every wheel show/map.
///
/// Same core rule as the wheel line of [`HYPR_WINDOW_RULES_LUA`] (`border_size=0`,
/// `no_shadow=true`), kept as a standalone constant so the post-map re-apply in
/// [`hyprland_reassert_wheel_rules`] stays a single short `hyprctl eval` instead of
/// re-sending the full rule set on every show.
const HYPR_WHEEL_REASSERT_LUA: &str =
    "hl.window_rule({name=\"flip-runtime-wheel\", match={class=\"^flip$\", title=\"^FLIP$\"}, float=true, pin=true, no_blur=true, border_size=0, no_shadow=true})";

/// Omarchy hyprbars titlebar suppression for the wheel only.
///
/// Omarchy's `/usr/share/omarchy/default/hypr/workspace-modes.lua` loads the
/// `hyprbars` plugin (`/usr/lib/omarchy-hyprland-titlebars/titlebars.so`, 30px,
/// `bar_part_of_window=true`) and tags every window `omarchy-titlebar`, so the
/// floating FLIP wheel (`class=flip`, `title=FLIP`) gets a compositor-drawn
/// 30px titlebar immediately above the 440x440 client area — the dark strip
/// with minimize/maximize/tile/close glyphs seen in captures. The plugin's own
/// documented opt-out is the `hyprbars:no_bar` window-rule field (Omarchy uses
/// it for self-framed apps, pip windows and the Hermes HUD).
///
/// This MUST stay in its own `hyprctl eval`: on a Hyprland without the hyprbars
/// plugin loaded, `hl.window_rule` rejects the unknown field and — verified
/// live — aborts the whole eval script (`unknown field`, exit 7), which would
/// also discard core rules sent in the same payload. Sending it separately
/// means a plugin-less compositor simply ignores this best-effort call while
/// the core payload above still applies. No user config file is written.
const HYPR_WHEEL_NOBAR_LUA: &str =
    "hl.window_rule({name=\"flip-runtime-wheel-nobar\", match={class=\"^flip$\", title=\"^FLIP$\"}, [\"hyprbars:no_bar\"]=true})";

/// Removes the Omarchy tags from the wheel (dispatcher form, verified live on
/// Hyprland 0.57.2: `hl.dsp.window.tag({window="address:"..addr, tag="-<name>"})`
/// strips the tag immediately; the object-method form `w:remove_tag(..)` is a
/// silent no-op there). Best-effort companion to the rule payloads above; same
/// separate-eval, swallow-everything discipline. Omarchy re-applies its
/// `+omarchy-titlebar` rule on config reload, hence the nobar rule above is the
/// durable bar suppression and this is only belt-and-braces.
const HYPR_WHEEL_UNTAG_LUA: &str =
    "local function flip_wheel_untag() for _, w in ipairs(hl.get_windows()) do \
     if (w.class or \"\") == \"flip\" and (w.title or \"\") == \"FLIP\" then \
     hl.dispatch(hl.dsp.window.tag({ window = \"address:\" .. w.address, tag = \"-omarchy-floating-workspace\" })) \
     hl.dispatch(hl.dsp.window.tag({ window = \"address:\" .. w.address, tag = \"-omarchy-titlebar\" })) \
     break end end end flip_wheel_untag()";

static HYPR_RULES_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// Registers the FLIP window rules with the running Hyprland compositor, at runtime,
/// without writing any user config file. No-op (immediately) outside Hyprland, and
/// no-op after the first attempt in this process — except the wheel rules, which are
/// re-asserted on every call (see below). Best-effort: every failure mode (missing
/// `hyprctl`, slow socket, compositor error) is swallowed. The whole call, including
/// the detection probe that may precede it, stays well under 2 seconds.
pub fn hyprland_apply_window_rules() {
    if HYPR_RULES_ATTEMPTED.swap(true, Ordering::SeqCst) {
        // The full rule set is registered once per process, but the wheel's
        // border/shadow suppression must also land *after* the wheel maps:
        // verified live that a rule first seen at map time can leave
        // `no_shadow=false` (soft square halo), while re-registering the same
        // named rule after map flips it to true immediately. Re-asserting is
        // idempotent (named rule) and cheap (one short eval).
        hyprland_reassert_wheel_rules();
        return;
    }
    if !detect_linux_session().is_hyprland() {
        return;
    }
    let ok = run_hyprctl(&["eval", HYPR_WINDOW_RULES_LUA], Duration::from_millis(1200));
    log_event(
        "linux.hyprland.rules_applied",
        Some(json!({ "ok": ok })),
    );
    // Omarchy hyprbars: suppress the compositor titlebar on the wheel. Sent as
    // its own eval on purpose — without the hyprbars plugin loaded the field is
    // unknown and aborts the whole script (verified live, exit 7), so it must
    // never share a payload with the core rules above. Failure here is harmless
    // (plugin-less Hyprland already has no bar to suppress).
    let nobar_ok = run_hyprctl(&["eval", HYPR_WHEEL_NOBAR_LUA], Duration::from_millis(800));
    log_event(
        "linux.hyprland.wheel_nobar_applied",
        Some(json!({ "ok": nobar_ok })),
    );
    // Post-map re-assertion (see the `HYPR_RULES_ATTEMPTED` branch above): covers
    // the case where this first registration raced the wheel's own map.
    hyprland_reassert_wheel_rules();
}

/// Re-asserts the wheel's border/shadow suppression (and, best-effort, the
/// hyprbars opt-out + Omarchy tag removal) after the wheel has been shown/mapped.
/// Idempotent and Hyprland-only; no-op outside Hyprland. Never panics.
///
/// Split into separate short evals so a plugin-less compositor (unknown
/// `hyprbars:no_bar` field aborts its whole eval script) cannot veto the core
/// shadow/border rule, and each call stays well under its timeout.
pub fn hyprland_reassert_wheel_rules() {
    if !detect_linux_session().is_hyprland() {
        return;
    }
    let ok = run_hyprctl(&["eval", HYPR_WHEEL_REASSERT_LUA], Duration::from_millis(800));
    let nobar_ok = run_hyprctl(&["eval", HYPR_WHEEL_NOBAR_LUA], Duration::from_millis(600));
    let untag_ok = run_hyprctl(&["eval", HYPR_WHEEL_UNTAG_LUA], Duration::from_millis(600));
    log_event(
        "linux.hyprland.wheel_rules_reasserted",
        Some(json!({ "ok": ok, "nobarOk": nobar_ok, "untagOk": untag_ok })),
    );
}

/// Hyprland-only: move the FLIP wheel (`class = "flip"`, `title = "FLIP"`) to absolute
/// layout coordinates `(x, y)` via the compositor dispatcher.
///
/// Tauri `set_position` (xdg_toplevel) is ignored by Hyprland 0.57.2 for floating
/// windows already mapped/centered by window rules, so the wheel needs a real
/// dispatcher move. Lua payload shape follows the Omarchy defaults: an absolute
/// (`relative = false`) `hl.dsp.window.move` targeting `window = "address:" .. addr`
/// (`/usr/share/omarchy/default/hypr/workspace-modes.lua:156-161` shows the
/// absolute `{x, y, relative = false, window = ...}` form, and
/// `/usr/share/omarchy/default/hypr/monitor-workspaces.lua:470` shows the
/// `window = "address:" .. address` selector).
///
/// The combined string selector `class:...,title:...` was verified NOT to work on
/// Hyprland 0.57.2 (`hyprctl eval` returns `ok` but the window does not move), so
/// the payload iterates `hl.get_windows()` in Lua, matches `class`/`title` exactly
/// in Lua, and dispatches the move by address. Coordinates are caller-supplied
/// integers already clamped to the target monitor in `present_wheel_at`.
///
/// No-op immediately outside Hyprland. Best-effort: no panic, no retry loop.
pub fn hyprland_move_wheel_to(x: i32, y: i32) {
    if !detect_linux_session().is_hyprland() {
        return;
    }
    let lua = hyprland_move_wheel_lua(x, y);
    let _ = run_hyprctl(&["eval", &lua], Duration::from_millis(1200));
}

/// Pure Lua payload for [`hyprland_move_wheel_to`] (no Hyprland needed to test):
/// moves the first window whose `class` is `flip` and `title` is `FLIP` to the
/// absolute layout position `(x, y)` via `hl.dsp.window.move` by address.
pub fn hyprland_move_wheel_lua(x: i32, y: i32) -> String {
    format!(
        "local function flip_wheel_move() for _, w in ipairs(hl.get_windows()) do \
         if (w.class or \"\") == \"flip\" and (w.title or \"\") == \"FLIP\" then \
         hl.dispatch(hl.dsp.window.move({{ x = {x}, y = {y}, relative = false, \
         window = \"address:\" .. w.address }})) break end end end flip_wheel_move()"
    )
}

/// Per-window runtime hints, called after a FLIP window is shown.
///
/// Hyprland only: ensures the compositor rules are registered (cheap and idempotent
/// after the first call; the wheel rules are re-asserted on *every* call so they land
/// after map — see [`hyprland_reassert_wheel_rules`]) and re-asserts always-on-top
/// for the wheel (the existing overlay configuration already sets it; re-asserting
/// is harmless). GNOME/KDE/Sway/wlroots/generic Wayland and X11 intentionally get
/// nothing extra — no compositor-specific commands are issued there.
pub fn apply_runtime_window_hints(win: &WebviewWindow, label: &str) {
    if !detect_linux_session().is_hyprland() {
        return;
    }
    hyprland_apply_window_rules();
    if label == "wheel" {
        let _ = win.set_always_on_top(true);
        // Re-pin the undecorated surface software-side too (already the
        // `tauri.linux.conf.json` defaults, re-asserted here in case a
        // compositor round-trip restored decorations/shadow).
        let _ = win.set_decorations(false);
        let _ = win.set_shadow(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn hyprland_detected_from_instance_signature() {
        let info = classify_from_env(env_of(&[
            ("HYPRLAND_INSTANCE_SIGNATURE", "abc123_1797803552_1520147541"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ]));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::Hyprland);
        assert!(info.is_hyprland());
        assert!(info.is_wayland());
        assert!(!info.is_x11());
    }

    #[test]
    fn hyprland_signature_alone_implies_wayland_session() {
        let info = classify_from_env(env_of(&[("HYPRLAND_INSTANCE_SIGNATURE", "sig")]));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::Hyprland);
    }

    #[test]
    fn hyprland_detected_from_desktop_string_without_signature() {
        let info = classify_from_env(env_of(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_CURRENT_DESKTOP", "Hyprland"),
        ]));
        assert_eq!(info.compositor, LinuxCompositor::Hyprland);
    }

    #[test]
    fn generic_wayland_from_wayland_display_only() {
        let info = classify_from_env(env_of(&[("WAYLAND_DISPLAY", "wayland-1")]));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::WaylandGeneric);
        assert!(info.is_wayland());
        assert!(!info.is_hyprland());
    }

    #[test]
    fn xdg_session_type_wayland_without_display_is_wayland() {
        let info = classify_from_env(env_of(&[("XDG_SESSION_TYPE", "wayland")]));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::WaylandGeneric);
    }

    #[test]
    fn x11_from_explicit_session_type_even_with_display_set() {
        let info = classify_from_env(env_of(&[
            ("XDG_SESSION_TYPE", "x11"),
            ("DISPLAY", ":0"),
        ]));
        assert_eq!(info.kind, LinuxSessionKind::X11);
        assert_eq!(info.compositor, LinuxCompositor::X11);
        assert!(info.is_x11());
        assert!(!info.is_wayland());
    }

    #[test]
    fn explicit_x11_session_type_wins_over_wayland_display() {
        // Contradictory environment: the explicit session type is authoritative.
        let info = classify_from_env(env_of(&[
            ("XDG_SESSION_TYPE", "x11"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ":0"),
        ]));
        assert_eq!(info.kind, LinuxSessionKind::X11);
    }

    #[test]
    fn x11_fallback_from_display_only() {
        let info = classify_from_env(env_of(&[("DISPLAY", ":0")]));
        assert_eq!(info.kind, LinuxSessionKind::X11);
        assert_eq!(info.compositor, LinuxCompositor::X11);
    }

    #[test]
    fn empty_env_values_are_treated_as_absent() {
        let info = classify_from_env(env_of(&[
            ("WAYLAND_DISPLAY", "  "),
            ("DISPLAY", ":0"),
        ]));
        assert_eq!(info.kind, LinuxSessionKind::X11);
    }

    #[test]
    fn gnome_detected_from_desktop_string_on_wayland() {
        let info = classify_from_env(env_of(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_CURRENT_DESKTOP", "GNOME"),
        ]));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::GnomeMutter);
    }

    #[test]
    fn gnome_detected_from_session_desktop_variable() {
        let info = classify_from_env(env_of(&[
            ("XDG_SESSION_TYPE", "wayland"),
            ("XDG_SESSION_DESKTOP", "gnome"),
        ]));
        assert_eq!(info.compositor, LinuxCompositor::GnomeMutter);
    }

    #[test]
    fn kde_detected_from_full_session_marker() {
        let info = classify_from_env(env_of(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("KDE_FULL_SESSION", "true"),
        ]));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::KdeKwin);
    }

    #[test]
    fn kde_detected_from_desktop_string() {
        let info = classify_from_env(env_of(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DESKTOP_SESSION", "plasma"),
        ]));
        assert_eq!(info.compositor, LinuxCompositor::KdeKwin);
    }

    #[test]
    fn sway_socket_implies_wayland_sway_family() {
        let info = classify_from_env(env_of(&[(
            "SWAYSOCK",
            "/run/user/1000/sway-ipc.1000.1234.sock",
        )]));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::SwayOrWlroots);
    }

    #[test]
    fn wlroots_family_detected_from_desktop_string() {
        let info = classify_from_env(env_of(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_CURRENT_DESKTOP", "labwc"),
        ]));
        assert_eq!(info.compositor, LinuxCompositor::SwayOrWlroots);
    }

    #[test]
    fn unknown_when_no_signals_present() {
        let info = classify_from_env(env_of(&[]));
        assert_eq!(info.kind, LinuxSessionKind::Unknown);
        assert_eq!(info.compositor, LinuxCompositor::Unknown);
        assert!(!info.is_hyprland());
        assert!(!info.is_wayland());
        assert!(!info.is_x11());
    }

    #[test]
    fn hyprland_detected_from_derived_signature_without_env() {
        // Bind-launched process: no `HYPRLAND_INSTANCE_SIGNATURE` in the
        // environment, but the socket-derived signature is available.
        let info = classify_from_env_with_derived_signature(
            env_of(&[("WAYLAND_DISPLAY", "wayland-1")]),
            Some("derived-sig".to_owned()),
        );
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::Hyprland);
        assert!(info.is_hyprland());
        assert_eq!(info.hyprland_signature.as_deref(), Some("derived-sig"));
    }

    #[test]
    fn derived_signature_alone_implies_wayland_hyprland() {
        let info =
            classify_from_env_with_derived_signature(env_of(&[]), Some("derived-sig".to_owned()));
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::Hyprland);
    }

    #[test]
    fn no_signature_anywhere_is_not_hyprland() {
        // Absence totale: neither the env var nor a derived signature.
        let info = classify_from_env_with_derived_signature(
            env_of(&[("WAYLAND_DISPLAY", "wayland-1")]),
            None,
        );
        assert_eq!(info.kind, LinuxSessionKind::Wayland);
        assert_eq!(info.compositor, LinuxCompositor::WaylandGeneric);
        assert!(!info.is_hyprland());
        assert_eq!(info.hyprland_signature, None);

        let info = classify_from_env_with_derived_signature(env_of(&[]), None);
        assert_eq!(info.kind, LinuxSessionKind::Unknown);
        assert_eq!(info.compositor, LinuxCompositor::Unknown);
        assert!(!info.is_hyprland());
    }

    #[test]
    fn env_signature_wins_over_derived_signature() {
        let info = classify_from_env_with_derived_signature(
            env_of(&[
                ("HYPRLAND_INSTANCE_SIGNATURE", "env-sig"),
                ("WAYLAND_DISPLAY", "wayland-1"),
            ]),
            Some("derived-sig".to_owned()),
        );
        assert_eq!(info.compositor, LinuxCompositor::Hyprland);
        assert_eq!(info.hyprland_signature.as_deref(), Some("env-sig"));
    }

    #[test]
    fn blank_derived_signature_is_treated_as_absent() {
        let info = classify_from_env_with_derived_signature(
            env_of(&[("WAYLAND_DISPLAY", "wayland-1")]),
            Some("   ".to_owned()),
        );
        assert_eq!(info.compositor, LinuxCompositor::WaylandGeneric);
    }

    #[test]
    fn hyprland_lua_payload_targets_all_flip_windows() {
        // Guard the runtime payload against accidental edits: every FLIP toplevel
        // (shared class "flip") must float without compositor blur; the wheel must
        // be pinned; standard windows centered; opacity forced for the base rule.
        for needle in [
            "hl.window_rule({name=\"flip-runtime-class\"",
            "match={class=\"^flip$\"}",
            "float=true",
            "no_blur=true",
            "opacity=\"1.0 override 1.0 override\"",
            "title=\"^FLIP$\"",
            "pin=true",
            "border_size=0",
            "no_shadow=true",
            "title=\"^Welcome to FLIP$\"",
            "size={620,480}",
            "title=\"^FLIP Settings$\"",
            "center=true",
        ] {
            assert!(
                HYPR_WINDOW_RULES_LUA.contains(needle),
                "missing {needle} in HYPR_WINDOW_RULES_LUA"
            );
        }
    }

    #[test]
    fn hyprland_wheel_reassert_payload_keeps_border_and_shadow_off() {
        // The post-map re-assertion is what makes no_shadow/border_size=0 land
        // on an already-mapped wheel (a rule first seen at map time can leave
        // no_shadow=false + a visible rectangular shadow). Pin the payload so
        // an accidental edit cannot silently drop the suppression, and pin it
        // to the wheel selector only (class + exact title FLIP).
        for needle in [
            "hl.window_rule({name=\"flip-runtime-wheel\"",
            "match={class=\"^flip$\", title=\"^FLIP$\"}",
            "float=true",
            "pin=true",
            "no_blur=true",
            "border_size=0",
            "no_shadow=true",
        ] {
            assert!(
                HYPR_WHEEL_REASSERT_LUA.contains(needle),
                "missing {needle} in HYPR_WHEEL_REASSERT_LUA"
            );
        }
        // The re-assert payload must carry the same wheel rule as the full
        // payload's wheel line (single source of behaviour, sent separately so
        // a short post-map eval does not re-send every FLIP rule).
        assert!(HYPR_WHEEL_REASSERT_LUA.trim_end_matches('\n') == HYPR_WHEEL_REASSERT_LUA);
        assert!(
            HYPR_WINDOW_RULES_LUA.contains(HYPR_WHEEL_REASSERT_LUA.trim_end_matches('\n')),
            "wheel line of HYPR_WINDOW_RULES_LUA diverged from HYPR_WHEEL_REASSERT_LUA"
        );
    }

    #[test]
    fn hyprland_wheel_nobar_payload_is_separate_and_wheel_only() {
        // The hyprbars opt-out must stay OUT of HYPR_WINDOW_RULES_LUA: without
        // the plugin loaded, hl.window_rule aborts the whole eval script on
        // the unknown field (verified live: `unknown field`, exit 7), which
        // would discard the core rules sent in the same payload.
        assert!(
            !HYPR_WINDOW_RULES_LUA.contains("hyprbars:no_bar"),
            "hyprbars:no_bar must never share the core payload"
        );
        assert!(
            !HYPR_WHEEL_REASSERT_LUA.contains("hyprbars:no_bar"),
            "hyprbars:no_bar must never share the re-assert payload"
        );
        for needle in [
            "flip-runtime-wheel-nobar",
            "match={class=\"^flip$\", title=\"^FLIP$\"}",
            "[\"hyprbars:no_bar\"]=true",
        ] {
            assert!(
                HYPR_WHEEL_NOBAR_LUA.contains(needle),
                "missing {needle} in HYPR_WHEEL_NOBAR_LUA"
            );
        }
        // Wheel-only: standard FLIP windows (settings/batch/onboarding) keep
        // their Omarchy titlebars untouched.
        assert!(!HYPR_WHEEL_NOBAR_LUA.contains("FLIP Settings"));
        assert!(!HYPR_WHEEL_NOBAR_LUA.contains("Batch Converter"));
        assert!(!HYPR_WHEEL_NOBAR_LUA.contains("Welcome to FLIP"));
    }

    #[test]
    fn hyprland_wheel_untag_payload_targets_wheel_tags_by_dispatcher() {
        // Dispatcher form verified live (object-method remove_tag is a no-op
        // on 0.57.2); both Omarchy tags that pull in the floating decoration
        // preset + titlebar must be stripped from the wheel only.
        for needle in [
            "hl.get_windows()",
            "(w.class or \"\") == \"flip\"",
            "(w.title or \"\") == \"FLIP\"",
            "hl.dsp.window.tag({",
            "\"address:\" .. w.address",
            "tag = \"-omarchy-floating-workspace\"",
            "tag = \"-omarchy-titlebar\"",
        ] {
            assert!(
                HYPR_WHEEL_UNTAG_LUA.contains(needle),
                "missing {needle} in HYPR_WHEEL_UNTAG_LUA"
            );
        }
    }

    #[test]
    fn hyprland_signature_choice_none_without_usable_socket() {
        use std::time::{Duration, SystemTime};
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(hyprland_signature_candidates_choice(vec![]), None);
        assert_eq!(
            hyprland_signature_candidates_choice(vec![
                ("stale-sig".to_owned(), false, base),
                ("no-socket-sig".to_owned(), false, base + Duration::from_secs(60)),
            ]),
            None
        );
    }

    #[test]
    fn hyprland_signature_choice_picks_single_valid_socket() {
        use std::time::{Duration, SystemTime};
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            hyprland_signature_candidates_choice(vec![
                ("stale-sig".to_owned(), false, base),
                ("live-sig".to_owned(), true, base),
            ]),
            Some("live-sig".to_owned())
        );
    }

    #[test]
    fn hyprland_signature_choice_picks_newest_of_multiple_valid() {
        use std::time::{Duration, SystemTime};
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            hyprland_signature_candidates_choice(vec![
                ("newer-sig".to_owned(), true, base + Duration::from_secs(120)),
                ("older-sig".to_owned(), true, base),
            ]),
            Some("newer-sig".to_owned())
        );
        // A stale instance without a socket never wins, however recent its dir.
        assert_eq!(
            hyprland_signature_candidates_choice(vec![
                ("dead-sig".to_owned(), false, base + Duration::from_secs(9999)),
                ("live-sig".to_owned(), true, base),
            ]),
            Some("live-sig".to_owned())
        );
    }

    #[test]
    fn hyprland_signature_env_choice_never_overrides_existing_env() {
        assert_eq!(
            hyprland_signature_env_choice(Some("env-sig"), Some("derived-sig")),
            None
        );
        assert_eq!(
            hyprland_signature_env_choice(None, Some("derived-sig")),
            Some("derived-sig".to_owned())
        );
        assert_eq!(hyprland_signature_env_choice(None, None), None);
        assert_eq!(hyprland_signature_env_choice(Some("env-sig"), None), None);
    }

    #[test]
    fn derived_signature_from_base_scans_socket_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("hypr");
        std::fs::create_dir_all(base.join("sig-a")).expect("sig-a dir");
        std::fs::create_dir_all(base.join("sig-b")).expect("sig-b dir");
        std::fs::write(base.join("sig-b").join(".socket.sock"), b"").expect("socket file");
        assert_eq!(
            derived_signature_from_base(&base),
            Some("sig-b".to_owned())
        );
    }

    #[test]
    fn hyprland_move_wheel_lua_targets_flip_wheel_by_address() {
        // Smoke-evidence coordinates: cursor [269, 901] clamped on a 1600x1000
        // logical monitor with a 440 window gives win_x=49, win_y=681.
        let lua = hyprland_move_wheel_lua(49, 681);
        assert_eq!(
            lua,
            "local function flip_wheel_move() for _, w in ipairs(hl.get_windows()) do \
             if (w.class or \"\") == \"flip\" and (w.title or \"\") == \"FLIP\" then \
             hl.dispatch(hl.dsp.window.move({ x = 49, y = 681, relative = false, \
             window = \"address:\" .. w.address })) break end end end flip_wheel_move()"
        );
        // Absolute layout coordinates (never relative), dispatcher move, address
        // selector — the shapes verified against the Omarchy defaults.
        for needle in [
            "hl.dispatch(hl.dsp.window.move({",
            "relative = false",
            "\"address:\" .. w.address",
            "w.class or \"\"",
            "w.title or \"\"",
            "hl.get_windows()",
        ] {
            assert!(lua.contains(needle), "missing {needle} in move payload");
        }
    }

    #[test]
    fn hyprland_move_wheel_lua_formats_negative_and_zero_coords() {
        let origin = hyprland_move_wheel_lua(0, 0);
        assert!(origin.contains("{ x = 0, y = 0, relative = false,"));
        let negative = hyprland_move_wheel_lua(-12, 34);
        assert!(negative.contains("{ x = -12, y = 34, relative = false,"));
    }

    #[test]
    fn hypr_socket_base_prefers_xdg_runtime_dir() {
        assert_eq!(
            hypr_socket_base(env_of(&[("XDG_RUNTIME_DIR", "/run/user/1000")])),
            PathBuf::from("/run/user/1000/hypr")
        );
        // Empty/blank runtime dir falls back to the per-user /run/user/<uid> path.
        let fallback = hypr_socket_base(env_of(&[("XDG_RUNTIME_DIR", "  ")]));
        assert!(fallback.ends_with("hypr"));
        assert!(fallback.starts_with("/run/user/"));
    }
}
