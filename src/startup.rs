use std::os::windows::process::CommandExt;
use std::path::Path;
use std::time::{Duration, Instant};
use parking_lot::Mutex;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

const CREATE_NO_WINDOW: u32 = 0x08000000;
static CACHED_TASK_STATUS: Mutex<Option<(Instant, StartupTaskStatus)>> = Mutex::new(None);
const TASK_STATUS_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StartupTaskStatus {
    pub is_installed: bool,
    pub is_enabled: bool,
    pub is_highest_privilege: bool,
    pub registered_command: Option<String>,
    pub path_matches_current_exe: bool,
    pub exe_exists: bool,
}

/// Returns `true` if the current running Wintil process has an elevated (Administrator) token.
pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Invalidate any cached status so the next query reads fresh from Task Scheduler.
pub fn invalidate_task_status_cache() {
    *CACHED_TASK_STATUS.lock() = None;
}

/// Queries Windows Task Scheduler for the "Wintil" task status via XML definition.
/// Caches the result in memory for 5 seconds to eliminate subprocess lag on hover/paint.
pub fn query_task_status() -> StartupTaskStatus {
    let mut cache = CACHED_TASK_STATUS.lock();
    if let Some((instant, ref status)) = *cache {
        if instant.elapsed() < TASK_STATUS_CACHE_TTL {
            return status.clone();
        }
    }

    let mut cmd = std::process::Command::new("schtasks.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["/query", "/tn", "Wintil", "/xml"]);

    let status = match cmd.output() {
        Ok(out) if out.status.success() => {
            let xml = String::from_utf8_lossy(&out.stdout);
            parse_task_xml(&xml)
        }
        _ => StartupTaskStatus::default(),
    };

    *cache = Some((Instant::now(), status.clone()));
    status
}

/// Extracts the executable path inside `<Command>...</Command>` from a Task Scheduler XML definition.
pub fn extract_command_path(xml: &str) -> Option<String> {
    let start_tag = "<Command>";
    let end_tag = "</Command>";
    let start_idx = xml.find(start_tag)? + start_tag.len();
    let rest = &xml[start_idx..];
    let end_idx = rest.find(end_tag)?;
    let raw = rest[..end_idx].trim();
    if raw.is_empty() {
        return None;
    }
    let unescaped = raw
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    let stripped = unescaped.trim().trim_matches('"').trim();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

/// Normalizes a Windows path for case-insensitive equivalence comparisons.
fn normalize_windows_path(path: &str) -> String {
    let trimmed = path.trim().trim_matches('"').trim();
    let without_verbatim = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    without_verbatim
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// Returns `true` if two Windows executable paths refer to the same filesystem location.
pub fn paths_equivalent(a: &str, b: &str) -> bool {
    let na = normalize_windows_path(a);
    let nb = normalize_windows_path(b);
    !na.is_empty() && na == nb
}

pub fn parse_task_xml(xml: &str) -> StartupTaskStatus {
    let current_exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    parse_task_xml_for_exe(xml, current_exe.as_deref())
}

pub fn parse_task_xml_for_exe(xml: &str, current_exe: Option<&str>) -> StartupTaskStatus {
    let is_installed = xml.contains("<Task");
    let is_enabled = is_installed && !xml.contains("<Enabled>false</Enabled>");
    let is_highest_privilege = xml.contains("<RunLevel>HighestAvailable</RunLevel>");
    let registered_command = if is_installed {
        extract_command_path(xml)
    } else {
        None
    };
    let path_matches_current_exe = match (registered_command.as_deref(), current_exe) {
        (Some(cmd), Some(exe)) => paths_equivalent(cmd, exe),
        _ => false,
    };
    let exe_exists = registered_command
        .as_deref()
        .map(|cmd| Path::new(cmd).exists())
        .unwrap_or(false);

    StartupTaskStatus {
        is_installed,
        is_enabled,
        is_highest_privilege,
        registered_command,
        path_matches_current_exe,
        exe_exists,
    }
}

/// Returns `true` if an installed task XML is missing battery/idle persistence settings.
pub fn task_xml_needs_power_fix(xml: &str) -> bool {
    if !xml.contains("<Task") {
        return false;
    }
    !xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>")
        || !xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>")
        || !xml.contains("<StopOnIdleEnd>false</StopOnIdleEnd>")
        || !xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>")
}

/// Audits the installed "Wintil" startup task against the running binary and persistence policy.
/// If the task is enabled and either its `<Command>` path no longer matches `current_exe()`
/// (e.g., after moving or reorganizing the filesystem) or its battery/idle persistence flags
/// are restrictive, automatically updates the task to point to the current executable.
/// Returns `true` if an update was attempted.
pub fn audit_and_sync_startup_task(allow_uac_prompt: bool) -> bool {
    let mut cmd = std::process::Command::new("schtasks.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["/query", "/tn", "Wintil", "/xml"]);

    if let Ok(out) = cmd.output() {
        if out.status.success() {
            let xml = String::from_utf8_lossy(&out.stdout);
            let status = parse_task_xml(&xml);
            if status.is_installed && status.is_enabled {
                let needs_power_fix = task_xml_needs_power_fix(&xml);
                let needs_path_fix = !status.path_matches_current_exe;
                if needs_power_fix || needs_path_fix {
                    let current_exe = std::env::current_exe()
                        .ok()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default();
                    crate::sentry::log_event(
                        "INFO",
                        "startup",
                        &format!(
                            "Auditing startup task (needs_path_fix={}, needs_power_fix={}, registered={:?}, current={:?})",
                            needs_path_fix,
                            needs_power_fix,
                            status.registered_command,
                            current_exe
                        ),
                        None,
                    );
                    create_or_update_task_internal(status.is_highest_privilege, allow_uac_prompt);
                    return true;
                }
            }
        }
    }
    false
}

/// Backwards-compatible entry point invoked on startup.
pub fn ensure_persistent_task_if_needed() {
    let _ = audit_and_sync_startup_task(false);
}

/// Toggles the "Wintil" startup task on or off in Task Scheduler.
/// If the task is enabled but points to a stale executable path, repairs the path instead of disabling.
/// When re-enabling a disabled task, rewrites the XML so the current executable path is guaranteed accurate.
pub fn toggle_task() {
    invalidate_task_status_cache();
    let status = query_task_status();
    if status.is_installed {
        if status.is_enabled {
            if !status.path_matches_current_exe {
                create_or_update_task(status.is_highest_privilege);
            } else {
                let mut cmd = std::process::Command::new("schtasks.exe");
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd.args(["/change", "/tn", "Wintil", "/disable"]);
                let _ = cmd.output();
            }
        } else {
            create_or_update_task(status.is_highest_privilege);
        }
    } else {
        create_or_update_task(true);
    }
    invalidate_task_status_cache();
}

/// Relaunches the current executable with UAC elevation (`runas`).
/// If `elevate_task` is `true`, passes `--elevate-task` so the elevated instance also updates
/// the scheduled task to `HighestAvailable` silently without a second UAC prompt.
pub fn relaunch_elevated(elevate_task: bool) -> bool {
    let exe_path = match std::env::current_exe() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => return false,
    };
    let exe_wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let params = if elevate_task {
        "--relaunch --elevate-task"
    } else {
        "--relaunch"
    };
    let params_wide: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        let res = ShellExecuteW(
            None,
            w!("runas"),
            windows::core::PCWSTR(exe_wide.as_ptr()),
            windows::core::PCWSTR(params_wide.as_ptr()),
            None,
            SW_SHOWNORMAL,
        );
        (res.0 as isize) > 32
    }
}

/// Handles clicking the Elevation control in Settings.
/// - If the running process is NOT elevated, relaunches Wintil elevated (and syncs the startup task
///   to `HighestAvailable` upon launch). Returns `true` if the current instance should exit.
/// - If the running process IS already elevated, toggles the startup task between `HighestAvailable`
///   and `LeastPrivilege` and returns `false`.
pub fn toggle_elevation() -> bool {
    if !is_process_elevated() {
        return relaunch_elevated(true);
    }
    invalidate_task_status_cache();
    let status = query_task_status();
    create_or_update_task(!status.is_highest_privilege);
    false
}

/// Creates or updates the "Wintil" scheduled task with the given privilege level.
/// Uses XML registration to guarantee that laptop battery power transitions and idle resumes
/// never cause Windows Task Scheduler to prematurely terminate the background process.
pub fn create_or_update_task(highest_privilege: bool) {
    create_or_update_task_internal(highest_privilege, true);
}

fn create_or_update_task_internal(highest_privilege: bool, allow_uac_prompt: bool) {
    let exe_path = match std::env::current_exe() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => return,
    };

    let rl = if highest_privilege { "HighestAvailable" } else { "LeastPrivilege" };

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Wintil</Author>
    <URI>\Wintil</URI>
  </RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>{rl}</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
  </Settings>
  <Triggers>
    <LogonTrigger />
  </Triggers>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe_path}"</Command>
    </Exec>
  </Actions>
</Task>"#
    );

    let temp_xml_path = std::env::temp_dir().join("wintil_task_def.xml");
    let wide_xml: Vec<u16> = std::iter::once(0xFEFF).chain(xml.encode_utf16()).collect();
    let bytes: Vec<u8> = wide_xml.into_iter().flat_map(|u| u.to_le_bytes()).collect();
    if std::fs::write(&temp_xml_path, &bytes).is_err() {
        return;
    }

    // Try direct command execution first (succeeds if already elevated or for LeastPrivilege)
    let mut cmd = std::process::Command::new("schtasks.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["/create", "/tn", "Wintil", "/xml", &temp_xml_path.to_string_lossy(), "/f"]);

    if let Ok(out) = cmd.output() {
        if out.status.success() {
            let _ = std::fs::remove_file(&temp_xml_path);
            invalidate_task_status_cache();
            return;
        }
    }

    // Direct registration failed (typically Access Denied when attempting HighestAvailable as standard user).
    // Prompt for administrative UAC elevation via Win32 ShellExecuteW runas when requested.
    if highest_privilege && allow_uac_prompt {
        let params = format!(
            "/create /tn \"Wintil\" /xml \"{}\" /f",
            temp_xml_path.display()
        );
        let params_wide: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();

        unsafe {
            let _ = ShellExecuteW(
                None,
                w!("runas"),
                w!("schtasks.exe"),
                windows::core::PCWSTR(params_wide.as_ptr()),
                None,
                SW_HIDE,
            );
        }
    }
    invalidate_task_status_cache();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_task_xml_installed_highest() {
        let sample = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Principals>
    <Principal id="Author">
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Actions Context="Author">
    <Exec>
      <Command>"C:\Users\ru\Desktop\projects\wintil\target\release\wintil.exe"</Command>
    </Exec>
  </Actions>
</Task>"#;
        let st = parse_task_xml_for_exe(
            sample,
            Some(r"C:\Users\ru\Desktop\projects\wintil\target\release\wintil.exe"),
        );
        assert!(st.is_installed);
        assert!(st.is_enabled);
        assert!(st.is_highest_privilege);
        assert!(st.path_matches_current_exe);
        assert_eq!(
            st.registered_command.as_deref(),
            Some(r"C:\Users\ru\Desktop\projects\wintil\target\release\wintil.exe")
        );
    }

    #[test]
    fn test_parse_task_xml_stale_path() {
        let sample = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Principals>
    <Principal id="Author">
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Actions Context="Author">
    <Exec>
      <Command>"C:\Users\ru\Desktop\projects\wintil\wintil\target\release\wintil.exe"</Command>
    </Exec>
  </Actions>
</Task>"#;
        let st = parse_task_xml_for_exe(
            sample,
            Some(r"C:\Users\ru\Desktop\projects\wintil\target\release\wintil.exe"),
        );
        assert!(st.is_installed);
        assert!(st.is_enabled);
        assert!(st.is_highest_privilege);
        assert!(!st.path_matches_current_exe);
    }

    #[test]
    fn test_paths_equivalent_normalization() {
        assert!(paths_equivalent(
            r#""C:\Users\Ru\Desktop\projects\wintil\target\release\wintil.exe""#,
            r"\\?\c:/users/ru/desktop/projects/wintil/target/release/wintil.exe"
        ));
        assert!(!paths_equivalent(
            r"C:\Users\ru\Desktop\projects\wintil\wintil\target\release\wintil.exe",
            r"C:\Users\ru\Desktop\projects\wintil\target\release\wintil.exe"
        ));
    }

    #[test]
    fn test_parse_task_xml_disabled_limited() {
        let sample = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Settings>
    <Enabled>false</Enabled>
  </Settings>
  <Principals>
    <Principal id="Author">
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
</Task>"#;
        let st = parse_task_xml_for_exe(sample, None);
        assert!(st.is_installed);
        assert!(!st.is_enabled);
        assert!(!st.is_highest_privilege);
        assert!(!st.path_matches_current_exe);
    }

    #[test]
    fn test_parse_task_xml_missing() {
        let sample = "ERROR: The system cannot find the file specified.";
        let st = parse_task_xml_for_exe(sample, None);
        assert!(!st.is_installed);
        assert!(!st.is_enabled);
        assert!(!st.is_highest_privilege);
        assert!(!st.path_matches_current_exe);
        assert!(!st.exe_exists);
    }

    #[test]
    fn test_task_xml_needs_power_fix() {
        let legacy_xml = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Settings>
    <DisallowStartIfOnBatteries>true</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>true</StopIfGoingOnBatteries>
    <IdleSettings>
      <StopOnIdleEnd>true</StopOnIdleEnd>
    </IdleSettings>
  </Settings>
</Task>"#;
        assert!(task_xml_needs_power_fix(legacy_xml));

        let persistent_xml = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
    </IdleSettings>
  </Settings>
</Task>"#;
        assert!(!task_xml_needs_power_fix(persistent_xml));
        assert!(!task_xml_needs_power_fix("ERROR: not found"));
    }
}
