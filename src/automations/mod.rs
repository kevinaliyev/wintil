use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomationRunState {
    Idle,
    Running,
    FinishedSuccess,
    FinishedError,
}

#[derive(Debug, Clone)]
pub struct AutomationStatus {
    pub state: AutomationRunState,
    pub last_ran_unix_ms: Option<u64>,
    pub last_finished_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationFile {
    pub automation: AutomationMeta,
    #[serde(default)]
    pub triggers: AutomationTriggers,
    #[serde(default)]
    pub execution: AutomationExecution,
    #[serde(default, alias = "subdaemon")]
    pub subservice: Option<AutomationSubservice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationEditState {
    pub is_new: bool,
    pub original_name: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub on_startup: bool,
    pub on_wake: bool,
    pub on_inactivity_resume: bool,
    pub inactivity_threshold_secs: u64,
    pub is_subservice: bool,
    pub subservice_name: String,
    pub script: String,
    pub dir_path: PathBuf,
    #[serde(skip)]
    pub source_script_path: Option<PathBuf>,
    #[serde(skip)]
    pub only_manual: bool,
}

impl Default for AutomationEditState {
    fn default() -> Self {
        Self {
            is_new: true,
            original_name: String::new(),
            name: "custom-automation".to_string(),
            description: "Scheduled automation task".to_string(),
            enabled: true,
            on_startup: true,
            on_wake: true,
            on_inactivity_resume: false,
            inactivity_threshold_secs: 60,
            is_subservice: false,
            subservice_name: String::new(),
            script: "task.ps1".to_string(),
            dir_path: PathBuf::new(),
            source_script_path: None,
            only_manual: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutomationSubservice {
    #[serde(default, alias = "is_subdaemon")]
    pub is_subservice: bool,
    #[serde(default, alias = "service_name")]
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutomationTriggers {
    #[serde(default)]
    pub on_startup: bool,
    #[serde(default)]
    pub on_wake: bool,
    #[serde(default)]
    pub on_inactivity_resume: bool,
    #[serde(default = "default_inactivity_threshold")]
    pub inactivity_threshold_secs: u64,
}

fn default_inactivity_threshold() -> u64 {
    60
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutomationExecution {
    #[serde(default)]
    pub script: String,
}

#[derive(Debug, Clone)]
pub struct Automation {
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub dir_path: PathBuf,
    pub script_path: PathBuf,
    pub on_startup: bool,
    pub on_wake: bool,
    pub on_inactivity_resume: bool,
    pub inactivity_threshold_secs: u64,
    pub is_subservice: bool,
    pub subservice_name: String,
}

#[derive(Clone)]
pub struct AutomationManager {
    automations: Vec<Automation>,
    statuses: Arc<Mutex<HashMap<String, AutomationStatus>>>,
}

pub fn format_last_ran(unix_ms: Option<u64>) -> String {
    match unix_ms {
        None => "Never".to_string(),
        Some(ms) => {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let elapsed_secs = (now_ms.saturating_sub(ms)) / 1000;
            if elapsed_secs < 45 {
                "Just now".to_string()
            } else if elapsed_secs < 3600 {
                format!("{} min ago", (elapsed_secs / 60).max(1))
            } else if elapsed_secs < 86400 {
                let hours = elapsed_secs / 3600;
                if hours == 1 {
                    "1 hour ago".to_string()
                } else {
                    format!("{hours} hours ago")
                }
            } else {
                let days = elapsed_secs / 86400;
                if days == 1 {
                    "Yesterday".to_string()
                } else {
                    format!("{days} days ago")
                }
            }
        }
    }
}

fn strip_verbatim_prefix(p: &PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if s.starts_with(r"\\?\") {
        PathBuf::from(&s[4..])
    } else {
        p.clone()
    }
}

pub fn get_automations_log_path() -> PathBuf {
    crate::config::get_logs_dir().join("automations.log")
}

pub fn log_automation_event(automation_name: &str, trigger: &str, details: &str) {
    let path = get_automations_log_path();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    let entry = format!("[{now} ms] [{automation_name}] [{trigger}] {details}\n");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(entry.as_bytes());
    }

    // Pipe automation events into sequential master log
    crate::sentry::log_info(
        "automations",
        &format!("[{automation_name}] [{trigger}] {details}"),
    );
}

impl AutomationManager {
    pub fn load() -> Self {
        let mut found = Vec::new();

        // Search locations:
        // 1. Current working directory ./automations
        // 2. Executable parent directory ../automations or ./automations
        // 3. User config directory ~/.config/wintil/automations
        let mut search_dirs = Vec::new();
        search_dirs.push(PathBuf::from("automations"));
        search_dirs.push(PathBuf::from("wintil").join("automations"));

        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                search_dirs.push(parent.join("automations"));
                if let Some(grandparent) = parent.parent() {
                    search_dirs.push(grandparent.join("automations"));
                    if let Some(great) = grandparent.parent() {
                        search_dirs.push(great.join("automations"));
                    }
                }
            }
        }

        search_dirs.push(crate::config::get_config_dir().join("automations"));

        let mut scanned_dirs = std::collections::HashSet::new();

        for base in search_dirs {
            if let Ok(canon) = fs::canonicalize(&base) {
                if !scanned_dirs.insert(canon.clone()) {
                    continue;
                }
            }

            if !base.is_dir() {
                continue;
            }

            if let Ok(entries) = fs::read_dir(&base) {
                for entry in entries.flatten() {
                    let sub_dir = entry.path();
                    if sub_dir.is_dir() {
                        let manifest = sub_dir.join("automation.toml");
                        if manifest.is_file() {
                            if let Ok(content) = fs::read_to_string(&manifest) {
                                if let Ok(parsed) = toml::from_str::<AutomationFile>(&content) {
                                    let canon_dir = strip_verbatim_prefix(&fs::canonicalize(&sub_dir).unwrap_or(sub_dir));
                                    let script_p = canon_dir.join(&parsed.execution.script);
                                    let (is_sub, sub_name) = match &parsed.subservice {
                                        Some(sd) => (sd.is_subservice, if sd.display_name.is_empty() { parsed.automation.name.clone() } else { sd.display_name.clone() }),
                                        None => (false, String::new()),
                                    };
                                    let auto = Automation {
                                        name: parsed.automation.name,
                                        description: parsed.automation.description,
                                        enabled: parsed.automation.enabled,
                                        dir_path: canon_dir,
                                        script_path: script_p,
                                        on_startup: parsed.triggers.on_startup,
                                        on_wake: parsed.triggers.on_wake,
                                        on_inactivity_resume: parsed.triggers.on_inactivity_resume,
                                        inactivity_threshold_secs: parsed.triggers.inactivity_threshold_secs,
                                        is_subservice: is_sub,
                                        subservice_name: sub_name,
                                    };
                                    // Deduplicate by name
                                    if !found.iter().any(|a: &Automation| a.name == auto.name) {
                                        found.push(auto);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        Self {
            automations: found,
            statuses: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn list(&self) -> &[Automation] {
        &self.automations
    }

    pub fn reload(&mut self) {
        let fresh = Self::load();
        self.automations = fresh.automations;
    }

    pub fn find_automation_conflict(&self, edit: &AutomationEditState) -> Option<String> {
        let clean_name = if edit.name.trim().is_empty() {
            "custom-automation".to_string()
        } else {
            edit.name.trim().to_string()
        };
        let safe_name: String = clean_name
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();

        for existing in &self.automations {
            if !edit.is_new && !edit.dir_path.as_os_str().is_empty() && existing.dir_path == edit.dir_path {
                continue;
            }
            if existing.name.eq_ignore_ascii_case(&clean_name) {
                return Some(format!("Conflict: '{}' already exists", existing.name));
            }
            if let Some(folder) = existing.dir_path.file_name().and_then(|n| n.to_str()) {
                if folder.eq_ignore_ascii_case(&safe_name) {
                    return Some(format!("Conflict: Folder '{}' already exists", safe_name));
                }
            }
        }

        if edit.is_new || edit.dir_path.as_os_str().is_empty() {
            let target_dir = crate::config::get_config_dir().join("automations").join(&safe_name);
            if target_dir.exists() {
                return Some(format!("Conflict: Folder '{}' already exists", safe_name));
            }
        }

        None
    }

    pub fn save_automation(&mut self, edit: &AutomationEditState) -> Result<(), String> {
        if let Some(conflict) = self.find_automation_conflict(edit) {
            return Err(conflict);
        }

        let clean_name = if edit.name.trim().is_empty() {
            "custom-automation".to_string()
        } else {
            edit.name.trim().to_string()
        };
        let file = AutomationFile {
            automation: AutomationMeta {
                name: clean_name.clone(),
                description: edit.description.clone(),
                enabled: edit.enabled,
            },
            triggers: AutomationTriggers {
                on_startup: edit.on_startup,
                on_wake: edit.on_wake,
                on_inactivity_resume: edit.on_inactivity_resume,
                inactivity_threshold_secs: edit.inactivity_threshold_secs,
            },
            execution: AutomationExecution {
                script: edit.script.clone(),
            },
            subservice: if edit.is_subservice {
                Some(AutomationSubservice {
                    is_subservice: true,
                    display_name: if edit.subservice_name.is_empty() || edit.subservice_name == edit.original_name {
                        clean_name.clone()
                    } else {
                        edit.subservice_name.clone()
                    },
                })
            } else {
                None
            },
        };

        let target_dir = if edit.is_new || edit.dir_path.as_os_str().is_empty() {
            let base = crate::config::get_config_dir().join("automations");
            let safe_name: String = clean_name.chars()
                .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
                .collect();
            base.join(safe_name)
        } else {
            edit.dir_path.clone()
        };

        fs::create_dir_all(&target_dir).map_err(|e| format!("Failed to create directory: {}", e))?;
        let manifest_path = target_dir.join("automation.toml");
        let toml_str = toml::to_string_pretty(&file).map_err(|e| format!("Serialization error: {}", e))?;
        fs::write(&manifest_path, toml_str).map_err(|e| format!("Failed to write manifest: {}", e))?;

        let script_path = target_dir.join(&edit.script);
        if let Some(ref src_path) = edit.source_script_path {
            if src_path.is_file() && src_path != &script_path {
                fs::copy(src_path, &script_path)
                    .map_err(|e| format!("Failed to copy script file: {}", e))?;
            }
        } else if !script_path.exists() {
            let script_content = if edit.script.ends_with(".ps1") {
                format!(
                    "# Wintil Automation: {}\n# Description: {}\nWrite-Output \"Executing {} at $(Get-Date)\"\n",
                    edit.name, edit.description, edit.name
                )
            } else if edit.script.ends_with(".bat") || edit.script.ends_with(".cmd") {
                format!(
                    "@echo off\nrem Wintil Automation: {}\necho Executing {}...\n",
                    edit.name, edit.name
                )
            } else {
                String::new()
            };
            if !script_content.is_empty() {
                let _ = fs::write(&script_path, script_content);
            }
        }

        self.reload();
        Ok(())
    }

    pub fn delete_automation(&mut self, name: &str) -> Result<(), String> {
        let found = self.automations.iter().find(|a| a.name.eq_ignore_ascii_case(name)).cloned();
        if let Some(auto) = found {
            if auto.dir_path.exists() && auto.dir_path.is_dir() {
                let has_parent = auto.dir_path.parent().is_some();
                let dir_name = auto.dir_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if has_parent && !dir_name.is_empty() {
                    let _ = fs::remove_dir_all(&auto.dir_path);
                }
            } else {
                let manifest = auto.dir_path.join("automation.toml");
                if manifest.is_file() {
                    let _ = fs::remove_file(&manifest);
                }
            }
            self.statuses.lock().remove(&auto.name);
            self.reload();
            crate::sentry::log_info(
                "automations",
                &format!("Deleted automation '{}' and purged folder {}", auto.name, auto.dir_path.display()),
            );
            Ok(())
        } else {
            Err(format!("Automation '{}' not found", name))
        }
    }

    pub fn get_status(&self, name: &str) -> AutomationStatus {
        let map = self.statuses.lock();
        map.get(name).cloned().unwrap_or(AutomationStatus {
            state: AutomationRunState::Idle,
            last_ran_unix_ms: None,
            last_finished_unix_ms: None,
        })
    }

    pub fn trigger_startup(&self) {
        for auto in &self.automations {
            if auto.enabled && auto.on_startup {
                self.execute(auto, "ON_STARTUP");
            }
        }
    }

    pub fn trigger_wake(&self) {
        for auto in &self.automations {
            if auto.enabled && auto.on_wake {
                self.execute(auto, "ON_WAKE");
            }
        }
    }

    pub fn trigger_inactivity_resume(&self, idle_secs: u64) {
        for auto in &self.automations {
            if auto.enabled && auto.on_inactivity_resume && idle_secs >= auto.inactivity_threshold_secs {
                self.execute(auto, &format!("ON_INACTIVITY_RESUME (idle {}s)", idle_secs));
            }
        }
    }

    pub fn run_by_name(&self, name: &str) -> bool {
        for auto in &self.automations {
            if auto.name.eq_ignore_ascii_case(name) {
                self.execute(auto, "MANUAL_TRIGGER");
                return true;
            }
        }
        false
    }

    fn execute(&self, auto: &Automation, trigger: &str) {
        if !auto.script_path.exists() {
            log_automation_event(
                &auto.name,
                trigger,
                &format!("FAILED: script not found at {:?}", auto.script_path),
            );
            return;
        }

        let name = auto.name.clone();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        {
            let mut map = self.statuses.lock();
            let entry = map.entry(name.clone()).or_insert(AutomationStatus {
                state: AutomationRunState::Running,
                last_ran_unix_ms: Some(now_ms),
                last_finished_unix_ms: None,
            });
            entry.state = AutomationRunState::Running;
            entry.last_ran_unix_ms = Some(now_ms);
        }
        crate::flyout::invalidate_flyout();

        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        let ext = auto
            .script_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let mut cmd = match ext.as_str() {
            "ps1" => {
                let mut c = std::process::Command::new("powershell.exe");
                c.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&auto.script_path);
                c
            }
            "bat" | "cmd" => {
                let mut c = std::process::Command::new("cmd.exe");
                c.args(["/c"]).arg(&auto.script_path);
                c
            }
            _ => std::process::Command::new(&auto.script_path),
        };

        cmd.current_dir(&auto.dir_path);
        cmd.creation_flags(CREATE_NO_WINDOW);

        let statuses_clone = self.statuses.clone();
        let name_clone = name.clone();
        let trigger_clone = trigger.to_string();

        std::thread::spawn(move || {
            match cmd.spawn() {
                Ok(mut child) => {
                    log_automation_event(
                        &name_clone,
                        &trigger_clone,
                        &format!("Spawned PID {}", child.id()),
                    );
                    let res = child.wait();
                    let fin_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;

                    let success = match res {
                        Ok(st) => st.success(),
                        Err(_) => false,
                    };

                    if !success {
                        log_automation_event(
                            &name_clone,
                            &trigger_clone,
                            "Script exited with non-zero status",
                        );
                        crate::sentry::log_error(
                            "automations",
                            &format!("Automation '{}' failed ({})", name_clone, trigger_clone),
                            None,
                        );
                    }

                    {
                        let mut map = statuses_clone.lock();
                        let entry = map.entry(name_clone.clone()).or_insert(AutomationStatus {
                            state: if success { AutomationRunState::FinishedSuccess } else { AutomationRunState::FinishedError },
                            last_ran_unix_ms: Some(now_ms),
                            last_finished_unix_ms: Some(fin_ms),
                        });
                        entry.state = if success { AutomationRunState::FinishedSuccess } else { AutomationRunState::FinishedError };
                        entry.last_finished_unix_ms = Some(fin_ms);
                    }
                    crate::flyout::invalidate_flyout();
                }
                Err(e) => {
                    log_automation_event(
                        &name_clone,
                        &trigger_clone,
                        &format!("ERROR spawning script: {e}"),
                    );
                    crate::sentry::log_error(
                        "automations",
                        &format!("Failed to spawn automation '{}': {e}", name_clone),
                        None,
                    );
                    let fin_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let mut map = statuses_clone.lock();
                    let entry = map.entry(name_clone.clone()).or_insert(AutomationStatus {
                        state: AutomationRunState::FinishedError,
                        last_ran_unix_ms: Some(now_ms),
                        last_finished_unix_ms: Some(fin_ms),
                    });
                    entry.state = AutomationRunState::FinishedError;
                    entry.last_finished_unix_ms = Some(fin_ms);
                    crate::flyout::invalidate_flyout();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_automation_toml() {
        let sample = r#"
[automation]
name = "test-auto"
description = "Unit test automation"
enabled = true

[triggers]
on_startup = true
on_wake = true
on_inactivity_resume = true
inactivity_threshold_secs = 45

[execution]
script = "test.ps1"

[subdaemon]
is_subdaemon = true
display_name = "Test Subdaemon Worker"
"#;
        let parsed: AutomationFile = toml::from_str(sample).expect("Failed to parse sample");
        assert_eq!(parsed.automation.name, "test-auto");
        assert!(parsed.triggers.on_startup);
        assert!(parsed.triggers.on_wake);
        assert!(parsed.triggers.on_inactivity_resume);
        assert_eq!(parsed.triggers.inactivity_threshold_secs, 45);
        assert_eq!(parsed.execution.script, "test.ps1");
        assert!(parsed.subservice.as_ref().unwrap().is_subservice);
        assert_eq!(parsed.subservice.as_ref().unwrap().display_name, "Test Subdaemon Worker");
    }

    #[test]
    fn test_parse_automation_subservice_naming() {
        let sample = r#"
[automation]
name = "service-task"
description = "Windows service task"
enabled = true

[triggers]
on_startup = true

[execution]
script = "service.ps1"

[subservice]
is_subservice = true
service_name = "Core Background Subservice"
"#;
        let parsed: AutomationFile = toml::from_str(sample).expect("Failed to parse subservice sample");
        assert_eq!(parsed.automation.name, "service-task");
        assert!(parsed.subservice.is_some());
        let sub = parsed.subservice.as_ref().unwrap();
        assert!(sub.is_subservice);
        assert_eq!(sub.display_name, "Core Background Subservice");
    }

    #[test]
    fn test_automation_edit_state_defaults() {
        let edit = AutomationEditState::default();
        assert!(edit.is_new);
        assert!(edit.enabled);
        assert!(edit.on_startup);
        assert!(edit.on_wake);
        assert!(!edit.on_inactivity_resume);
        assert_eq!(edit.inactivity_threshold_secs, 60);
        assert_eq!(edit.script, "task.ps1");
    }

    #[test]
    fn test_automation_edit_state_roundtrip() {
        let edit = AutomationEditState {
            is_new: false,
            original_name: "sample-task".to_string(),
            name: "sample-task".to_string(),
            description: "Sample description".to_string(),
            enabled: true,
            on_startup: true,
            on_wake: false,
            on_inactivity_resume: true,
            inactivity_threshold_secs: 120,
            is_subservice: true,
            subservice_name: "Sample Supervisor".to_string(),
            script: "run.bat".to_string(),
            dir_path: PathBuf::from("C:\\fake\\path"),
            source_script_path: None,
            only_manual: false,
        };

        let file = AutomationFile {
            automation: AutomationMeta {
                name: edit.name.clone(),
                description: edit.description.clone(),
                enabled: edit.enabled,
            },
            triggers: AutomationTriggers {
                on_startup: edit.on_startup,
                on_wake: edit.on_wake,
                on_inactivity_resume: edit.on_inactivity_resume,
                inactivity_threshold_secs: edit.inactivity_threshold_secs,
            },
            execution: AutomationExecution {
                script: edit.script.clone(),
            },
            subservice: Some(AutomationSubservice {
                is_subservice: true,
                display_name: edit.subservice_name.clone(),
            }),
        };

        let toml_str = toml::to_string_pretty(&file).expect("Must serialize to toml");
        let reparsed: AutomationFile = toml::from_str(&toml_str).expect("Must deserialize from toml");
        assert_eq!(reparsed.automation.name, "sample-task");
        assert_eq!(reparsed.automation.description, "Sample description");
        assert!(reparsed.triggers.on_startup);
        assert!(!reparsed.triggers.on_wake);
        assert!(reparsed.triggers.on_inactivity_resume);
        assert_eq!(reparsed.triggers.inactivity_threshold_secs, 120);
        assert_eq!(reparsed.execution.script, "run.bat");
        assert!(reparsed.subservice.unwrap().is_subservice);
    }

    #[test]
    fn test_delete_automation_removes_directory() {
        let temp_dir = std::env::temp_dir().join(format!("wintil_auto_test_{}", std::process::id()));
        let auto_dir = temp_dir.join("test-auto");
        let _ = fs::create_dir_all(&auto_dir);
        let manifest = auto_dir.join("automation.toml");
        let script = auto_dir.join("task.ps1");
        let _ = fs::write(&manifest, "[automation]\nname = \"test-auto\"\n[execution]\nscript = \"task.ps1\"\n");
        let _ = fs::write(&script, "Write-Output 'hello'\n");

        assert!(auto_dir.exists());
        assert!(manifest.exists());
        assert!(script.exists());

        let mut mgr = AutomationManager {
            automations: vec![Automation {
                name: "test-auto".to_string(),
                description: "Test".to_string(),
                enabled: true,
                dir_path: auto_dir.clone(),
                script_path: script.clone(),
                on_startup: true,
                on_wake: false,
                on_inactivity_resume: false,
                inactivity_threshold_secs: 60,
                is_subservice: false,
                subservice_name: String::new(),
            }],
            statuses: Arc::new(Mutex::new(HashMap::new())),
        };

        let result = mgr.delete_automation("test-auto");
        assert!(result.is_ok());
        assert!(!auto_dir.exists(), "The entire automation directory must be purged on delete");

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
