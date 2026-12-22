use crate::core::input_gate::{DragTriggerShortcut, IdleShortcut, ShortcutOrderGate};
use crate::core::logging::log_event;
use crate::engines::audio_linux;
use crate::host::linux_session::{apply_hyprland_signature_env, hyprland_instance_signature};
use crate::host::monitor::{handle_monitor_event, MonitorScreenGeom};
use crate::host::HostState;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tauri::AppHandle;
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, KeyEventFlags, XIEventMask};
use x11rb::protocol::xproto::{self, AtomEnum, KeyButMask};
use x11rb::protocol::Event;

const MOTION_THROTTLE: Duration = Duration::from_millis(8);
const IDLE_POLL_SLEEP: Duration = Duration::from_millis(8);
const DRAG_DISTANCE_THRESHOLD_PX: i32 = 6;

#[derive(Debug, Clone)]
struct MonitorRuntimeConfig {
    drag_trigger: DragTriggerShortcut,
    idle_shortcut: IdleShortcut,
    mouse_button: Option<u8>,
    wav_path: Option<PathBuf>,
    wheel_open: bool,
    wheel_is_drag: bool,
}

impl MonitorRuntimeConfig {
    fn from_state(state: &HostState) -> Self {
        let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
        let wav_path = state.wav_path.lock().ok().and_then(|g| g.clone());
        let (wheel_open, wheel_is_drag) = state
            .wheel
            .lock()
            .map(|g| (g.is_open, g.payload.is_drag))
            .unwrap_or((false, false));

        Self {
            drag_trigger: DragTriggerShortcut::parse(Some(&prefs.drag_trigger))
                .unwrap_or_else(|_| DragTriggerShortcut::parse(Some(DragTriggerShortcut::DEFAULT)).unwrap()),
            idle_shortcut: IdleShortcut::parse(&prefs.idle_shortcut)
                .unwrap_or_else(|_| IdleShortcut::parse(IdleShortcut::DEFAULT).unwrap()),
            mouse_button: prefs.mouse_trigger_button,
            wav_path,
            wheel_open,
            wheel_is_drag,
        }
    }

    fn apply_command(&mut self, state: &HostState, raw: &str) -> bool {
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
            return true;
        };
        let Some(cmd) = val.get("cmd").and_then(|v| v.as_str()) else {
            return true;
        };

        match cmd {
            "quit" => return false,
            "set_config" => {
                if let Some(drag_raw) = val.get("dragKey").and_then(|v| v.as_str()) {
                    if let Ok(parsed) = DragTriggerShortcut::parse(Some(drag_raw)) {
                        self.drag_trigger = parsed;
                    }
                }
                if let Some(idle_raw) = val.get("idleShortcut").and_then(|v| v.as_str()) {
                    if let Ok(parsed) = IdleShortcut::parse(idle_raw) {
                        self.idle_shortcut = parsed;
                    }
                }
                if let Some(btn_num) = val.get("mouseButton").and_then(|v| v.as_i64()) {
                    self.mouse_button = if btn_num < 0 {
                        None
                    } else {
                        u8::try_from(btn_num).ok()
                    };
                }
                if let Some(wav_val) = val.get("wavPath") {
                    self.wav_path = wav_val.as_str().filter(|s| !s.is_empty()).map(PathBuf::from);
                }
                if let Some(open) = val.get("wheelOpen").and_then(|v| v.as_bool()) {
                    self.wheel_open = open;
                    self.wheel_is_drag = state
                        .wheel
                        .lock()
                        .map(|g| g.is_open && g.payload.is_drag)
                        .unwrap_or(false);
                }
            }
            "wheel_state" => {
                if let Some(open) = val.get("open").and_then(|v| v.as_bool()) {
                    self.wheel_open = open;
                    self.wheel_is_drag = if open {
                        state
                            .wheel
                            .lock()
                            .map(|g| g.payload.is_drag)
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    audio_linux::set_wheel_open(open);
                }
            }
            "feedback" => {
                let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("tick");
                let intensity = val.get("intensity").and_then(|v| v.as_str());
                audio_linux::play_feedback(kind, self.wav_path.as_deref(), intensity);
            }
            "aura" | "recheck_permissions" => {}
            _ => {}
        }
        true
    }
}

/// Maps FLIP's configured mouse button index (`2` = middle, `3` = side back, `4` = side forward)
/// to X11 button codes (`2`, `8`, `9`).
pub fn flip_mouse_button_to_x11(btn: u8) -> Option<u32> {
    match btn {
        2 => Some(2),
        3 => Some(8),
        4 => Some(9),
        _ => None,
    }
}

/// Maps an X11 keysym (`u32`) to FLIP's canonical key token.
pub fn keysym_to_canonical_name(keysym: u32) -> Option<&'static str> {
    match keysym {
        0xFF54 => Some("Down"),
        0xFF52 => Some("Up"),
        0xFF51 => Some("Left"),
        0xFF53 => Some("Right"),
        0x0020 => Some("Space"),
        0xFF09 => Some("Tab"),
        0xFF1B => Some("Escape"),
        0x002C => Some("Comma"),
        0xFFE1 | 0xFFE2 => Some("Shift"),
        0xFFE3 | 0xFFE4 => Some("Control"),
        0xFFE7..=0xFFEA => Some("Option"),
        0xFFEB | 0xFFEC => Some("Command"),
        0xFFBE => Some("F1"),
        0xFFBF => Some("F2"),
        0xFFC0 => Some("F3"),
        0xFFC1 => Some("F4"),
        0xFFC2 => Some("F5"),
        0xFFC3 => Some("F6"),
        0xFFC4 => Some("F7"),
        0xFFC5 => Some("F8"),
        0xFFC6 => Some("F9"),
        0xFFC7 => Some("F10"),
        0xFFC8 => Some("F11"),
        0xFFC9 => Some("F12"),
        0x0030 => Some("0"),
        0x0031 => Some("1"),
        0x0032 => Some("2"),
        0x0033 => Some("3"),
        0x0034 => Some("4"),
        0x0035 => Some("5"),
        0x0036 => Some("6"),
        0x0037 => Some("7"),
        0x0038 => Some("8"),
        0x0039 => Some("9"),
        0x0041 | 0x0061 => Some("A"),
        0x0042 | 0x0062 => Some("B"),
        0x0043 | 0x0063 => Some("C"),
        0x0044 | 0x0064 => Some("D"),
        0x0045 | 0x0065 => Some("E"),
        0x0046 | 0x0066 => Some("F"),
        0x0047 | 0x0067 => Some("G"),
        0x0048 | 0x0068 => Some("H"),
        0x0049 | 0x0069 => Some("I"),
        0x004A | 0x006A => Some("J"),
        0x004B | 0x006B => Some("K"),
        0x004C | 0x006C => Some("L"),
        0x004D | 0x006D => Some("M"),
        0x004E | 0x006E => Some("N"),
        0x004F | 0x006F => Some("O"),
        0x0050 | 0x0070 => Some("P"),
        0x0051 | 0x0071 => Some("Q"),
        0x0052 | 0x0072 => Some("R"),
        0x0053 | 0x0073 => Some("S"),
        0x0054 | 0x0074 => Some("T"),
        0x0055 | 0x0075 => Some("U"),
        0x0056 | 0x0076 => Some("V"),
        0x0057 | 0x0077 => Some("W"),
        0x0058 | 0x0078 => Some("X"),
        0x0059 | 0x0079 => Some("Y"),
        0x005A | 0x007A => Some("Z"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ModifierState {
    command: bool,
    option: bool,
    control: bool,
    shift: bool,
}

impl ModifierState {
    fn from_x11_mask(mask: KeyButMask) -> Self {
        let bits = u16::from(mask);
        Self {
            shift: (bits & u16::from(KeyButMask::SHIFT)) != 0,
            control: (bits & u16::from(KeyButMask::CONTROL)) != 0,
            option: (bits & u16::from(KeyButMask::MOD1)) != 0,
            command: (bits & u16::from(KeyButMask::MOD4)) != 0,
        }
    }

    fn any(self) -> bool {
        self.command || self.option || self.control || self.shift
    }

    fn matches_idle_shortcut(self, idle: &IdleShortcut, canonical_key: &str) -> bool {
        self.command == idle.command
            && self.option == idle.option
            && self.control == idle.control
            && self.shift == idle.shift
            && canonical_key == idle.key
    }
}

struct KeymapCache {
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: Vec<u32>,
}

impl KeymapCache {
    fn load<C: Connection>(conn: &C) -> Self {
        let min_keycode = conn.setup().min_keycode;
        let max_keycode = conn.setup().max_keycode;
        let count = max_keycode.saturating_sub(min_keycode).saturating_add(1);
        if let Ok(cookie) = xproto::get_keyboard_mapping(conn, min_keycode, count) {
            if let Ok(reply) = cookie.reply() {
                return Self {
                    min_keycode,
                    keysyms_per_keycode: usize::from(reply.keysyms_per_keycode),
                    keysyms: reply.keysyms,
                };
            }
        }
        Self {
            min_keycode,
            keysyms_per_keycode: 0,
            keysyms: Vec::new(),
        }
    }

    fn canonical_for_keycode(&self, keycode: u8) -> Option<&'static str> {
        if self.keysyms_per_keycode == 0 || keycode < self.min_keycode {
            return None;
        }
        let offset = usize::from(keycode - self.min_keycode) * self.keysyms_per_keycode;
        if offset >= self.keysyms.len() {
            return None;
        }
        let end = (offset + self.keysyms_per_keycode).min(self.keysyms.len());
        for &sym in &self.keysyms[offset..end] {
            if sym != 0 {
                if let Some(name) = keysym_to_canonical_name(sym) {
                    return Some(name);
                }
            }
        }
        None
    }
}

fn query_pointer<C: Connection>(conn: &C, root: xproto::Window) -> Option<(f64, f64, KeyButMask)> {
    let reply = xproto::query_pointer(conn, root).ok()?.reply().ok()?;
    Some((f64::from(reply.root_x), f64::from(reply.root_y), reply.mask))
}

fn query_screen_geom<C: Connection>(conn: &C, root: xproto::Window) -> MonitorScreenGeom {
    let (width, height) = xproto::get_geometry(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|g| (f64::from(g.width), f64::from(g.height)))
        .unwrap_or((1920.0, 1080.0));

    let workarea = xproto::intern_atom(conn, false, b"_NET_WORKAREA")
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|atom_rep| {
            xproto::get_property(conn, false, root, atom_rep.atom, AtomEnum::CARDINAL, 0, 4)
                .ok()
                .and_then(|c| c.reply().ok())
        })
        .and_then(|prop| {
            let mut vals = prop.value32()?;
            let vx = f64::from(vals.next()?);
            let vy = f64::from(vals.next()?);
            let vw = f64::from(vals.next()?);
            let vh = f64::from(vals.next()?);
            (vw > 0.0 && vh > 0.0).then_some((vx, vy, vw, vh))
        });

    let (visible_x, visible_y, visible_width, visible_height) =
        workarea.unwrap_or((0.0, 0.0, width, height));

    MonitorScreenGeom {
        x: 0.0,
        y: 0.0,
        width,
        height,
        visible_x,
        visible_y,
        visible_width,
        visible_height,
        scale: 1.0,
    }
}

/// True when running inside Hyprland (compositor socket reachable via the env
/// signature or the socket-directory fallback, and `hyprctl` answers).
/// Used to prefer compositor-accurate pointer/screen queries over XWayland's single-output view.
pub fn hyprland_available() -> bool {
    if hyprland_instance_signature().is_none() {
        return false;
    }
    let mut command = std::process::Command::new("hyprctl");
    command
        .arg("version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    apply_hyprland_signature_env(&mut command);
    command.status().map(|s| s.success()).unwrap_or(false)
}

/// Parses `hyprctl cursorpos` output (`"X, Y"`, logical compositor coordinates) into `(x, y)`.
pub fn parse_hyprctl_cursorpos(output: &str) -> Option<(f64, f64)> {
    let (x_str, y_str) = output.trim().split_once(',')?;
    Some((x_str.trim().parse().ok()?, y_str.trim().parse().ok()?))
}

/// Parses `hyprctl monitors -j` JSON into screen geometries (logical coords, reserved-aware).
/// `reserved` is `[left, top, right, bottom]` pixels excluded from the visible work area.
pub fn parse_hyprctl_monitors(json_text: &str) -> Option<Vec<MonitorScreenGeom>> {
    let monitors: Value = serde_json::from_str(json_text).ok()?;
    let arr = monitors.as_array()?;
    let mut out = Vec::new();
    for m in arr {
        if m.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        // `width`/`height` are the physical mode; everything else here (position,
        // reserved area, cursor, window coordinates) is logical, so divide by the
        // scale and swap the sides of a monitor rotated by 90/270 degrees.
        let scale = m
            .get("scale")
            .and_then(|v| v.as_f64())
            .filter(|s| *s > 0.0)
            .unwrap_or(1.0);
        let mut width = m.get("width")?.as_f64()? / scale;
        let mut height = m.get("height")?.as_f64()? / scale;
        if m.get("transform").and_then(|v| v.as_i64()).unwrap_or(0) % 2 != 0 {
            std::mem::swap(&mut width, &mut height);
        }
        let x = m.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = m.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let (mut rl, mut rt, mut rr, mut rb) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        if let Some(res) = m.get("reserved").and_then(|v| v.as_array()) {
            if res.len() >= 4 {
                rl = res[0].as_f64().unwrap_or(0.0);
                rt = res[1].as_f64().unwrap_or(0.0);
                rr = res[2].as_f64().unwrap_or(0.0);
                rb = res[3].as_f64().unwrap_or(0.0);
            }
        }
        let visible_x = x + rl;
        let visible_y = y + rt;
        out.push(MonitorScreenGeom {
            x,
            y,
            width,
            height,
            visible_x,
            visible_y,
            visible_width: (width - rl - rr).max(1.0),
            visible_height: (height - rt - rb).max(1.0),
            scale,
        });
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn hyprctl_run(args: &[&str]) -> Option<String> {
    let mut command = std::process::Command::new("hyprctl");
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    apply_hyprland_signature_env(&mut command);
    let out = command.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Picks the monitor geometry containing `(px, py)` (logical compositor coords), falling back
/// to the first monitor. Returns `None` only when the list is empty.
pub fn pick_hyprland_screen(monitors: &[MonitorScreenGeom], px: f64, py: f64) -> Option<MonitorScreenGeom> {
    monitors
        .iter()
        .find(|m| px >= m.x && px < m.x + m.width && py >= m.y && py < m.y + m.height)
        .or_else(|| monitors.first())
        .copied()
}

/// Queries pointer + screen for wheel positioning on Linux.
///
/// Preference order:
/// 1. Hyprland: `hyprctl cursorpos` (logical coords) + `hyprctl monitors -j`
///    (multi-monitor accurate, bypassing XWayland's single 1920x1080 root).
/// 2. X11/XWayland: `x11rb` `query_pointer` + `_NET_WORKAREA` screen geometry.
///
/// Returns `None` when neither backend can answer (e.g. pure Wayland without Hyprland),
/// so callers fall back to `fallback_screen_center`.
pub fn query_pointer_and_screen<C: Connection>(
    conn: Option<&C>,
    root: Option<xproto::Window>,
) -> Option<(f64, f64, MonitorScreenGeom)> {
    if hyprland_instance_signature().is_some() {
        if let Some(pos_text) = hyprctl_run(&["cursorpos"]) {
            if let Some((px, py)) = parse_hyprctl_cursorpos(&pos_text) {
                if let Some(monitors_text) = hyprctl_run(&["monitors", "-j"]) {
                    if let Some(monitors) = parse_hyprctl_monitors(&monitors_text) {
                        if let Some(screen) = pick_hyprland_screen(&monitors, px, py) {
                            return Some((px, py, screen));
                        }
                    }
                }
            }
        }
    }
    let (conn, root) = (conn?, root?);
    let (px, py, _mask) = query_pointer(conn, root)?;
    Some((px, py, query_screen_geom(conn, root)))
}

fn query_selected_files_best_effort() -> Vec<String> {
    crate::engines::bridge_linux::finder_context()
        .map(|ctx| ctx.selected_files)
        .unwrap_or_default()
}

fn emit_json(app: &AppHandle, state: &Arc<HostState>, payload: Value) {
    handle_monitor_event(app, state, &payload.to_string());
}

fn run_command_only_loop(
    app: &AppHandle,
    state: &Arc<HostState>,
    rx: &mpsc::Receiver<String>,
    cfg: &mut MonitorRuntimeConfig,
) {
    // Honest state: this loop only accepts commands sent IN to FLIP
    // (tray/CLI/compositor binds invoking `flip wheel`). It cannot observe
    // global keyboard/mouse input — on pure Wayland the compositor owns global
    // shortcuts, and XWayland's single root does not stream native events — so
    // it must NOT claim input monitoring (or accessibility) like the
    // X11-XInput2 path below does.
    emit_json(
        app,
        state,
        json!({
            "event": "ready",
            "accessibility": false,
            "inputMonitoring": false,
            "backend": "wayland-fallback",
        }),
    );

    while !state.shutting_down.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(line) => {
                if !cfg.apply_command(state, &line) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Resolves pointer position, modifier mask and screen for one input event.
/// Position/screen prefer Hyprland compositor coords when available; the X11
/// modifier mask is still read via `query_pointer` so shortcut matching keeps working.
fn resolve_pointer_screen<C: Connection>(
    conn: &C,
    root: xproto::Window,
) -> (f64, f64, KeyButMask, MonitorScreenGeom) {
    let x11 = query_pointer(conn, root).unwrap_or((0.0, 0.0, KeyButMask::default()));
    let screen = query_screen_geom(conn, root);
    match query_pointer_and_screen(Some(conn), Some(root)) {
        Some((hx, hy, hscreen)) => (hx, hy, x11.2, hscreen),
        None => (x11.0, x11.1, x11.2, screen),
    }
}

pub fn start_linux_monitor(app: AppHandle, state: Arc<HostState>) {
    std::thread::Builder::new()
        .name("flip-linux-monitor".to_string())
        .spawn(move || {
            let (tx, rx) = mpsc::channel::<String>();
            if let Ok(mut guard) = state.monitor_tx.lock() {
                *guard = Some(tx);
            }

            let mut cfg = MonitorRuntimeConfig::from_state(&state);

            // Under Wayland an X11 connection only reaches XWayland, which reports
            // input for XWayland windows alone: the wheel would react to drags and
            // keys in some apps and ignore the rest. The compositor bind is the one
            // reliable trigger there.
            if crate::host::linux_session::detect_linux_session().is_wayland() {
                run_command_only_loop(&app, &state, &rx, &mut cfg);
                if let Ok(mut guard) = state.monitor_tx.lock() {
                    *guard = None;
                }
                return;
            }

            let (conn, screen_num) = match x11rb::connect(None) {
                Ok(pair) => pair,
                Err(err) => {
                    log_event(
                        "monitor.linux.x11_unavailable",
                        Some(json!({
                            "error": err.to_string(),
                            "display": std::env::var("DISPLAY").ok(),
                            "waylandDisplay": std::env::var("WAYLAND_DISPLAY").ok(),
                        })),
                    );
                    run_command_only_loop(&app, &state, &rx, &mut cfg);
                    if let Ok(mut guard) = state.monitor_tx.lock() {
                        *guard = None;
                    }
                    return;
                }
            };

            let root = conn.setup().roots[screen_num].root;
            let xi_ok = xinput::xi_query_version(&conn, 2, 0)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|v| v.major_version >= 2)
                .unwrap_or(false);

            if !xi_ok {
                log_event(
                    "monitor.linux.xinput2_unavailable",
                    Some(json!({ "reason": "XInput2 >= 2.0 not supported on X11 display" })),
                );
                run_command_only_loop(&app, &state, &rx, &mut cfg);
                if let Ok(mut guard) = state.monitor_tx.lock() {
                    *guard = None;
                }
                return;
            }

            let mask = XIEventMask::RAW_KEY_PRESS
                | XIEventMask::RAW_KEY_RELEASE
                | XIEventMask::RAW_BUTTON_PRESS
                | XIEventMask::RAW_BUTTON_RELEASE
                | XIEventMask::RAW_MOTION;
            if let Err(err) = xinput::xi_select_events(
                &conn,
                root,
                &[xinput::EventMask {
                    deviceid: 1, // XIAllMasterDevices
                    mask: vec![mask],
                }],
            )
            .map_err(|e| e.to_string())
            .and_then(|cookie| cookie.check().map_err(|e| e.to_string()))
            {
                log_event(
                    "monitor.linux.xinput_select_failed",
                    Some(json!({ "error": err })),
                );
                run_command_only_loop(&app, &state, &rx, &mut cfg);
                if let Ok(mut guard) = state.monitor_tx.lock() {
                    *guard = None;
                }
                return;
            }
            let _ = conn.flush();

            let mut keymap = KeymapCache::load(&conn);
            let mut order_gate = ShortcutOrderGate::default();
            let mut pressed_keys: HashSet<u8> = HashSet::new();
            let mut button1_down = false;
            let mut drag_origin: (i32, i32) = (0, 0);
            let mut drag_active = false;
            let mut drag_files: Vec<String> = Vec::new();
            let mut last_motion_emit = Instant::now() - MOTION_THROTTLE;

            emit_json(
                &app,
                &state,
                json!({
                    "event": "ready",
                    "accessibility": true,
                    "inputMonitoring": true,
                    "backend": "x11-xinput2",
                }),
            );

            while !state.shutting_down.load(Ordering::Relaxed) {
                let mut should_quit = false;
                while let Ok(line) = rx.try_recv() {
                    if !cfg.apply_command(&state, &line) {
                        should_quit = true;
                        break;
                    }
                }
                if should_quit {
                    break;
                }

                let mut processed_any = false;
                loop {
                    match conn.poll_for_event() {
                        Ok(Some(ev)) => {
                            processed_any = true;
                            match ev {
                                Event::MappingNotify(_) => {
                                    keymap = KeymapCache::load(&conn);
                                }
                                Event::XinputRawKeyPress(raw_ev) => {
                                    let is_repeat = (u32::from(raw_ev.flags)
                                        & u32::from(KeyEventFlags::KEY_REPEAT))
                                        != 0;
                                    if is_repeat {
                                        continue;
                                    }
                                    let keycode = raw_ev.detail as u8;
                                    if !pressed_keys.insert(keycode) {
                                        continue;
                                    }
                                    let Some(key_name) = keymap.canonical_for_keycode(keycode) else {
                                        continue;
                                    };
                                    let (px, py, mask, screen) = resolve_pointer_screen(&conn, root);
                                    let mods = ModifierState::from_x11_mask(mask);

                                    if cfg.wheel_open {
                                        if key_name == "Escape" {
                                            emit_json(&app, &state, json!({ "event": "escape" }));
                                            continue;
                                        }
                                        if cfg.wheel_is_drag {
                                            if key_name == "R" && !mods.any() {
                                                emit_json(&app, &state, json!({ "event": "toggle_raw" }));
                                                continue;
                                            }
                                            if key_name == "T" && !mods.any() {
                                                emit_json(&app, &state, json!({ "event": "toggle_face" }));
                                                continue;
                                            }
                                            if key_name == "Space" && !mods.any() {
                                                emit_json(&app, &state, json!({ "event": "wheel_space" }));
                                                continue;
                                            }
                                            if key_name == "Comma"
                                                && (mods.control || mods.command)
                                                && !mods.option
                                                && !mods.shift
                                            {
                                                emit_json(&app, &state, json!({ "event": "open_settings" }));
                                                continue;
                                            }
                                        }
                                    }

                                    if !cfg.wheel_open && mods.matches_idle_shortcut(&cfg.idle_shortcut, key_name) {
                                        emit_json(
                                            &app,
                                            &state,
                                            json!({
                                                "event": "trigger_idle_wheel",
                                                "x": px,
                                                "y": py,
                                                "screen": screen,
                                            }),
                                        );
                                        continue;
                                    }

                                    if key_name == cfg.drag_trigger.id
                                        && (cfg.drag_trigger.modifier_only.is_some() || !mods.any())
                                        && order_gate.key_down(button1_down && drag_active)
                                    {
                                        if drag_files.is_empty() {
                                            drag_files = query_selected_files_best_effort();
                                        }
                                        emit_json(
                                            &app,
                                            &state,
                                            json!({
                                                "event": "trigger_drag_wheel",
                                                "files": drag_files,
                                                "x": px,
                                                "y": py,
                                                "screen": screen,
                                            }),
                                        );
                                    }
                                }
                                Event::XinputRawKeyRelease(raw_ev) => {
                                    let keycode = raw_ev.detail as u8;
                                    pressed_keys.remove(&keycode);
                                    if let Some(key_name) = keymap.canonical_for_keycode(keycode) {
                                        if key_name == cfg.drag_trigger.id {
                                            order_gate.key_up();
                                        }
                                    }
                                }
                                Event::XinputRawButtonPress(raw_ev) => {
                                    let (px, py, _mask, screen) = resolve_pointer_screen(&conn, root);
                                    if raw_ev.detail == 1 {
                                        button1_down = true;
                                        drag_active = false;
                                        drag_files.clear();
                                        drag_origin = (px.round() as i32, py.round() as i32);
                                        order_gate.mouse_down(drag_origin.0, drag_origin.1);
                                    } else if !cfg.wheel_open {
                                        if let Some(target_x11_btn) =
                                            cfg.mouse_button.and_then(flip_mouse_button_to_x11)
                                        {
                                            if raw_ev.detail == target_x11_btn {
                                                let files = if drag_active && !drag_files.is_empty() {
                                                    drag_files.clone()
                                                } else {
                                                    Vec::new()
                                                };
                                                emit_json(
                                                    &app,
                                                    &state,
                                                    json!({
                                                        "event": "trigger_mouse_wheel",
                                                        "dragging": drag_active,
                                                        "files": files,
                                                        "x": px,
                                                        "y": py,
                                                        "screen": screen,
                                                    }),
                                                );
                                            }
                                        }
                                    }
                                }
                                Event::XinputRawButtonRelease(raw_ev) => {
                                    let (px, py, _mask) =
                                        query_pointer(&conn, root).unwrap_or((0.0, 0.0, KeyButMask::default()));
                                    if raw_ev.detail == 1 {
                                        let was_drag = drag_active;
                                        button1_down = false;
                                        drag_active = false;
                                        drag_files.clear();
                                        order_gate.mouse_up();
                                        if was_drag || (cfg.wheel_open && cfg.wheel_is_drag) {
                                            emit_json(
                                                &app,
                                                &state,
                                                json!({
                                                    "event": "drag_end",
                                                    "x": px,
                                                    "y": py,
                                                }),
                                            );
                                        }
                                    } else if cfg.wheel_open {
                                        if let Some(target_x11_btn) =
                                            cfg.mouse_button.and_then(flip_mouse_button_to_x11)
                                        {
                                            if raw_ev.detail == target_x11_btn {
                                                emit_json(
                                                    &app,
                                                    &state,
                                                    json!({
                                                        "event": "mouse_release",
                                                        "button": cfg.mouse_button.unwrap_or(2),
                                                        "x": px,
                                                        "y": py,
                                                    }),
                                                );
                                            }
                                        }
                                    }
                                }
                                Event::XinputRawMotion(_) => {
                                    if !cfg.wheel_open && !button1_down {
                                        continue;
                                    }
                                    let now = Instant::now();
                                    if now.duration_since(last_motion_emit) < MOTION_THROTTLE {
                                        continue;
                                    }
                                    let (px, py, _mask, screen) = resolve_pointer_screen(&conn, root);
                                    if px == 0.0 && py == 0.0 && query_pointer(&conn, root).is_none() {
                                        continue;
                                    }
                                    last_motion_emit = now;
                                    let ix = px.round() as i32;
                                    let iy = py.round() as i32;

                                    if button1_down && !drag_active {
                                        let dx = (ix - drag_origin.0).abs();
                                        let dy = (iy - drag_origin.1).abs();
                                        if dx > DRAG_DISTANCE_THRESHOLD_PX || dy > DRAG_DISTANCE_THRESHOLD_PX {
                                            drag_active = true;
                                            drag_files = query_selected_files_best_effort();
                                            emit_json(
                                                &app,
                                                &state,
                                                json!({
                                                    "event": "drag_start",
                                                    "files": drag_files,
                                                    "x": px,
                                                    "y": py,
                                                }),
                                            );
                                            if order_gate.move_cursor(ix, iy) {
                                                emit_json(
                                                    &app,
                                                    &state,
                                                    json!({
                                                        "event": "trigger_drag_wheel",
                                                        "files": drag_files,
                                                        "x": px,
                                                        "y": py,
                                                        "screen": screen,
                                                    }),
                                                );
                                            }
                                        }
                                    }

                                    if cfg.wheel_open {
                                        emit_json(
                                            &app,
                                            &state,
                                            json!({
                                                "event": "mouse_move",
                                                "x": px,
                                                "y": py,
                                            }),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            log_event(
                                "monitor.linux.x11_disconnected",
                                Some(json!({ "error": err.to_string() })),
                            );
                            run_command_only_loop(&app, &state, &rx, &mut cfg);
                            if let Ok(mut guard) = state.monitor_tx.lock() {
                                *guard = None;
                            }
                            return;
                        }
                    }
                }

                if !processed_any {
                    std::thread::sleep(IDLE_POLL_SLEEP);
                }
            }

            if let Ok(mut guard) = state.monitor_tx.lock() {
                *guard = None;
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysym_mapping_covers_navigation_modifiers_letters_digits_and_function_keys() {
        assert_eq!(keysym_to_canonical_name(0xFF54), Some("Down"));
        assert_eq!(keysym_to_canonical_name(0xFF52), Some("Up"));
        assert_eq!(keysym_to_canonical_name(0xFF51), Some("Left"));
        assert_eq!(keysym_to_canonical_name(0xFF53), Some("Right"));
        assert_eq!(keysym_to_canonical_name(0x0020), Some("Space"));
        assert_eq!(keysym_to_canonical_name(0xFF09), Some("Tab"));
        assert_eq!(keysym_to_canonical_name(0xFF1B), Some("Escape"));
        assert_eq!(keysym_to_canonical_name(0x002C), Some("Comma"));
        assert_eq!(keysym_to_canonical_name(0x0072), Some("R"));
        assert_eq!(keysym_to_canonical_name(0x0074), Some("T"));
        assert_eq!(keysym_to_canonical_name(0xFFC5), Some("F8"));
        assert_eq!(keysym_to_canonical_name(0xFFE9), Some("Option"));
        assert_eq!(keysym_to_canonical_name(0xFFEB), Some("Command"));
    }

    #[test]
    fn modifier_state_matches_idle_shortcut_and_x11_mouse_buttons() {
        let idle = IdleShortcut::parse("Alt+Shift+Space").unwrap();
        let mods = ModifierState {
            command: false,
            option: true,
            control: false,
            shift: true,
        };
        assert!(mods.matches_idle_shortcut(&idle, "Space"));
        assert!(!mods.matches_idle_shortcut(&idle, "Tab"));
        assert!(!ModifierState::default().matches_idle_shortcut(&idle, "Space"));

        assert_eq!(flip_mouse_button_to_x11(2), Some(2));
        assert_eq!(flip_mouse_button_to_x11(3), Some(8));
        assert_eq!(flip_mouse_button_to_x11(4), Some(9));
        assert_eq!(flip_mouse_button_to_x11(1), None);
    }

    #[test]
    fn hyprctl_cursorpos_parses_logical_coordinates() {
        assert_eq!(parse_hyprctl_cursorpos("451, 945\n"), Some((451.0, 945.0)));
        assert_eq!(parse_hyprctl_cursorpos(" 1595,125 "), Some((1595.0, 125.0)));
        assert_eq!(parse_hyprctl_cursorpos("invalid"), None);
    }

    #[test]
    fn hyprctl_monitors_parse_reserved_and_pick_containing_screen() {
        let json_text = r#"[{"id":0,"name":"eDP-2","width":2560,"height":1600,"x":0,"y":0,"scale":1.6,"reserved":[0,26,0,0],"focused":true,"disabled":false},{"id":1,"name":"DP-1","width":1920,"height":1080,"x":1600,"y":0,"scale":1.0,"reserved":[0,0,0,0],"focused":false,"disabled":false}]"#;
        let monitors = parse_hyprctl_monitors(json_text).unwrap();
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].visible_y, 26.0);
        // 2560x1600 at scale 1.6 is a 1600x1000 logical screen.
        assert_eq!(monitors[0].width, 1600.0);
        assert_eq!(monitors[0].visible_height, 974.0);
        assert_eq!(monitors[0].scale, 1.6);
        let picked = pick_hyprland_screen(&monitors, 1700.0, 100.0).unwrap();
        assert_eq!(picked.x, 1600.0);
        // The wheel opened in the bottom-right corner stays fully on screen.
        assert_eq!(
            crate::host::monitor::clamp_to_screen(1500.0, 950.0, 440, &monitors[0]),
            (1160, 560)
        );
        let rotated = parse_hyprctl_monitors(
            r#"[{"width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"transform":1}]"#,
        )
        .unwrap();
        assert_eq!((rotated[0].width, rotated[0].height), (1080.0, 1920.0));
        let fallback = pick_hyprland_screen(&monitors, 99999.0, 99999.0).unwrap();
        assert_eq!(fallback.x, 0.0);
        assert!(parse_hyprctl_monitors("[]").is_none());
        assert!(parse_hyprctl_monitors("not json").is_none());
    }

    #[test]
    fn hyprland_signature_resolution_prefers_env_over_derived() {
        // Pure decision used by hyprctl env injection: an existing env var always
        // wins (never overridden); the socket-derived signature is only a fallback.
        assert_eq!(
            crate::host::linux_session::hyprland_signature_env_choice(
                Some("env-sig"),
                Some("derived-sig")
            ),
            None
        );
        assert_eq!(
            crate::host::linux_session::hyprland_signature_env_choice(None, Some("derived-sig")),
            Some("derived-sig".to_owned())
        );
        assert_eq!(
            crate::host::linux_session::hyprland_signature_env_choice(None, None),
            None
        );
    }
}
