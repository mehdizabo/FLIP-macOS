//! One-click Hyprland integration, offered by the setup tour and by
//! Settings > Shortcuts.
//!
//! On Wayland only the compositor sees global keys and drags, so FLIP writes a
//! small `flip.lua` next to the user's `hyprland.lua` and adds one line that
//! loads it. The user's file is backed up first, and everything is put back if
//! Hyprland does not accept the result.

use serde::Serialize;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HyprlandSetupStatus {
    /// Running under Hyprland with a Lua configuration FLIP can extend.
    pub available: bool,
    pub installed: bool,
    /// Everything the setup provides is in place: FLIP's file is current, its
    /// binds are loaded and the file manager menus are there.
    pub complete: bool,
    /// The user already binds `flip wheel` in a file of their own.
    pub own_shortcut: bool,
    /// What already uses the wheel shortcut, when it is not FLIP.
    pub shortcut_taken_by: Option<String>,
    /// The drag key is a bare modifier, which cannot be bound on its own.
    pub drag_key_unsupported: bool,
    pub config_path: Option<String>,
    pub backup_path: Option<String>,
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::HyprlandSetupStatus;
    use crate::core::input_gate::{DragTriggerShortcut, IdleShortcut};
    use crate::core::logging::log_event;
    use crate::core::preferences::AppPreferences;
    use crate::engines::bridge_linux::{find_tool, run_hyprctl_capture, FILE_MANAGER_CLASSES};
    use serde_json::{json, Value};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const TEMPLATE: &str = include_str!("../../resources/hyprland/flip.lua");
    const MODULE_NAME: &str = "flip.lua";
    const HOOK_COMMENT: &str = "-- FLIP: wheel shortcut and drag trigger (added by FLIP's setup)";
    const DRAG_DESCRIPTION: &str = "FLIP wheel while dragging a file";
    const IDLE_DESCRIPTION: &str = "FLIP wheel";

    fn lua_string(raw: &str) -> String {
        format!("\"{}\"", raw.replace('\\', "\\\\").replace('"', "\\\""))
    }

    fn shell_quote(raw: &str) -> String {
        let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+".contains(c);
        if !raw.is_empty() && raw.chars().all(plain) {
            raw.to_string()
        } else {
            format!("'{}'", raw.replace('\'', r"'\''"))
        }
    }

    /// `pcall` keeps the user's configuration working if the file goes missing.
    fn hook_line(module: &Path) -> String {
        format!("pcall(dofile, {})", lua_string(&module.to_string_lossy()))
    }

    pub fn add_hook(config: &str, module: &Path) -> String {
        let clean = remove_hook(config);
        let gap = if clean.is_empty() || clean.ends_with('\n') { "" } else { "\n" };
        format!("{clean}{gap}\n{HOOK_COMMENT}\n{}\n", hook_line(module))
    }

    /// Takes out the comment, the line after it and the blank line before it.
    pub fn remove_hook(config: &str) -> String {
        let mut out: Vec<&str> = Vec::new();
        let mut lines = config.split_inclusive('\n');
        while let Some(line) = lines.next() {
            if line.trim_end() == HOOK_COMMENT {
                lines.next();
                if out.last().is_some_and(|l| l.trim().is_empty()) {
                    out.pop();
                }
            } else {
                out.push(line);
            }
        }
        out.concat()
    }

    fn has_hook(config: &str) -> bool {
        config.lines().any(|l| l.trim_end() == HOOK_COMMENT)
    }

    /// Hyprland bind syntax for the wheel shortcut, e.g. `ALT + SHIFT + SPACE`.
    pub fn idle_bind_keys(shortcut: &IdleShortcut) -> String {
        let mut keys: Vec<String> = Vec::new();
        for (held, name) in [
            (shortcut.command, "SUPER"),
            (shortcut.control, "CTRL"),
            (shortcut.option, "ALT"),
            (shortcut.shift, "SHIFT"),
        ] {
            if held {
                keys.push(name.to_string());
            }
        }
        keys.push(shortcut.key.to_ascii_uppercase());
        keys.join(" + ")
    }

    fn drag_bind_key(raw: &str) -> Option<String> {
        let trigger = DragTriggerShortcut::parse(Some(raw)).ok()?;
        trigger.modifier_only.is_none().then(|| trigger.id.to_ascii_uppercase())
    }

    /// Hyprland's modifier mask, as `hyprctl binds -j` reports it.
    fn modmask(shortcut: &IdleShortcut) -> i64 {
        i64::from(shortcut.shift)
            + 4 * i64::from(shortcut.control)
            + 8 * i64::from(shortcut.option)
            + 64 * i64::from(shortcut.command)
    }

    fn without_section(template: &str, name: &str) -> String {
        let start = format!("-- FLIP:{name}");
        let mut skipping = false;
        template
            .split_inclusive('\n')
            .filter(|line| {
                let text = line.trim_end();
                if text == start {
                    skipping = true;
                }
                let keep = !skipping;
                if skipping && text == "-- FLIP:END" {
                    skipping = false;
                }
                keep
            })
            .collect()
    }

    pub fn render_module(exe: &Path, idle_keys: Option<&str>, drag_key: Option<&str>) -> String {
        let mut text = TEMPLATE.to_string();
        if idle_keys.is_none() {
            text = without_section(&text, "IDLE");
        }
        if drag_key.is_none() {
            text = without_section(&text, "DRAG");
        }
        let managers = FILE_MANAGER_CLASSES
            .iter()
            .chain(["org.kde.krusader", "org.xfce.thunar"].iter())
            .map(|class| format!("[{}] = true", lua_string(class)))
            .collect::<Vec<_>>()
            .join(", ");
        text.lines()
            .filter(|line| !matches!(line.trim_end(), "-- FLIP:IDLE" | "-- FLIP:DRAG" | "-- FLIP:END"))
            .map(|line| format!("{line}\n"))
            .collect::<String>()
            .replace("{{FILE_MANAGERS}}", &managers)
            .replace("{{IDLE_KEYS}}", &lua_string(idle_keys.unwrap_or_default()))
            .replace("{{DRAG_KEY}}", &lua_string(drag_key.unwrap_or_default()))
            .replace(
                "{{WHEEL_COMMAND}}",
                &lua_string(&format!("{} wheel", shell_quote(&exe.to_string_lossy()))),
            )
    }

    /// True when a file of the user's own runs `flip wheel` from a live line.
    fn binds_wheel(text: &str) -> bool {
        text.lines().map(str::trim).any(|line| {
            !line.starts_with("--")
                && line.contains("bind")
                && line.contains("flip")
                && line.contains(" wheel")
        })
    }

    fn user_binds_wheel(config_dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(config_dir) else {
            return false;
        };
        entries.flatten().map(|e| e.path()).any(|path| {
            path.extension().is_some_and(|ext| ext == "lua")
                && path.file_name().is_some_and(|name| name != MODULE_NAME)
                && fs::read_to_string(&path).is_ok_and(|text| binds_wheel(&text))
        })
    }

    /// The description of a bind already on the shortcut, unless it is FLIP's.
    pub fn shortcut_owner(binds: &Value, shortcut: &IdleShortcut) -> Option<String> {
        let key = shortcut.key.to_ascii_uppercase();
        binds.as_array()?.iter().find_map(|bind| {
            let same = bind["modmask"].as_i64() == Some(modmask(shortcut))
                && bind["submap"].as_str().unwrap_or("").is_empty()
                && bind["key"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(&key));
            let description = bind["description"].as_str().unwrap_or("").trim();
            if !same || description.starts_with("FLIP") {
                return None;
            }
            Some(if description.is_empty() { "another shortcut" } else { description }.to_string())
        })
    }

    fn has_bind(binds: &Value, description: &str) -> bool {
        binds
            .as_array()
            .is_some_and(|all| all.iter().any(|b| b["description"].as_str() == Some(description)))
    }

    fn hyprctl(args: &[&str]) -> Option<String> {
        run_hyprctl_capture(&find_tool("hyprctl")?, args)
    }

    fn current_binds() -> Value {
        hyprctl(&["binds", "-j"])
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null)
    }

    fn config_errors() -> String {
        hyprctl(&["configerrors"]).unwrap_or_default().trim().to_string()
    }

    fn config_file() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| dirs::home_dir().map(|home| home.join(".config")))?;
        let path = base.join("hypr").join("hyprland.lua");
        path.is_file().then_some(path)
    }

    /// The path to put in the config: the AppImage itself rather than its
    /// temporary mount, otherwise this executable.
    fn wheel_executable() -> Result<PathBuf, String> {
        if let Some(image) = std::env::var_os("APPIMAGE").map(PathBuf::from) {
            if image.is_file() {
                return Ok(image);
            }
        }
        std::env::current_exe().map_err(|e| format!("Could not locate the FLIP executable: {e}"))
    }

    /// Replaces a file's content in place of the file itself, so a dotfiles
    /// symlink stays a symlink and the permissions are kept.
    fn write_file(path: &Path, text: &str) -> Result<(), String> {
        let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mode = fs::metadata(&target).ok().map(|m| m.permissions());
        let tmp = target.with_extension(format!("flip-{}.tmp", std::process::id()));
        let result = fs::write(&tmp, text)
            .and_then(|()| mode.map_or(Ok(()), |mode| fs::set_permissions(&tmp, mode)))
            .and_then(|()| fs::rename(&tmp, &target));
        result.map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Could not write `{}`: {e}", path.display())
        })
    }

    fn back_up(config: &Path) -> Result<PathBuf, String> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let backup = config.with_file_name(format!("hyprland.lua.bak.{stamp}"));
        fs::copy(config, &backup)
            .map_err(|e| format!("Could not back up `{}`: {e}", config.display()))?;
        Ok(backup)
    }

    /// `~/.config/...` instead of the full path, for the interface.
    fn display_path(path: &Path) -> String {
        dirs::home_dir()
            .and_then(|home| Some(format!("~/{}", path.strip_prefix(home).ok()?.display())))
            .unwrap_or_else(|| path.display().to_string())
    }

    struct Plan {
        module: String,
        expected: Vec<&'static str>,
    }

    fn plan(prefs: &AppPreferences, config_dir: &Path, binds: &Value) -> Result<Plan, String> {
        let idle = IdleShortcut::parse(&prefs.idle_shortcut).map_err(|e| e.to_string())?;
        let free = !user_binds_wheel(config_dir) && shortcut_owner(binds, &idle).is_none();
        let idle_keys = free.then(|| idle_bind_keys(&idle));
        let drag_key = drag_bind_key(&prefs.drag_trigger);
        let mut expected = Vec::new();
        if idle_keys.is_some() {
            expected.push(IDLE_DESCRIPTION);
        }
        if drag_key.is_some() {
            expected.push(DRAG_DESCRIPTION);
        }
        let module = render_module(&wheel_executable()?, idle_keys.as_deref(), drag_key.as_deref());
        Ok(Plan { module, expected })
    }

    pub fn hyprland_setup_status(prefs: &AppPreferences) -> HyprlandSetupStatus {
        if !crate::host::linux_session::detect_linux_session().is_hyprland() {
            return HyprlandSetupStatus::default();
        }
        let Some(config) = config_file() else {
            return HyprlandSetupStatus::default();
        };
        let dir = config.parent().unwrap_or(&config);
        let installed = dir.join(MODULE_NAME).is_file()
            && fs::read_to_string(&config).is_ok_and(|text| has_hook(&text));
        let own_shortcut = user_binds_wheel(dir);
        let shortcut_taken_by = if own_shortcut {
            None
        } else {
            IdleShortcut::parse(&prefs.idle_shortcut)
                .ok()
                .and_then(|idle| shortcut_owner(&current_binds(), &idle))
        };
        let complete = installed && in_place(prefs, dir);
        HyprlandSetupStatus {
            available: true,
            installed,
            complete,
            own_shortcut,
            shortcut_taken_by,
            drag_key_unsupported: drag_bind_key(&prefs.drag_trigger).is_none(),
            config_path: Some(display_path(&config)),
            backup_path: None,
        }
    }

    /// What `installed` cannot tell: an old FLIP path or shortcut in `flip.lua`,
    /// binds Hyprland did not load, a menu that was removed.
    fn in_place(prefs: &AppPreferences, config_dir: &Path) -> bool {
        let binds = current_binds();
        plan(prefs, config_dir, &binds).is_ok_and(|plan| {
            plan.expected.iter().all(|description| has_bind(&binds, description))
                && fs::read_to_string(config_dir.join(MODULE_NAME))
                    .is_ok_and(|text| text == plan.module)
        }) && crate::core::quick_actions::linux_menus_in_place()
    }

    /// Waits for the reloaded configuration to offer FLIP's binds.
    fn reload_and_check(expected: &[&str], errors_before: &str) -> Result<(), String> {
        hyprctl(&["reload"]);
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            let binds = current_binds();
            if expected.iter().all(|description| has_bind(&binds, description)) {
                let errors = config_errors();
                if errors.is_empty() || errors == errors_before {
                    return Ok(());
                }
                return Err(format!("Hyprland reported: {errors}"));
            }
        }
        Err("Hyprland did not load FLIP's shortcuts".to_string())
    }

    pub fn install_hyprland_setup(prefs: &AppPreferences) -> Result<HyprlandSetupStatus, String> {
        if !hyprland_setup_status(prefs).available {
            return Err("No Hyprland Lua configuration was found.".to_string());
        }
        let config = config_file().ok_or("No Hyprland Lua configuration was found.")?;
        let dir = config.parent().unwrap_or(&config).to_path_buf();
        let module = dir.join(MODULE_NAME);
        let original = fs::read_to_string(&config)
            .map_err(|e| format!("Could not read `{}`: {e}", config.display()))?;
        let previous_module = fs::read_to_string(&module).ok();
        if previous_module.is_some() && !has_hook(&original) {
            return Err(format!(
                "`{}` already exists and was not set up by FLIP. Rename it and try again.",
                module.display()
            ));
        }

        let plan = plan(prefs, &dir, &current_binds())?;
        let errors_before = config_errors();
        let updated = add_hook(&original, &module);
        let backup = if updated == original { None } else { Some(back_up(&config)?) };

        let applied = write_file(&module, &plan.module)
            .and_then(|()| if updated == original { Ok(()) } else { write_file(&config, &updated) })
            .and_then(|()| reload_and_check(&plan.expected, &errors_before));
        if let Err(reason) = applied {
            // The copy is only worth keeping if the original could not go back.
            if write_file(&config, &original).is_ok() {
                let _ = backup.as_ref().map(fs::remove_file);
            }
            let _ = match &previous_module {
                Some(text) => write_file(&module, text),
                None => fs::remove_file(&module).map_err(|e| e.to_string()),
            };
            hyprctl(&["reload"]);
            log_event("hyprland.setup_failed", Some(json!({ "reason": reason })));
            return Err(format!("{reason}. Your configuration was put back as it was."));
        }

        log_event("hyprland.setup_installed", Some(json!({ "binds": plan.expected })));
        Ok(HyprlandSetupStatus {
            backup_path: backup.as_deref().map(display_path),
            ..hyprland_setup_status(prefs)
        })
    }

    pub fn uninstall_hyprland_setup(prefs: &AppPreferences) -> Result<HyprlandSetupStatus, String> {
        let config = config_file().ok_or("No Hyprland Lua configuration was found.")?;
        let original = fs::read_to_string(&config)
            .map_err(|e| format!("Could not read `{}`: {e}", config.display()))?;
        let mut backup = None;
        if has_hook(&original) {
            backup = Some(back_up(&config)?);
            write_file(&config, &remove_hook(&original))?;
            let _ = fs::remove_file(config.with_file_name(MODULE_NAME));
            hyprctl(&["reload"]);
            log_event("hyprland.setup_removed", None);
        }
        Ok(HyprlandSetupStatus {
            backup_path: backup.as_deref().map(display_path),
            ..hyprland_setup_status(prefs)
        })
    }

    /// Rewrites FLIP's file after a shortcut change, if the setup is in place.
    pub fn refresh_hyprland_setup(prefs: &AppPreferences) {
        if !hyprland_setup_status(prefs).installed {
            return;
        }
        if let Err(reason) = install_hyprland_setup(prefs) {
            log_event("hyprland.setup_refresh_failed", Some(json!({ "reason": reason })));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn shortcut(raw: &str) -> IdleShortcut {
            IdleShortcut::parse(raw).unwrap()
        }

        #[test]
        fn shortcuts_become_hyprland_keys() {
            assert_eq!(idle_bind_keys(&shortcut("Option+Shift+Space")), "ALT + SHIFT + SPACE");
            assert_eq!(idle_bind_keys(&shortcut("Super+Ctrl+k")), "SUPER + CTRL + K");
            assert_eq!(drag_bind_key("Down").as_deref(), Some("DOWN"));
            assert_eq!(drag_bind_key("F8").as_deref(), Some("F8"));
            assert_eq!(drag_bind_key("Option"), None);
        }

        #[test]
        fn hook_is_added_once_and_removed_without_a_trace() {
            let module = Path::new("/home/demo/.config/hypr/flip.lua");
            for original in ["require(\"hypr.bindings\")\n", "-- a\n\nlocal x = 1\n\n", ""] {
                let once = add_hook(original, module);
                assert!(once.contains("pcall(dofile, \"/home/demo/.config/hypr/flip.lua\")"));
                assert_eq!(add_hook(&once, module), once);
                assert_eq!(remove_hook(&once), original);
            }
            assert_eq!(remove_hook("nothing here"), "nothing here");
        }

        #[test]
        fn module_leaves_no_placeholder_and_drops_what_is_not_wanted() {
            let exe = Path::new("/home/demo/My Apps/flip");
            let full = render_module(exe, Some("ALT + SHIFT + SPACE"), Some("DOWN"));
            assert!(!full.contains("{{") && !full.contains("FLIP:"));
            assert!(full.contains("local wheel = \"'/home/demo/My Apps/flip' wheel\""));
            assert!(full.contains("[\"folio\"] = true"));
            let drag_only = render_module(exe, None, Some("DOWN"));
            assert!(!drag_only.contains("description = \"FLIP wheel\" "));
            assert!(drag_only.contains(DRAG_DESCRIPTION));
            let idle_only = render_module(exe, Some("F8"), None);
            assert!(!idle_only.contains("mouse:272") && idle_only.contains("\"F8\""));
        }

        #[test]
        fn an_existing_wheel_bind_is_recognised() {
            assert!(binds_wheel(r#"o.bind("ALT + SHIFT + SPACE", "FLIP wheel", "~/.local/bin/flip wheel")"#));
            assert!(!binds_wheel(r#"-- o.bind("ALT + SHIFT + SPACE", "FLIP wheel", "flip wheel")"#));
            assert!(!binds_wheel(r#"o.rebind("SUPER + SPACE", "FLIP", "~/.local/bin/flip")"#));
        }

        #[test]
        fn a_shortcut_used_by_something_else_is_named() {
            let binds = json!([
                { "modmask": 9, "key": "SPACE", "submap": "", "description": "Input method" },
                { "modmask": 8, "key": "tab", "submap": "", "description": "" },
                { "modmask": 64, "key": "K", "submap": "", "description": "FLIP wheel" },
            ]);
            let owner = |raw| shortcut_owner(&binds, &shortcut(raw));
            assert_eq!(owner("Alt+Shift+Space").as_deref(), Some("Input method"));
            assert_eq!(owner("Alt+Tab").as_deref(), Some("another shortcut"));
            assert_eq!(owner("Super+K"), None);
            assert_eq!(owner("Alt+Space"), None);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod other {
    use super::HyprlandSetupStatus;
    use crate::core::preferences::AppPreferences;

    pub fn hyprland_setup_status(_: &AppPreferences) -> HyprlandSetupStatus {
        HyprlandSetupStatus::default()
    }

    pub fn install_hyprland_setup(_: &AppPreferences) -> Result<HyprlandSetupStatus, String> {
        Err("Hyprland setup is only available on Linux.".to_string())
    }

    pub fn uninstall_hyprland_setup(_: &AppPreferences) -> Result<HyprlandSetupStatus, String> {
        Err("Hyprland setup is only available on Linux.".to_string())
    }

    pub fn refresh_hyprland_setup(_: &AppPreferences) {}
}

#[cfg(not(target_os = "linux"))]
pub use other::*;
