//! Environment readiness checks (`doctor`) and repair (`doctor --fix`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{EnvChoice, SearchProviderSetting, Settings};
use crate::domain::{RunStatus, XLaneSize};
use crate::llm::{detect_local_agent_harness, local_agent_env};
use crate::providers::media::x::XPlan;
use crate::storage::Storage;

#[derive(Debug, Clone)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

pub fn run_doctor_checks(settings: &Settings) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    checks.push(check_search_provider(settings));
    checks.push(check_x_lane(settings));
    checks.push(check_agent_hosts());
    checks.extend(check_local_agent(settings));
    checks.push(check_binary("ffmpeg", "ffmpeg", false));
    checks.push(check_chromium_browser());
    checks.push(check_storage_path(&settings.storage_path));
    checks.push(check_database_parent(&settings.database_path));
    checks
}

pub fn format_doctor_report(checks: &[DoctorCheck]) -> String {
    let mut lines = vec!["# ResearchBuddy Doctor".to_string(), String::new()];
    for check in checks {
        let status = if check.ok { "OK" } else { "FAIL" };
        lines.push(format!("- [{status}] {}: {}", check.name, check.detail));
    }
    let failures = checks.iter().filter(|c| !c.ok).count();
    lines.push(String::new());
    lines.push(format!("Failures: {failures}"));
    lines.join("\n")
}

pub fn has_doctor_failures(checks: &[DoctorCheck]) -> bool {
    checks.iter().any(|c| !c.ok)
}

pub fn run_setup_repairs(settings: &Settings, storage: &Storage) -> (Vec<DoctorCheck>, usize) {
    let mut actions = Vec::new();

    actions.push(check_search_config(settings));
    actions.push(check_storage_path(&settings.storage_path));

    match storage.init_db() {
        Ok(()) => actions.push(DoctorCheck {
            name: "database path".into(),
            ok: true,
            detail: settings.database_path.display().to_string(),
        }),
        Err(err) => actions.push(DoctorCheck {
            name: "database path".into(),
            ok: false,
            detail: format!("{} ({err})", settings.database_path.display()),
        }),
    }

    let repaired = repair_stale_runs(storage);
    (actions, repaired)
}

pub fn format_setup_report(actions: &[DoctorCheck]) -> String {
    let mut lines = vec!["# ResearchBuddy Setup".to_string(), String::new()];
    for action in actions {
        let status = if action.ok { "OK" } else { "FAIL" };
        lines.push(format!("- [{status}] {}: {}", action.name, action.detail));
    }
    let failures = actions.iter().filter(|c| !c.ok).count();
    lines.push(String::new());
    lines.push(format!("Failures: {failures}"));
    lines.join("\n")
}

pub fn repair_stale_runs(storage: &Storage) -> usize {
    let Ok(()) = storage.init_db() else {
        return 0;
    };
    let Ok(in_progress) = storage.list_in_progress_runs() else {
        return 0;
    };
    let mut repaired = 0;
    for run in in_progress {
        let alive = storage
            .fetch_run_runtime(&run.run_id)
            .ok()
            .flatten()
            .and_then(|rt| rt.pid)
            .is_some_and(pid_is_running);
        if alive {
            continue;
        }
        if storage
            .update_run_status(&run.run_id, RunStatus::Failed)
            .is_ok()
        {
            let _ = storage.finish_run_runtime(&run.run_id, 1);
            repaired += 1;
        }
    }
    repaired
}

pub fn pid_is_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill(pid, 0) checks process existence without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        err.raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Whether a search setup exists, and where it comes from. `--fix` never copies credentials.
fn check_search_config(settings: &Settings) -> DoctorCheck {
    let name = "search config".to_string();
    let (ok, detail) = match settings.effective_search_provider() {
        Err(err) => (false, err.to_string()),
        Ok(provider) => match provider.env_key_name() {
            None => (true, "Chrome browser searches, no key needed".to_string()),
            Some(_) if settings.search_provider_api_key(provider).is_empty() => (
                false,
                "no provider key found; run `researchbuddy setup`, or set one in ~/.researchbuddy/.env, the environment, ~/.hermes/.env, ~/.openclaw/.env or ~/.openclaw/openclaw.json".to_string(),
            ),
            Some(key) => (
                true,
                format!("{key} available from environment or shared agent config; no credentials copied"),
            ),
        },
    };
    DoctorCheck { name, ok, detail }
}

fn check_search_provider(settings: &Settings) -> DoctorCheck {
    let provider = match settings.effective_search_provider() {
        Ok(provider) => provider,
        Err(err) => {
            return DoctorCheck {
                name: "search provider".into(),
                ok: false,
                detail: err.to_string(),
            }
        }
    };
    let name = format!("{provider} provider");
    let Some(key_name) = provider.env_key_name() else {
        return check_chrome_search(name, &settings.chrome_profile_dir());
    };
    let is_explicit = settings.search_provider == SearchProviderSetting::Explicit(provider);
    if settings.search_provider_api_key(provider).is_empty() {
        // Without any setting, name every way to set one up.
        let detail = if is_explicit {
            let signup = provider.signup_url().unwrap_or_default();
            format!("{key_name} missing (get one at {signup}, then run `researchbuddy setup`)")
        } else {
            "no search provider configured: run `researchbuddy setup` to add a key (EXA_API_KEY, TAVILY_API_KEY or FIRECRAWL_API_KEY) or to use Chrome without one".to_string()
        };
        return DoctorCheck {
            name,
            ok: false,
            detail,
        };
    }
    let source = if is_explicit {
        "explicit provider"
    } else {
        "auto-selected provider"
    };
    DoctorCheck {
        name,
        ok: true,
        detail: format!("{key_name} set ({source})"),
    }
}

fn check_chrome_search(name: String, profile_dir: &Path) -> DoctorCheck {
    let (ok, detail) = match (find_chrome(), fs::create_dir_all(profile_dir)) {
        (None, _) => (
            false,
            "Chrome not found; install it or choose another provider with `researchbuddy setup`"
                .to_string(),
        ),
        (_, Err(err)) => (false, format!("{} ({err})", profile_dir.display())),
        (Some(chrome), Ok(())) => (
            true,
            format!(
                "browser searches with {}, profile {} (less accurate than an API)",
                chrome.display(),
                profile_dir.display()
            ),
        ),
    };
    DoctorCheck { name, ok, detail }
}

fn check_x_lane(settings: &Settings) -> DoctorCheck {
    let has_token = !settings.x_bearer_token.is_empty();
    let (ok, detail) = match (&settings.x_lane_size, has_token) {
        (EnvChoice::Unknown(_), _) => {
            let error = settings.effective_x_lane(None, XLaneSize::Off).err();
            (false, error.map(|err| err.to_string()).unwrap_or_default())
        }
        (EnvChoice::Explicit(XLaneSize::Off), _) => (true, "off (X_LANE_SIZE=off)".to_string()),
        (_, false) => (
            true,
            "skipped: no X_BEARER_TOKEN (optional, add one with `researchbuddy setup`)".to_string(),
        ),
        (EnvChoice::Explicit(size), true) => (
            true,
            format!(
                "token set, {} for every domain (X_LANE_SIZE)",
                size.as_str()
            ),
        ),
        (EnvChoice::Unset, true) => (
            true,
            format!(
                "token set, small for tech and business (at most ${:.2} a run)",
                XPlan::SMALL.max_usd()
            ),
        ),
    };
    DoctorCheck {
        name: "X lane".into(),
        ok,
        detail,
    }
}

fn check_agent_hosts() -> DoctorCheck {
    let mut detected = Vec::new();
    if let Some(home) = dirs::home_dir() {
        let openclaw = home.join(".openclaw");
        let hermes = home.join(".hermes");
        if openclaw.exists() {
            detected.push(format!("openclaw: {}", openclaw.display()));
        }
        if hermes.exists() {
            detected.push(format!("hermes: {}", hermes.display()));
        }
    }
    DoctorCheck {
        name: "agent host".into(),
        ok: true,
        detail: if detected.is_empty() {
            "not detected (optional)".into()
        } else {
            detected.join(", ")
        },
    }
}

fn check_local_agent(settings: &Settings) -> Vec<DoctorCheck> {
    let Some((name, executable)) = detect_local_agent_harness(settings) else {
        return vec![DoctorCheck {
            name: "local agent harness".into(),
            ok: false,
            detail: format!(
                "none found (checked: {})",
                settings.agent_exec_candidates.join(", ")
            ),
        }];
    };

    let mut checks = vec![DoctorCheck {
        name: "local agent harness".into(),
        ok: true,
        detail: format!("{name}: {executable}"),
    }];

    if name == "codex" {
        checks.push(check_codex_auth(&executable));
    }
    checks
}

fn check_codex_auth(executable: &str) -> DoctorCheck {
    let out = Command::new(executable)
        .args(["login", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .envs(local_agent_env("codex"))
        .output();

    match out {
        Ok(completed) => {
            let stdout = String::from_utf8_lossy(&completed.stdout);
            let stderr = String::from_utf8_lossy(&completed.stderr);
            let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
            let summary = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(2)
                .collect::<Vec<_>>()
                .join(" | ");
            if !combined.contains("not logged in") && combined.contains("logged in") {
                DoctorCheck {
                    name: "codex auth".into(),
                    ok: true,
                    detail: if summary.is_empty() {
                        "logged in".into()
                    } else {
                        summary
                    },
                }
            } else {
                let detail = if summary.is_empty() {
                    "not authenticated".into()
                } else {
                    summary
                };
                DoctorCheck {
                    name: "codex auth".into(),
                    ok: false,
                    detail: format!("{detail}; run `codex login`"),
                }
            }
        }
        Err(err) => DoctorCheck {
            name: "codex auth".into(),
            ok: false,
            detail: format!("status check failed ({err})"),
        },
    }
}

fn check_binary(name: &str, binary: &str, optional: bool) -> DoctorCheck {
    match which::which(binary) {
        Ok(path) => DoctorCheck {
            name: name.into(),
            ok: true,
            detail: path.display().to_string(),
        },
        Err(_) => DoctorCheck {
            name: name.into(),
            ok: optional,
            detail: if optional {
                format!("{binary} not found in PATH (optional)")
            } else {
                format!("{binary} not found in PATH")
            },
        },
    }
}

/// The browser that chromiumoxide will launch.
fn find_chrome() -> Option<PathBuf> {
    chromiumoxide::detection::default_executable(Default::default()).ok()
}

fn check_chromium_browser() -> DoctorCheck {
    DoctorCheck {
        name: "browser fallback".into(),
        ok: true,
        detail: match find_chrome() {
            Some(path) => format!(
                "detected {} (used lazily only when static fetch fails)",
                path.display()
            ),
            None => "no local Chrome/Chromium found (optional; static HTTP + search provider contents still work)".into(),
        },
    }
}

fn check_storage_path(path: &Path) -> DoctorCheck {
    match fs::create_dir_all(path) {
        Ok(()) => DoctorCheck {
            name: "storage path".into(),
            ok: true,
            detail: path.display().to_string(),
        },
        Err(err) => DoctorCheck {
            name: "storage path".into(),
            ok: false,
            detail: format!("{} ({err})", path.display()),
        },
    }
}

fn check_database_parent(path: &Path) -> DoctorCheck {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return DoctorCheck {
            name: "database path".into(),
            ok: true,
            detail: path.display().to_string(),
        };
    };
    match fs::create_dir_all(parent) {
        Ok(()) => DoctorCheck {
            name: "database path".into(),
            ok: true,
            detail: path.display().to_string(),
        },
        Err(err) => DoctorCheck {
            name: "database path".into(),
            ok: false,
            detail: format!("{} ({err})", parent.display()),
        },
    }
}
