use crate::core::logging::log_event;
use crate::core::preferences::AppPreferences;
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(target_os = "macos")]
pub const LAUNCH_AGENT_LABEL: &str = "com.thetinyfoundry.flip.mac";
#[cfg(target_os = "macos")]
pub const LAUNCH_AGENT_PLIST_NAME: &str = "com.thetinyfoundry.flip.mac.plist";
#[cfg(target_os = "macos")]
pub const APPLICATIONS_FLIP_EXE: &str = "/Applications/FLIP.app/Contents/MacOS/flip";
#[cfg(target_os = "linux")]
pub const DESKTOP_AUTOSTART_NAME: &str = "flip.desktop";
pub const LOGIN_ITEM_ARG: &str = "--login-item";

pub struct GuiInstanceLock {
    _file: File,
}

#[cfg(target_os = "macos")]
pub fn default_launch_agents_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Library")
        .join("LaunchAgents")
}

#[cfg(target_os = "macos")]
pub fn launch_agent_plist_path(dir: &Path) -> PathBuf {
    dir.join(LAUNCH_AGENT_PLIST_NAME)
}

#[cfg(target_os = "macos")]
pub fn resolve_launch_executable(current_exe: Option<&Path>, applications_exe: &Path) -> PathBuf {
    if let Some(exe) = current_exe {
        if exe.is_file() {
            let s = exe.to_string_lossy();
            if s.contains(".app/Contents/MacOS/") {
                return exe.to_path_buf();
            }
            if applications_exe.is_file() {
                return applications_exe.to_path_buf();
            }
            return exe.to_path_buf();
        }
    }
    applications_exe.to_path_buf()
}

#[cfg(target_os = "macos")]
pub fn current_launch_executable() -> PathBuf {
    let cur = std::env::current_exe().ok().map(|p| {
        if p.to_string_lossy().contains(".app/Contents/MacOS/") {
            p
        } else {
            fs::canonicalize(&p).unwrap_or(p)
        }
    });
    resolve_launch_executable(cur.as_deref(), Path::new(APPLICATIONS_FLIP_EXE))
}

#[cfg(target_os = "macos")]
pub fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(target_os = "macos")]
pub fn render_launch_agent_plist(exe_path: &Path) -> String {
    let escaped_exe = xml_escape(&exe_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LAUNCH_AGENT_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{escaped_exe}</string>
		<string>{LOGIN_ITEM_ARG}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
pub fn is_launch_at_login_enabled_in_dir(dir: &Path) -> bool {
    let plist_path = launch_agent_plist_path(dir);
    if !plist_path.is_file() {
        return false;
    }
    fs::read_to_string(&plist_path)
        .map(|s| !s.trim().is_empty() && s.contains(LAUNCH_AGENT_LABEL))
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
pub fn is_launch_at_login_enabled() -> bool {
    is_launch_at_login_enabled_in_dir(&default_launch_agents_dir())
}

#[cfg(target_os = "macos")]
pub fn sync_preferences_with_launch_agent_in_dir(prefs: &mut AppPreferences, dir: &Path) -> bool {
    let enabled = is_launch_at_login_enabled_in_dir(dir);
    prefs.launch_at_login = enabled;
    enabled
}

#[cfg(target_os = "macos")]
pub fn sync_preferences_with_launch_agent(prefs: &mut AppPreferences) -> bool {
    sync_preferences_with_launch_agent_in_dir(prefs, &default_launch_agents_dir())
}

#[cfg(target_os = "macos")]
fn current_gui_domain() -> String {
    let uid = unsafe { libc::geteuid() };
    format!("gui/{uid}")
}

#[cfg(target_os = "macos")]
fn is_running_under_own_launch_agent() -> bool {
    std::env::var("XPC_SERVICE_NAME")
        .map(|val| val == LAUNCH_AGENT_LABEL)
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn run_launchctl_bounded(args: &[String]) -> Result<(), String> {
    let launchctl = Path::new("/bin/launchctl");
    if !launchctl.is_file() {
        return Err("/bin/launchctl not available".to_string());
    }
    let mut cmd = Command::new(launchctl);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn launchctl: {e}"))?;
    let start = Instant::now();
    let timeout = Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!("launchctl exited with {:?}", status.code()));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("launchctl timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("launchctl wait error: {e}"));
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn launchctl_bootout_best_effort(plist_path: &Path) {
    if is_running_under_own_launch_agent() {
        // Avoid sending SIGTERM to ourselves if this process was started by our own LaunchAgent.
        return;
    }
    let domain = current_gui_domain();
    let target = format!("{domain}/{LAUNCH_AGENT_LABEL}");
    if run_launchctl_bounded(&["bootout".to_string(), target]).is_err() {
        let _ = run_launchctl_bounded(&[
            "bootout".to_string(),
            domain,
            plist_path.to_string_lossy().into_owned(),
        ]);
    }
}

#[cfg(target_os = "macos")]
fn launchctl_bootstrap_best_effort(plist_path: &Path) {
    let domain = current_gui_domain();
    let plist_str = plist_path.to_string_lossy().into_owned();
    if let Err(err) = run_launchctl_bounded(&["bootstrap".to_string(), domain, plist_str]) {
        log_event(
            "startup.launchctl.bootstrap_skipped",
            Some(json!({ "reason": err })),
        );
    }
}

#[cfg(target_os = "macos")]
pub fn set_launch_at_login_in_dir(
    dir: &Path,
    enabled: bool,
    exe_override: Option<&Path>,
    run_launchctl: bool,
) -> io::Result<bool> {
    let plist_path = launch_agent_plist_path(dir);
    if enabled {
        fs::create_dir_all(dir)?;
        let exe = exe_override
            .map(Path::to_path_buf)
            .unwrap_or_else(current_launch_executable);
        let content = render_launch_agent_plist(&exe);

        let temp = dir.join(format!(
            "{}.{}.tmp",
            LAUNCH_AGENT_PLIST_NAME,
            Uuid::new_v4().simple()
        ));
        if let Err(e) = fs::write(&temp, content.as_bytes()) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&temp, &plist_path) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }

        if run_launchctl {
            launchctl_bootout_best_effort(&plist_path);
            launchctl_bootstrap_best_effort(&plist_path);
        }
        log_event(
            "startup.launch_agent.enabled",
            Some(json!({ "plist": plist_path.to_string_lossy(), "exe": exe.to_string_lossy() })),
        );
        Ok(true)
    } else {
        if run_launchctl {
            launchctl_bootout_best_effort(&plist_path);
        }
        if fs::symlink_metadata(&plist_path).is_ok() {
            fs::remove_file(&plist_path)?;
        }
        log_event(
            "startup.launch_agent.disabled",
            Some(json!({ "plist": plist_path.to_string_lossy() })),
        );
        Ok(false)
    }
}

#[cfg(target_os = "macos")]
pub fn set_launch_at_login(enabled: bool) -> Result<bool, String> {
    set_launch_at_login_in_dir(&default_launch_agents_dir(), enabled, None, true)
        .map_err(|e| format!("Failed to update LaunchAgent: {e}"))
}

#[cfg(target_os = "linux")]
pub fn default_autostart_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(".config")
        })
        .join("autostart")
}

#[cfg(target_os = "linux")]
pub fn autostart_desktop_path(dir: &Path) -> PathBuf {
    dir.join(DESKTOP_AUTOSTART_NAME)
}

#[cfg(target_os = "linux")]
pub fn current_launch_executable() -> PathBuf {
    if let Ok(cur) = std::env::current_exe() {
        let resolved = fs::canonicalize(&cur).unwrap_or(cur);
        if resolved.is_file() {
            return resolved;
        }
    }
    for candidate in ["/usr/bin/flip", "/usr/local/bin/flip"] {
        let p = Path::new(candidate);
        if p.is_file() {
            return p.to_path_buf();
        }
    }
    PathBuf::from("flip")
}

#[cfg(target_os = "linux")]
fn desktop_exec_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '"' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(target_os = "linux")]
pub fn render_autostart_desktop(exe_path: &Path) -> String {
    let escaped_exe = desktop_exec_escape(&exe_path.to_string_lossy());
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Version=1.0\n\
Name=FLIP\n\
Comment=Fast Local Instant Processor\n\
Exec=\"{escaped_exe}\" {LOGIN_ITEM_ARG}\n\
Icon=flip\n\
Terminal=false\n\
Categories=Utility;\n\
StartupNotify=false\n\
X-GNOME-Autostart-enabled=true\n\
Hidden=false\n"
    )
}

#[cfg(target_os = "linux")]
pub fn is_launch_at_login_enabled_in_dir(dir: &Path) -> bool {
    let desktop_path = autostart_desktop_path(dir);
    if !desktop_path.is_file() {
        return false;
    }
    fs::read_to_string(&desktop_path)
        .map(|s| {
            !s.trim().is_empty()
                && s.contains("[Desktop Entry]")
                && s.contains("Exec=")
                && !s.lines().any(|line| {
                    line.trim() == "Hidden=true" || line.trim() == "X-GNOME-Autostart-enabled=false"
                })
        })
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
pub fn is_launch_at_login_enabled() -> bool {
    is_launch_at_login_enabled_in_dir(&default_autostart_dir())
}

#[cfg(target_os = "linux")]
pub fn sync_preferences_with_launch_agent_in_dir(prefs: &mut AppPreferences, dir: &Path) -> bool {
    let enabled = is_launch_at_login_enabled_in_dir(dir);
    prefs.launch_at_login = enabled;
    enabled
}

#[cfg(target_os = "linux")]
pub fn sync_preferences_with_launch_agent(prefs: &mut AppPreferences) -> bool {
    sync_preferences_with_launch_agent_in_dir(prefs, &default_autostart_dir())
}

#[cfg(target_os = "linux")]
pub fn set_launch_at_login_in_dir(
    dir: &Path,
    enabled: bool,
    exe_override: Option<&Path>,
) -> io::Result<bool> {
    let desktop_path = autostart_desktop_path(dir);
    if enabled {
        fs::create_dir_all(dir)?;
        let exe = exe_override
            .map(Path::to_path_buf)
            .unwrap_or_else(current_launch_executable);
        let content = render_autostart_desktop(&exe);

        let temp = dir.join(format!(
            "{}.{}.tmp",
            DESKTOP_AUTOSTART_NAME,
            Uuid::new_v4().simple()
        ));
        if let Err(e) = fs::write(&temp, content.as_bytes()) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&temp, &desktop_path) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }

        log_event(
            "startup.autostart.enabled",
            Some(
                json!({ "desktop": desktop_path.to_string_lossy(), "exe": exe.to_string_lossy() }),
            ),
        );
        Ok(true)
    } else {
        if fs::symlink_metadata(&desktop_path).is_ok() {
            fs::remove_file(&desktop_path)?;
        }
        log_event(
            "startup.autostart.disabled",
            Some(json!({ "desktop": desktop_path.to_string_lossy() })),
        );
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
pub fn set_launch_at_login(enabled: bool) -> Result<bool, String> {
    set_launch_at_login_in_dir(&default_autostart_dir(), enabled, None)
        .map_err(|e| format!("Failed to update XDG autostart entry: {e}"))
}

pub fn gui_lock_path() -> PathBuf {
    AppPreferences::runtime_dir().join("gui.lock")
}

pub fn try_acquire_gui_lock_at(lock_path: &Path) -> Option<GuiInstanceLock> {
    if let Some(parent) = lock_path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return None;
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(GuiInstanceLock { _file: file })
    } else {
        None
    }
}

pub fn acquire_gui_lock() -> Option<GuiInstanceLock> {
    try_acquire_gui_lock_at(&gui_lock_path())
}

pub fn is_gui_instance_running_at(lock_path: &Path) -> bool {
    if !lock_path.exists() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).write(true).open(lock_path) else {
        return false;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        false
    } else {
        true
    }
}

pub fn is_gui_instance_running() -> bool {
    is_gui_instance_running_at(&gui_lock_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_agent_write_sync_and_remove_in_temp_dir() {
        let dir = tempdir().unwrap();
        let agents_dir = dir.path().join("LaunchAgents");

        assert!(!is_launch_at_login_enabled_in_dir(&agents_dir));

        let fake_exe = dir.path().join("FLIP & Tools.app/Contents/MacOS/flip");
        fs::create_dir_all(fake_exe.parent().unwrap()).unwrap();
        fs::write(&fake_exe, b"binary").unwrap();

        let enabled =
            set_launch_at_login_in_dir(&agents_dir, true, Some(&fake_exe), false).unwrap();
        assert!(enabled);
        assert!(is_launch_at_login_enabled_in_dir(&agents_dir));

        let plist_path = launch_agent_plist_path(&agents_dir);
        assert!(plist_path.is_file());
        let raw = fs::read_to_string(&plist_path).unwrap();
        assert!(raw.contains(LAUNCH_AGENT_LABEL));
        assert!(raw.contains("FLIP &amp; Tools.app/Contents/MacOS/flip"));
        assert!(raw.contains("<key>RunAtLoad</key>"));
        assert!(raw.contains("<true/>"));

        if Path::new("/usr/bin/plutil").is_file() {
            let status = Command::new("/usr/bin/plutil")
                .arg("-lint")
                .arg(&plist_path)
                .status()
                .unwrap();
            assert!(status.success(), "LaunchAgent plist failed plutil -lint");
        }

        let mut prefs = AppPreferences::default();
        assert!(!prefs.launch_at_login);
        sync_preferences_with_launch_agent_in_dir(&mut prefs, &agents_dir);
        assert!(prefs.launch_at_login);

        let disabled = set_launch_at_login_in_dir(&agents_dir, false, None, false).unwrap();
        assert!(!disabled);
        assert!(!plist_path.exists());
        assert!(!is_launch_at_login_enabled_in_dir(&agents_dir));

        sync_preferences_with_launch_agent_in_dir(&mut prefs, &agents_dir);
        assert!(!prefs.launch_at_login);

        // Idempotent disable when plist already absent must succeed cleanly
        assert!(!set_launch_at_login_in_dir(&agents_dir, false, None, false).unwrap());

        // Empty/foreign plist is treated as disabled
        fs::create_dir_all(&agents_dir).unwrap();
        fs::write(&plist_path, b"").unwrap();
        assert!(!is_launch_at_login_enabled_in_dir(&agents_dir));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resolve_launch_executable_prefers_app_bundle_or_applications_install() {
        let dir = tempdir().unwrap();
        let app_exe = dir.path().join("Custom/FLIP.app/Contents/MacOS/flip");
        let system_app_exe = dir.path().join("Applications/FLIP.app/Contents/MacOS/flip");
        let dev_exe = dir.path().join("target/debug/flip");

        fs::create_dir_all(app_exe.parent().unwrap()).unwrap();
        fs::create_dir_all(system_app_exe.parent().unwrap()).unwrap();
        fs::create_dir_all(dev_exe.parent().unwrap()).unwrap();
        fs::write(&app_exe, b"1").unwrap();
        fs::write(&system_app_exe, b"2").unwrap();
        fs::write(&dev_exe, b"3").unwrap();

        assert_eq!(
            resolve_launch_executable(Some(&app_exe), &system_app_exe),
            app_exe
        );
        assert_eq!(
            resolve_launch_executable(Some(&dev_exe), &system_app_exe),
            system_app_exe
        );

        let missing_system = dir.path().join("Missing/FLIP.app/Contents/MacOS/flip");
        assert_eq!(
            resolve_launch_executable(Some(&dev_exe), &missing_system),
            dev_exe
        );
        assert_eq!(
            resolve_launch_executable(None, &missing_system),
            missing_system
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn autostart_desktop_write_sync_and_remove_in_temp_dir() {
        let dir = tempdir().unwrap();
        let autostart_dir = dir.path().join("autostart");

        assert!(!is_launch_at_login_enabled_in_dir(&autostart_dir));

        let fake_exe = dir.path().join("My FLIP/flip");
        fs::create_dir_all(fake_exe.parent().unwrap()).unwrap();
        fs::write(&fake_exe, b"binary").unwrap();

        let enabled = set_launch_at_login_in_dir(&autostart_dir, true, Some(&fake_exe)).unwrap();
        assert!(enabled);
        assert!(is_launch_at_login_enabled_in_dir(&autostart_dir));

        let desktop_path = autostart_desktop_path(&autostart_dir);
        assert!(desktop_path.is_file());
        let raw = fs::read_to_string(&desktop_path).unwrap();
        assert!(raw.contains("[Desktop Entry]"));
        assert!(raw.contains("Type=Application"));
        assert!(raw.contains("Name=FLIP"));
        assert!(raw.contains("X-GNOME-Autostart-enabled=true"));
        assert!(raw.contains("Hidden=false"));
        assert!(raw.contains(&format!("Exec=\"{}\" --login-item", fake_exe.display())));

        let mut prefs = AppPreferences::default();
        assert!(!prefs.launch_at_login);
        sync_preferences_with_launch_agent_in_dir(&mut prefs, &autostart_dir);
        assert!(prefs.launch_at_login);

        let disabled = set_launch_at_login_in_dir(&autostart_dir, false, None).unwrap();
        assert!(!disabled);
        assert!(!desktop_path.exists());
        assert!(!is_launch_at_login_enabled_in_dir(&autostart_dir));

        sync_preferences_with_launch_agent_in_dir(&mut prefs, &autostart_dir);
        assert!(!prefs.launch_at_login);

        // Idempotent disable when desktop entry is absent succeeds cleanly
        assert!(!set_launch_at_login_in_dir(&autostart_dir, false, None).unwrap());

        // Hidden=true or empty desktop file is treated as disabled
        fs::create_dir_all(&autostart_dir).unwrap();
        fs::write(&desktop_path, b"[Desktop Entry]\nExec=flip\nHidden=true\n").unwrap();
        assert!(!is_launch_at_login_enabled_in_dir(&autostart_dir));
    }

    #[test]
    fn gui_instance_flock_prevents_duplicate_and_releases_on_drop() {
        let dir = tempdir().unwrap();
        let lock_file = dir.path().join("gui.lock");
        assert!(!is_gui_instance_running_at(&lock_file));

        let guard = try_acquire_gui_lock_at(&lock_file).expect("first lock must succeed");
        assert!(is_gui_instance_running_at(&lock_file));
        assert!(try_acquire_gui_lock_at(&lock_file).is_none());

        drop(guard);
        assert!(!is_gui_instance_running_at(&lock_file));
        assert!(try_acquire_gui_lock_at(&lock_file).is_some());
    }
}
