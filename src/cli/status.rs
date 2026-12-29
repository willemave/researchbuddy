//! Status and watch present the same run and worker state.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{resolve_run_id, StatusArgs, WatchArgs};
use crate::cli::doctor::pid_is_running;
use crate::config::Settings;
use crate::domain::RunStatus;
use crate::storage::{resolve_run_dir, resolve_stored_artifact_path, Storage};

pub(super) fn handle_status(
    args: StatusArgs,
    settings: &Settings,
    storage: &Storage,
) -> Result<i32> {
    let Some(run_id) = resolve_run_id(storage, args.run_id.as_deref())? else {
        println!("No current run. Start one with `researchbuddy start \"research prompt\"`.");
        return Ok(1);
    };
    let Some(view) = load_run_view(storage, settings, &run_id, args.output_dir.as_deref())? else {
        println!("Run not found: {run_id}");
        return Ok(1);
    };
    if args.json_output {
        // Through `Value`, which sorts the keys as this command always has.
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::to_value(&view)?)?
        );
    } else {
        print_run_view(&view);
    }
    Ok(0)
}

pub(super) async fn handle_watch(
    args: WatchArgs,
    settings: &Settings,
    storage: &Storage,
) -> Result<i32> {
    let Some(run_id) = resolve_run_id(storage, args.run_id.as_deref())? else {
        println!("No current run. Start one with `researchbuddy start \"research prompt\"`.");
        return Ok(1);
    };

    let clamped_interval = if args.interval.is_finite() {
        args.interval.clamp(0.25, 3600.0)
    } else {
        5.0
    };
    let interval = Duration::from_secs_f64(clamped_interval);
    let started = Instant::now();
    let mut last_size: u64 = 0;
    let mut printed_initial = false;

    loop {
        let Some(view) = load_run_view(storage, settings, &run_id, args.output_dir.as_deref())?
        else {
            println!("Run not found: {run_id}");
            return Ok(1);
        };
        let log_path = Path::new(&view.log_path);
        let is_first_poll = !printed_initial;

        if !printed_initial {
            print_run_view(&view);
            let initial = tail_text(log_path, args.lines);
            if !initial.is_empty() {
                println!("\n{initial}");
            }
            last_size = fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
            printed_initial = true;
        } else if let Ok(meta) = fs::metadata(log_path) {
            if meta.len() > last_size {
                if let Ok(mut f) = fs::File::open(log_path) {
                    if f.seek(SeekFrom::Start(last_size)).is_ok() {
                        let mut bytes = Vec::new();
                        if f.read_to_end(&mut bytes).is_ok() {
                            let chunk = String::from_utf8_lossy(&bytes);
                            let trimmed = chunk.trim_end_matches('\n');
                            if !trimmed.is_empty() {
                                println!("{trimmed}");
                            }
                        }
                    }
                }
                last_size = meta.len();
            }
        }

        match view.status {
            RunStatus::Completed | RunStatus::Failed => {
                if !is_first_poll {
                    println!();
                    print_run_view(&view);
                }
                return Ok(i32::from(view.status == RunStatus::Failed));
            }
            RunStatus::InProgress if view.pid.is_some() && !view.is_process_running => {
                println!("\nRun worker is no longer running while status is in_progress. Run `researchbuddy doctor --fix` to mark stale runs failed.");
                print_run_view(&view);
                return Ok(1);
            }
            RunStatus::InProgress => {}
        }

        if let Some(timeout_s) = args.timeout {
            if started.elapsed().as_secs_f64() >= timeout_s {
                println!("\nTimed out after {timeout_s}s while watching run.");
                print_run_view(&view);
                return Ok(124);
            }
        }

        tokio::time::sleep(interval).await;
    }
}

#[derive(serde::Serialize)]
struct UrlCounts {
    total: usize,
    fetched: usize,
    failed: usize,
}

/// One poll of a run, and the shape of `status --json`.
#[derive(serde::Serialize)]
struct RunView {
    run_id: String,
    prompt: String,
    created_at: String,
    status: RunStatus,
    pid: Option<u32>,
    is_process_running: bool,
    output_dir: String,
    log_path: String,
    synthesis_path: Option<String>,
    urls: UrlCounts,
    started_at: Option<String>,
    finished_at: Option<String>,
    exit_code: Option<i32>,
}

fn load_run_view(
    storage: &Storage,
    settings: &Settings,
    run_id: &str,
    override_dir: Option<&Path>,
) -> Result<Option<RunView>> {
    storage.init_db()?;
    let Some(run) = storage.fetch_run(run_id)? else {
        return Ok(None);
    };
    let run_dir = resolve_run_dir(
        &run.output_dir,
        run_id,
        override_dir,
        Some(&settings.storage_path),
        Some(storage.db_path()),
    );
    let runtime = storage.fetch_run_runtime(run_id)?;
    let (total, fetched, failed) = storage.fetch_run_stats(run_id)?;
    let pid = runtime.as_ref().and_then(|r| r.pid);
    let is_running = pid.is_some_and(pid_is_running);
    let log_path = runtime
        .as_ref()
        .and_then(|r| r.log_path.as_deref())
        .and_then(|p| resolve_stored_artifact_path(p, &run_dir, None, Some(storage.db_path())))
        .unwrap_or_else(|| run_dir.join("worker.log"));
    let synthesis_path = run_dir.join("synthesis.md");

    Ok(Some(RunView {
        run_id: run.run_id,
        prompt: run.prompt,
        created_at: run.created_at.to_rfc3339(),
        status: run.status,
        pid,
        is_process_running: is_running,
        output_dir: run_dir.display().to_string(),
        log_path: log_path.display().to_string(),
        synthesis_path: synthesis_path
            .exists()
            .then(|| synthesis_path.display().to_string()),
        urls: UrlCounts {
            total,
            fetched,
            failed,
        },
        started_at: runtime.as_ref().map(|r| r.started_at.to_rfc3339()),
        finished_at: runtime
            .as_ref()
            .and_then(|r| r.finished_at.map(|t| t.to_rfc3339())),
        exit_code: runtime.as_ref().and_then(|r| r.exit_code),
    }))
}

fn print_run_view(view: &RunView) {
    let pid = view
        .pid
        .map(|p| p.to_string())
        .unwrap_or_else(|| "-".into());
    let state = if view.is_process_running {
        "running"
    } else {
        "not running"
    };
    println!("Run ID: {}", view.run_id);
    println!("Status: {}", view.status);
    println!("Process: {pid} ({state})");
    println!("Prompt: {}", view.prompt);
    let UrlCounts {
        total,
        fetched,
        failed,
    } = view.urls;
    println!("URLs: total={total} fetched={fetched} failed={failed}");
    println!("Output Dir: {}", view.output_dir);
    println!("Log: {}", view.log_path);
    if let Some(path) = &view.synthesis_path {
        println!("Synthesis: {path}");
    }
}

fn tail_text(path: &Path, max_lines: usize) -> String {
    if max_lines == 0 || !path.exists() {
        return String::new();
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}
