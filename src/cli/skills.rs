//! Bundled skill installer (`researchbuddy skills install openclaw`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::constants::expand_tilde;

const RESEARCH_SKILL_NAME: &str = "research";
const RESEARCHBUDDY_SKILL_DIR_ENV: &str = "RESEARCHBUDDY_SKILL_DIR";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInstallRequest {
    pub agent: String,
    pub scope: String,
    pub method: String,
    pub source_path: Option<PathBuf>,
    pub workspace_path: Option<PathBuf>,
    pub force: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInstallResult {
    pub ok: bool,
    pub status: String,
    pub agent: String,
    pub skill_name: String,
    pub scope: String,
    pub method: String,
    pub source_path: Option<PathBuf>,
    pub target_path: PathBuf,
    pub detail: String,
    pub next_steps: Vec<String>,
}

pub fn install_skill(request: &SkillInstallRequest) -> SkillInstallResult {
    let source_path = request
        .source_path
        .as_ref()
        .map(|p| expand_tilde(&p.to_string_lossy()))
        .or_else(resolve_default_research_skill_dir);
    let target_path = resolve_target_path(request);
    let next_steps = build_next_steps(&request.agent);

    let Some(source_path) = source_path else {
        return SkillInstallResult {
            ok: false,
            status: "failed".into(),
            agent: request.agent.clone(),
            skill_name: RESEARCH_SKILL_NAME.into(),
            scope: request.scope.clone(),
            method: request.method.clone(),
            source_path: None,
            target_path,
            detail: "research skill source not found; pass --source or reinstall ResearchBuddy"
                .into(),
            next_steps: vec![],
        };
    };

    if !is_valid_skill_dir(&source_path) {
        return SkillInstallResult {
            ok: false,
            status: "failed".into(),
            agent: request.agent.clone(),
            skill_name: RESEARCH_SKILL_NAME.into(),
            scope: request.scope.clone(),
            method: request.method.clone(),
            source_path: Some(source_path.clone()),
            target_path,
            detail: format!(
                "source path is not a skill directory with SKILL.md: {}",
                source_path.display()
            ),
            next_steps: vec![],
        };
    }

    let existing_status = classify_existing_target(&target_path, &source_path);
    if existing_status == "same" {
        return SkillInstallResult {
            ok: true,
            status: "already_installed".into(),
            agent: request.agent.clone(),
            skill_name: RESEARCH_SKILL_NAME.into(),
            scope: request.scope.clone(),
            method: request.method.clone(),
            source_path: Some(source_path),
            target_path,
            detail: "target already points at the ResearchBuddy skill".into(),
            next_steps,
        };
    }

    if existing_status == "conflict" && !request.force {
        return SkillInstallResult {
            ok: false,
            status: "blocked".into(),
            agent: request.agent.clone(),
            skill_name: RESEARCH_SKILL_NAME.into(),
            scope: request.scope.clone(),
            method: request.method.clone(),
            source_path: Some(source_path),
            target_path,
            detail: "target already exists; rerun with --force to replace it".into(),
            next_steps: vec![],
        };
    }

    if request.dry_run {
        let action = if existing_status == "conflict" && request.force {
            "replace"
        } else {
            "install"
        };
        return SkillInstallResult {
            ok: true,
            status: "would_install".into(),
            agent: request.agent.clone(),
            skill_name: RESEARCH_SKILL_NAME.into(),
            scope: request.scope.clone(),
            method: request.method.clone(),
            source_path: Some(source_path),
            target_path: target_path.clone(),
            detail: format!("would {action} {}", target_path.display()),
            next_steps,
        };
    }

    let write_res: std::io::Result<()> = (|| {
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if existing_status == "conflict" {
            remove_target(&target_path)?;
        }
        if request.method == "symlink" {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&source_path, &target_path)?;
            #[cfg(not(unix))]
            copy_dir_all(&source_path, &target_path)?;
        } else {
            copy_dir_all(&source_path, &target_path)?;
        }
        Ok(())
    })();

    match write_res {
        Ok(()) => SkillInstallResult {
            ok: true,
            status: "installed".into(),
            agent: request.agent.clone(),
            skill_name: RESEARCH_SKILL_NAME.into(),
            scope: request.scope.clone(),
            method: request.method.clone(),
            source_path: Some(source_path),
            target_path: target_path.clone(),
            detail: format!("installed {} at {}", request.method, target_path.display()),
            next_steps,
        },
        Err(err) => SkillInstallResult {
            ok: false,
            status: "failed".into(),
            agent: request.agent.clone(),
            skill_name: RESEARCH_SKILL_NAME.into(),
            scope: request.scope.clone(),
            method: request.method.clone(),
            source_path: Some(source_path),
            target_path,
            detail: format!("install failed: {err}"),
            next_steps: vec![],
        },
    }
}

fn resolve_default_research_skill_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(env_dir) = std::env::var(RESEARCHBUDDY_SKILL_DIR_ENV) {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidates.push(expand_tilde(trimmed));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("skills").join(RESEARCH_SKILL_NAME));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(prefix) = exe.parent().and_then(|p| p.parent()) {
            candidates.push(
                prefix
                    .join("share")
                    .join("researchbuddy")
                    .join("skills")
                    .join(RESEARCH_SKILL_NAME),
            );
        }
        if let Some(root) = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
            candidates.push(root.join("skills").join(RESEARCH_SKILL_NAME));
        }
    }
    if let Ok(brew) = which::which("brew") {
        if let Ok(out) = Command::new(brew)
            .args(["--prefix", "researchbuddy"])
            .output()
        {
            if out.status.success() {
                let prefix = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !prefix.is_empty() {
                    candidates.push(
                        PathBuf::from(prefix)
                            .join("share")
                            .join("researchbuddy")
                            .join("skills")
                            .join(RESEARCH_SKILL_NAME),
                    );
                }
            }
        }
    }

    candidates
        .into_iter()
        .find(|p| is_valid_skill_dir(p))
        .and_then(|p| p.canonicalize().ok())
}

fn resolve_target_path(request: &SkillInstallRequest) -> PathBuf {
    if request.scope == "shared" {
        return dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".openclaw")
            .join("skills")
            .join(RESEARCH_SKILL_NAME);
    }
    let workspace = request
        .workspace_path
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    workspace.join("skills").join(RESEARCH_SKILL_NAME)
}

fn is_valid_skill_dir(path: &Path) -> bool {
    path.is_dir() && path.join("SKILL.md").is_file()
}

fn classify_existing_target(target: &Path, source: &Path) -> &'static str {
    if !target.exists() && fs::symlink_metadata(target).is_err() {
        return "missing";
    }
    if let (Ok(t), Ok(s)) = (fs::canonicalize(target), fs::canonicalize(source)) {
        if t == s {
            return "same";
        }
    }
    "conflict"
}

fn remove_target(target: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(target)?;
    if meta.file_type().is_symlink() || meta.is_file() {
        fs::remove_file(target)
    } else {
        fs::remove_dir_all(target)
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dest = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn build_next_steps(agent: &str) -> Vec<String> {
    if agent == "openclaw" {
        vec![
            "start a new OpenClaw session or restart the gateway so the skill snapshot refreshes"
                .into(),
            "run `openclaw skills list --eligible` to verify the research skill is visible".into(),
        ]
    } else {
        vec![]
    }
}
