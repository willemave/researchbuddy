//! CLI entrypoint and command dispatch (`clap`).

pub mod chatgpt;
pub mod doctor;
pub mod setup;
pub mod skills;
pub mod tap;

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::cli::chatgpt::build_chatgpt_continue_url;
use crate::cli::doctor::{
    format_doctor_report, format_setup_report, has_doctor_failures, pid_is_running,
    run_doctor_checks, run_setup_repairs,
};
use crate::cli::setup::{run_setup, SetupArgs};
use crate::cli::skills::{install_skill, SkillInstallRequest};
use crate::cli::tap::{detect_github_remote, export_tap_repository, TapExportRequest};
use crate::config::Settings;
use crate::constants::{expand_tilde, APP_VERSION};
use crate::domain::{
    PodcastEpisode, ResearchMode, ReviewRunRequest, RunRecord, RunRuntimeRecord, RunStatus,
    XLaneSize,
};
use crate::llm::{LlmRunner, LocalHarnessRunner};
use crate::pipeline::{
    answer_followup_question, load_followup_memory, refresh_cards_for_question, run_review,
    ReviewDeps, StdoutReporter,
};
use crate::providers::browser::build_http_client;
use crate::providers::media::{
    audio::transcribe_audio_file,
    podcast::{extract_podcast_transcript, is_transcribable_podcast_url},
    youtube::{extract_youtube_transcript, is_youtube_url},
};
use crate::storage::{
    build_run_dir_name, build_run_paths, resolve_run_dir, resolve_stored_artifact_path, Storage,
};

#[derive(Parser, Debug)]
#[command(
    name = "researchbuddy",
    version = APP_VERSION,
    about = "Start one ResearchBuddy prompt at a time, follow up on it, and inspect local runtime state."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum CliDomain {
    /// Local services and providers (doctors, optometrists, contractors, vets).
    Services,
    /// Products, ecommerce, gear, and appliances.
    Product,
    /// Restaurants, cafes, bars, and food guides.
    Dining,
    /// Software, developer tools, engineering, and AI.
    Tech,
    /// Scientific papers, medicine, benchmarks, and academic literature.
    Science,
    /// Companies, markets, filings, and finance.
    Business,
    /// Broad open-ended research.
    General,
}

impl From<CliDomain> for ResearchMode {
    fn from(d: CliDomain) -> Self {
        match d {
            CliDomain::Services => Self::Services,
            CliDomain::Product => Self::Product,
            CliDomain::Dining => Self::Dining,
            CliDomain::Tech => Self::Tech,
            CliDomain::Science => Self::Science,
            CliDomain::Business => Self::Business,
            CliDomain::General => Self::General,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Start a new research prompt in the background and make it current.
    Start(StartArgs),

    /// Answer a follow-up question from the current completed run.
    Followup(FollowupArgs),

    /// Print status for the current run.
    Status(StatusArgs),

    /// Watch the current run until it completes or fails.
    Watch(WatchArgs),

    /// Choose a search provider, test it and save it.
    Setup(SetupArgs),

    /// Run environment readiness checks and optionally repair local setup first.
    Doctor(DoctorArgs),

    /// List saved prompts and mark the current run.
    List(ListArgs),

    /// Install bundled ResearchBuddy skills into local agent runtimes.
    Skills(SkillsCommand),

    /// Run a research prompt directly in the foreground.
    #[command(hide = true)]
    Run(StartArgs),

    /// Internal background worker entrypoint.
    #[command(name = "_worker", hide = true)]
    Worker(WorkerArgs),

    /// Transcribe a local audio file, YouTube URL, or podcast URL.
    #[command(hide = true)]
    Transcribe(TranscribeArgs),

    /// Generate Homebrew tap publishing assets.
    #[command(hide = true)]
    Tap(TapCommand),
}

#[derive(Args, Debug)]
pub struct StartArgs {
    /// Research question or product to investigate.
    pub prompt: Option<String>,

    /// Read the run prompt from a UTF-8 text file.
    #[arg(long = "prompt-file")]
    pub prompt_file: Option<PathBuf>,

    /// Research domain for source routing and synthesis framing (required).
    #[arg(long = "domain", value_enum, required = true)]
    pub domain: CliDomain,

    /// Search X for posts by people with direct experience. Needs X_BEARER_TOKEN.
    /// Default: small for tech and business, off for other domains.
    #[arg(long = "x", value_enum)]
    pub x: Option<XLaneSize>,

    /// Maximum total URLs to process.
    #[arg(long = "max-urls")]
    pub max_urls: Option<usize>,

    /// Maximum parallel lanes/agents.
    #[arg(long = "max-agents")]
    pub max_agents: Option<usize>,

    /// Allow headful fallback if headless is blocked (default: true).
    #[arg(
        long = "headful",
        overrides_with = "no_headful",
        default_value_t = false
    )]
    pub headful: bool,

    /// Disable headful fallback if headless is blocked.
    #[arg(long = "no-headful", default_value_t = false)]
    pub no_headful: bool,

    /// Navigation timeout in milliseconds.
    #[arg(long = "timeout-ms")]
    pub timeout_ms: Option<u64>,

    /// Base output directory.
    #[arg(long = "output-dir")]
    pub output_dir: Option<PathBuf>,

    /// Override model for the lane planner agent.
    #[arg(long = "planner-model")]
    pub planner_model: Option<String>,

    /// Override model for sub-agents.
    #[arg(long = "sub-agent-model")]
    pub sub_agent_model: Option<String>,

    /// Print machine-readable JSON.
    #[arg(long = "json", default_value_t = false)]
    pub json_output: bool,
}

#[derive(Args, Debug)]
pub struct FollowupArgs {
    /// Follow-up question to answer from saved memory.
    pub question: Option<String>,

    /// Use an explicit run instead of current.
    #[arg(long = "run-id")]
    pub run_id: Option<String>,

    /// Read the follow-up question from a UTF-8 text file.
    #[arg(long = "question-file")]
    pub question_file: Option<PathBuf>,

    /// Base output directory override.
    #[arg(long = "output-dir")]
    pub output_dir: Option<PathBuf>,

    /// Write the final text output to an explicit file path.
    #[arg(long = "result-file")]
    pub result_file: Option<PathBuf>,

    /// Override model for answering follow-ups.
    #[arg(long = "sub-agent-model")]
    pub sub_agent_model: Option<String>,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Use an explicit run instead of current.
    #[arg(long = "run-id")]
    pub run_id: Option<String>,

    /// Base output directory override.
    #[arg(long = "output-dir")]
    pub output_dir: Option<PathBuf>,

    /// Print machine-readable JSON.
    #[arg(long = "json", default_value_t = false)]
    pub json_output: bool,
}

#[derive(Args, Debug)]
pub struct WatchArgs {
    /// Use an explicit run instead of current.
    #[arg(long = "run-id")]
    pub run_id: Option<String>,

    /// Base output directory override.
    #[arg(long = "output-dir")]
    pub output_dir: Option<PathBuf>,

    /// Polling interval in seconds.
    #[arg(long = "interval", default_value_t = 5.0)]
    pub interval: f64,

    /// Maximum seconds to watch before exiting with timeout (exit code 124).
    #[arg(long = "timeout")]
    pub timeout: Option<f64>,

    /// Initial log lines to print.
    #[arg(long = "lines", default_value_t = 40)]
    pub lines: usize,
}

#[derive(Args, Debug)]
pub struct DoctorArgs {
    /// Run setup actions and repair stale runs before re-running doctor checks.
    #[arg(long = "fix", default_value_t = false)]
    pub fix: bool,

    /// Kept for compatibility with Python CLI flags.
    #[arg(
        long = "install-playwright",
        overrides_with = "skip_playwright",
        default_value_t = false
    )]
    pub install_playwright: bool,

    /// Kept for compatibility with Python CLI flags.
    #[arg(long = "skip-playwright", default_value_t = false)]
    pub skip_playwright: bool,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Maximum runs to list.
    #[arg(long = "limit", default_value_t = 20)]
    pub limit: usize,

    /// Print machine-readable JSON.
    #[arg(long = "json", default_value_t = false)]
    pub json_output: bool,
}

#[derive(Args, Debug)]
pub struct SkillsCommand {
    #[command(subcommand)]
    pub command: SkillsSubcommand,
}

#[derive(Subcommand, Debug)]
pub enum SkillsSubcommand {
    /// Install the bundled research skill into a supported local agent.
    Install(SkillsInstallArgs),
}

#[derive(Args, Debug)]
pub struct SkillsInstallArgs {
    /// Agent target (openclaw).
    pub agent: String,

    /// Install scope: shared or workspace.
    #[arg(long = "scope", default_value = "shared")]
    pub scope: String,

    /// Install method: auto, symlink, or copy.
    #[arg(long = "method", default_value = "auto")]
    pub method: String,

    /// Explicit skill directory containing SKILL.md.
    #[arg(long = "source")]
    pub source: Option<PathBuf>,

    /// OpenClaw workspace path when --scope workspace is used.
    #[arg(long = "workspace")]
    pub workspace: Option<PathBuf>,

    /// Replace an existing target skill.
    #[arg(long = "force", default_value_t = false)]
    pub force: bool,

    /// Show the install plan without writing.
    #[arg(long = "dry-run", default_value_t = false)]
    pub dry_run: bool,

    /// Print machine-readable JSON.
    #[arg(long = "json", default_value_t = false)]
    pub json_output: bool,
}

#[derive(Args, Debug)]
pub struct WorkerArgs {
    /// Precreated run identifier.
    pub run_id: String,

    /// Serialized run request JSON file.
    #[arg(long = "request-file")]
    pub request_file: PathBuf,
}

#[derive(Args, Debug)]
pub struct TranscribeArgs {
    /// Local audio file path or supported URL.
    pub source: String,

    /// Transcription input type: auto, youtube, podcast, or audio.
    #[arg(long = "type", default_value = "auto")]
    pub source_type: String,

    /// Override Whisper model name.
    #[arg(long = "whisper-model")]
    pub whisper_model: Option<String>,

    /// Write transcript output to a file.
    #[arg(long = "result-file")]
    pub result_file: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct TapCommand {
    #[command(subcommand)]
    pub command: TapSubcommand,
}

#[derive(Subcommand, Debug)]
pub enum TapSubcommand {
    /// Write a Homebrew tap repo with formula, docs, and workflow.
    Export(TapExportArgs),
}

#[derive(Args, Debug)]
pub struct TapExportArgs {
    #[arg(long = "output-dir")]
    pub output_dir: Option<PathBuf>,
    #[arg(long = "github-owner")]
    pub github_owner: Option<String>,
    #[arg(long = "source-repo")]
    pub source_repo: Option<String>,
    #[arg(long = "tap-repo", default_value = "homebrew-researchbuddy")]
    pub tap_repo: String,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        use clap::CommandFactory;
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };

    let settings = Settings::load();
    init_tracing(&settings.log_level);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let code = rt.block_on(dispatch(command, settings))?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn init_tracing(level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        // chromiumoxide warns about every Chrome message newer than its own protocol copy.
        EnvFilter::new(format!(
            "{},chromiumoxide=error",
            level.to_ascii_lowercase()
        ))
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn dispatch(command: Commands, settings: Settings) -> Result<i32> {
    let storage = Storage::new(settings.database_path.clone());
    match command {
        Commands::Start(args) => handle_start(args, &settings, &storage),
        Commands::Run(args) => handle_foreground_run(args, settings).await,
        Commands::Worker(args) => handle_worker(args, settings).await,
        Commands::List(args) => handle_list(args, &storage),
        Commands::Status(args) => handle_status(args, &settings, &storage),
        Commands::Watch(args) => handle_watch(args, &settings, &storage).await,
        Commands::Setup(args) => run_setup(args, &settings).await,
        Commands::Doctor(args) => handle_doctor(args, &settings, &storage),
        Commands::Followup(args) => handle_followup(args, &settings, &storage).await,
        Commands::Skills(cmd) => match cmd.command {
            SkillsSubcommand::Install(args) => handle_skills_install(args),
        },
        Commands::Transcribe(args) => handle_transcribe(args, &settings).await,
        Commands::Tap(cmd) => match cmd.command {
            TapSubcommand::Export(args) => handle_tap_export(args),
        },
    }
}

fn handle_start(args: StartArgs, settings: &Settings, storage: &Storage) -> Result<i32> {
    let prompt = resolve_text_input(
        args.prompt.as_deref(),
        args.prompt_file.as_deref(),
        "prompt",
    )?;
    // Report bad settings here, not later in a background worker log.
    settings.effective_search_provider()?;
    settings.effective_x_lane(args.x, XLaneSize::Off)?;
    storage.init_db()?;

    let mut request = build_run_request(&prompt, &args, settings);
    let run_id = Uuid::new_v4().simple().to_string();
    let created_at = Utc::now();
    let run_dir_name = build_run_dir_name(&request.prompt, &run_id, created_at);
    let run_dir = request.output_dir.join(&run_dir_name);
    let log_path = run_dir.join("worker.log");
    request.run_dir_name = Some(run_dir_name);

    let run_record = RunRecord {
        run_id: run_id.clone(),
        prompt: request.prompt.clone(),
        created_at,
        status: RunStatus::InProgress,
        max_urls: request.max_urls,
        max_agents: request.max_agents,
        headful: request.headful,
        output_dir: run_dir.clone(),
    };
    let initial_runtime = RunRuntimeRecord {
        run_id: run_id.clone(),
        pid: Some(std::process::id()),
        log_path: Some(log_path.clone()),
        started_at: created_at,
        updated_at: created_at,
        finished_at: None,
        exit_code: None,
    };

    if let Some((live_id, pid)) =
        storage.admit_start_run(&run_record, &initial_runtime, "default", pid_is_running)?
    {
        println!(
            "Run already in progress: {live_id} (pid {pid}). Use `researchbuddy status` or `researchbuddy watch`."
        );
        return Ok(1);
    }

    let launch_res: Result<(PathBuf, PathBuf, u32)> = (|| {
        let run_paths = build_run_paths(
            &request.output_dir,
            &run_id,
            Some(&request.prompt),
            Some(created_at),
            request.run_dir_name.as_deref(),
        )?;
        let request_file = run_paths.run.join("request.json");
        fs::write(&request_file, serde_json::to_string_pretty(&request)?)?;
        let worker_log = run_paths.run.join("worker.log");
        let pid = spawn_worker(&run_id, &request_file, &worker_log)?;
        record_runtime_start(storage, &run_id, Some(pid), &worker_log)?;
        Ok((run_paths.run, worker_log, pid))
    })();

    let (actual_run_dir, actual_log_path, pid) = match launch_res {
        Ok(ok) => ok,
        Err(err) => {
            let _ = storage.update_run_status(&run_id, RunStatus::Failed);
            let _ = storage.finish_run_runtime(&run_id, 1);
            return Err(err);
        }
    };

    let status_cmd = format!("researchbuddy status --run-id {run_id}");
    let watch_cmd = format!("researchbuddy watch --run-id {run_id}");

    if args.json_output {
        let payload = json!({
            "run_id": run_id,
            "pid": pid,
            "prompt": request.prompt,
            "status": run_record.status.as_str(),
            "output_dir": actual_run_dir.display().to_string(),
            "log_path": actual_log_path.display().to_string(),
            "status_command": status_cmd,
            "watch_command": watch_cmd,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }

    println!("ResearchBuddy started");
    println!("Run ID: {run_id}");
    println!("PID: {pid}");
    println!("Prompt: {}", truncate_text(&request.prompt, 120));
    println!("Status: {status_cmd}");
    println!("Watch: {watch_cmd}");
    println!("Log: {}", actual_log_path.display());
    Ok(0)
}

async fn handle_foreground_run(args: StartArgs, settings: Settings) -> Result<i32> {
    let prompt = resolve_text_input(
        args.prompt.as_deref(),
        args.prompt_file.as_deref(),
        "prompt",
    )?;
    let request = build_run_request(&prompt, &args, &settings);
    let llm: Arc<dyn LlmRunner> = Arc::new(LocalHarnessRunner::new(settings.clone()));
    let reporter = Arc::new(StdoutReporter::new());
    let deps = ReviewDeps::from_settings(settings, llm, reporter, request.headful)?;
    let result = run_review(&request, &deps, None, true).await?;
    deps.storage.set_current_run_id(&result.run_id, "default")?;
    println!("{}", result.synthesis_markdown);
    Ok(0)
}

async fn handle_worker(args: WorkerArgs, settings: Settings) -> Result<i32> {
    let storage = Storage::new(settings.database_path.clone());
    let run_id = args.run_id.clone();

    let res: Result<()> = async {
        let raw = fs::read_to_string(&args.request_file).with_context(|| {
            format!(
                "failed reading request file {}",
                args.request_file.display()
            )
        })?;
        let request: ReviewRunRequest = serde_json::from_str(&raw)?;
        let run_paths = build_run_paths(
            &request.output_dir,
            &run_id,
            Some(&request.prompt),
            None,
            request.run_dir_name.as_deref(),
        )?;
        let log_path = run_paths.run.join("worker.log");
        record_runtime_start(&storage, &run_id, Some(std::process::id()), &log_path)?;

        let llm: Arc<dyn LlmRunner> = Arc::new(LocalHarnessRunner::new(settings.clone()));
        let reporter = Arc::new(StdoutReporter::new());
        let deps = ReviewDeps::from_settings(settings, llm, reporter, request.headful)?;

        run_review(&request, &deps, Some(run_id.clone()), false).await?;
        Ok(())
    }
    .await;

    let exit_code = if res.is_ok() { 0 } else { 1 };
    if res.is_err() {
        let _ = storage.update_run_status(&run_id, RunStatus::Failed);
    }
    let _ = storage.finish_run_runtime(&run_id, exit_code);
    res?;
    Ok(0)
}

fn handle_list(args: ListArgs, storage: &Storage) -> Result<i32> {
    storage.init_db()?;
    let records = storage.list_runs(args.limit.max(1))?;
    let current = storage.fetch_current_run_id("default")?;

    if args.json_output {
        let items: Vec<_> = records
            .iter()
            .map(|r| {
                json!({
                    "run_id": r.run_id,
                    "created_at": r.created_at.to_rfc3339(),
                    "status": r.status.as_str(),
                    "prompt": r.prompt,
                    "is_current": current.as_deref() == Some(r.run_id.as_str()),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(0);
    }

    if records.is_empty() {
        println!("No runs found.");
        return Ok(0);
    }

    println!("# Runs\n");
    for r in records {
        let marker = if current.as_deref() == Some(r.run_id.as_str()) {
            "*"
        } else {
            " "
        };
        let created = r.created_at.format("%Y-%m-%d %H:%M");
        println!(
            "{marker} {}  {created}  {}  {}",
            r.run_id,
            r.status,
            truncate_text(&r.prompt, 72)
        );
    }
    Ok(0)
}

fn handle_status(args: StatusArgs, settings: &Settings, storage: &Storage) -> Result<i32> {
    let Some(run_id) = resolve_run_id(storage, args.run_id.as_deref())? else {
        println!("No current run. Start one with `researchbuddy start \"research prompt\"`.");
        return Ok(1);
    };
    let Some(payload) =
        build_status_payload(storage, settings, &run_id, args.output_dir.as_deref())?
    else {
        println!("Run not found: {run_id}");
        return Ok(1);
    };
    if args.json_output {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        print_status_payload(&payload);
    }
    Ok(0)
}

async fn handle_watch(args: WatchArgs, settings: &Settings, storage: &Storage) -> Result<i32> {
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
        let Some(payload) =
            build_status_payload(storage, settings, &run_id, args.output_dir.as_deref())?
        else {
            println!("Run not found: {run_id}");
            return Ok(1);
        };
        let log_path = PathBuf::from(payload["log_path"].as_str().unwrap_or(""));
        let is_first_poll = !printed_initial;

        if !printed_initial {
            print_status_payload(&payload);
            let initial = tail_text(&log_path, args.lines);
            if !initial.is_empty() {
                println!("\n{initial}");
            }
            last_size = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
            printed_initial = true;
        } else if let Ok(meta) = fs::metadata(&log_path) {
            if meta.len() > last_size {
                if let Ok(mut f) = fs::File::open(&log_path) {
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

        let status = payload["status"].as_str().unwrap_or("");
        if status == "completed" || status == "failed" {
            if !is_first_poll {
                println!();
                print_status_payload(&payload);
            }
            return Ok(if status == "completed" { 0 } else { 1 });
        }

        if status == "in_progress"
            && !payload["pid"].is_null()
            && payload["is_process_running"].as_bool() == Some(false)
        {
            println!("\nRun worker is no longer running while status is in_progress. Run `researchbuddy doctor --fix` to mark stale runs failed.");
            print_status_payload(&payload);
            return Ok(1);
        }

        if let Some(timeout_s) = args.timeout {
            if started.elapsed().as_secs_f64() >= timeout_s {
                println!("\nTimed out after {timeout_s}s while watching run.");
                print_status_payload(&payload);
                return Ok(124);
            }
        }

        tokio::time::sleep(interval).await;
    }
}

fn handle_doctor(args: DoctorArgs, settings: &Settings, storage: &Storage) -> Result<i32> {
    let mut setup_failed = false;
    if args.fix {
        let (actions, repaired) = run_setup_repairs(settings, storage);
        println!("{}", format_setup_report(&actions));
        println!();
        setup_failed = has_doctor_failures(&actions);
        if repaired > 0 {
            println!("Repaired {repaired} stale run record(s).");
        }
    }

    let checks = run_doctor_checks(settings);
    println!("{}", format_doctor_report(&checks));
    println!();
    println!("{}", current_run_report(storage));

    if setup_failed || has_doctor_failures(&checks) {
        Ok(1)
    } else {
        Ok(0)
    }
}

async fn handle_followup(
    args: FollowupArgs,
    settings: &Settings,
    storage: &Storage,
) -> Result<i32> {
    let question = resolve_text_input(
        args.question.as_deref(),
        args.question_file.as_deref(),
        "question",
    )?;
    let Some(run_id) = resolve_run_id(storage, args.run_id.as_deref())? else {
        println!("No current run. Start one with `researchbuddy start \"research prompt\"`.");
        return Ok(1);
    };

    println!("Loading run {run_id} for follow-up.");
    storage.init_db()?;
    let Some(run_record) = storage.fetch_run(&run_id)? else {
        println!("Run not found: {run_id}");
        return Ok(1);
    };
    let run_dir = resolve_run_dir(
        &run_record.output_dir,
        &run_id,
        args.output_dir.as_deref(),
        Some(&settings.storage_path),
        Some(storage.db_path()),
    );
    let synthesis_path = run_dir.join("synthesis.md");
    if !synthesis_path.exists() {
        println!("Synthesis not found: {}", synthesis_path.display());
        return Ok(1);
    }
    let synthesis_md = fs::read_to_string(&synthesis_path)?;
    let memory = load_followup_memory(
        storage,
        &run_id,
        &run_dir,
        &run_record.prompt,
        &synthesis_md,
        settings,
    )?;
    let memory = refresh_cards_for_question(&memory, storage, &run_dir, &question, settings)?;

    println!(
        "Running follow-up answer for: \"{}\"",
        truncate_text(&question, 80)
    );
    let llm = LocalHarnessRunner::new(settings.clone());
    let answer = answer_followup_question(
        &memory,
        &question,
        settings,
        &llm,
        args.sub_agent_model.as_deref(),
    )
    .await?;

    if let Some(ref rf) = args.result_file {
        if let Some(parent) = rf.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::write(rf, &answer)?;
        println!("Result file: {}", rf.display());
    }
    println!("{answer}\n");
    println!(
        "Continue this conversation in ChatGPT: {}",
        build_chatgpt_continue_url(&answer)
    );
    Ok(0)
}

fn handle_skills_install(args: SkillsInstallArgs) -> Result<i32> {
    if args.agent != "openclaw" {
        bail!("agent must be openclaw");
    }
    if !matches!(args.scope.as_str(), "shared" | "workspace") {
        bail!("scope must be one of: shared, workspace");
    }
    let method = match args.method.as_str() {
        "auto" => {
            if args.scope == "workspace" {
                "copy".to_string()
            } else {
                "symlink".to_string()
            }
        }
        "symlink" | "copy" => args.method.clone(),
        _ => bail!("method must be one of: auto, symlink, copy"),
    };

    let result = install_skill(&SkillInstallRequest {
        agent: args.agent,
        scope: args.scope,
        method,
        source_path: args.source,
        workspace_path: args.workspace,
        force: args.force,
        dry_run: args.dry_run,
    });

    if args.json_output {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("Status: {}", result.status);
        println!("Skill: {}", result.skill_name);
        println!("Agent: {}", result.agent);
        println!("Scope: {}", result.scope);
        println!("Method: {}", result.method);
        if let Some(ref src) = result.source_path {
            println!("Source: {}", src.display());
        }
        println!("Target: {}", result.target_path.display());
        println!("Detail: {}", result.detail);
        if !result.next_steps.is_empty() {
            println!("Next steps:");
            for step in &result.next_steps {
                println!("- {step}");
            }
        }
    }

    Ok(if result.ok { 0 } else { 1 })
}

async fn handle_transcribe(args: TranscribeArgs, settings: &Settings) -> Result<i32> {
    let resolved_type = if args.source_type != "auto" {
        args.source_type.as_str()
    } else if expand_tilde(&args.source).is_file() {
        "audio"
    } else if is_youtube_url(&args.source) {
        "youtube"
    } else if is_transcribable_podcast_url(&args.source) {
        "podcast"
    } else {
        bail!("could not infer transcription type; pass --type audio, --type youtube, or --type podcast");
    };

    let model = args
        .whisper_model
        .as_deref()
        .unwrap_or(&settings.whisper_model);
    let temp = tempfile::tempdir()?;
    let transcript = match resolved_type {
        "audio" => transcribe_audio_file(&expand_tilde(&args.source), model).await?,
        "youtube" => {
            let (_, _, t) = extract_youtube_transcript(
                &args.source,
                &temp.path().join("audio"),
                &temp.path().join("transcripts"),
                model,
            )
            .await?;
            t
        }
        "podcast" => {
            let client = build_http_client()?;
            let (_, _, t) = extract_podcast_transcript(
                &client,
                &PodcastEpisode {
                    url: args.source.clone(),
                    title: None,
                    audio_url: None,
                },
                &temp.path().join("audio"),
                &temp.path().join("transcripts"),
                model,
            )
            .await?;
            t
        }
        other => bail!("unsupported transcription type: {other}"),
    };

    if let Some(ref rf) = args.result_file {
        if let Some(parent) = rf.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::write(rf, &transcript)?;
        println!("Result file: {}", rf.display());
    }
    println!("{transcript}");
    Ok(0)
}

fn handle_tap_export(args: TapExportArgs) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let detected = detect_github_remote(&cwd);
    let owner = args
        .github_owner
        .or_else(|| detected.as_ref().map(|(o, _)| o.clone()));
    let repo = args
        .source_repo
        .or_else(|| detected.as_ref().map(|(_, r)| r.clone()));

    let (Some(github_owner), Some(source_repo)) = (owner, repo) else {
        println!("Could not infer GitHub owner/repo from git remote origin.");
        println!("Pass --github-owner and --source-repo explicitly.");
        return Ok(1);
    };

    let output_dir = args
        .output_dir
        .unwrap_or_else(|| cwd.parent().unwrap_or(&cwd).join(&args.tap_repo));
    let req = TapExportRequest {
        output_dir: output_dir.clone(),
        github_owner,
        source_repo,
        tap_repo: args.tap_repo,
        version: APP_VERSION.to_string(),
        app_description: "Fast Rust deep-research CLI with multi-lane search and cited synthesis"
            .to_string(),
    };
    let files = export_tap_repository(&req)?;
    println!("ResearchBuddy tap repository exported");
    println!("Output: {}", output_dir.display());
    for p in files {
        let rel = p.strip_prefix(&output_dir).unwrap_or(&p);
        println!("- {}", rel.display());
    }
    Ok(0)
}

fn build_run_request(prompt: &str, args: &StartArgs, settings: &Settings) -> ReviewRunRequest {
    let mode: ResearchMode = args.domain.into();
    ReviewRunRequest {
        prompt: prompt.to_string(),
        max_urls: args.max_urls.unwrap_or(settings.max_urls).clamp(1, 1000),
        max_agents: args.max_agents.unwrap_or(settings.max_agents).clamp(1, 25),
        headful: args.headful || (!args.no_headful && settings.headful),
        navigation_timeout_ms: args
            .timeout_ms
            .unwrap_or(settings.navigation_timeout_ms)
            .clamp(1000, 120_000),
        output_dir: args
            .output_dir
            .clone()
            .unwrap_or_else(|| settings.storage_path.clone()),
        research_mode: Some(mode),
        x_lane: args.x,
        planner_model: args.planner_model.clone(),
        sub_agent_model: args.sub_agent_model.clone(),
        run_dir_name: None,
    }
}

fn resolve_text_input(
    value: Option<&str>,
    file_path: Option<&Path>,
    field_name: &str,
) -> Result<String> {
    if value.is_some() && file_path.is_some() {
        bail!("pass either the {field_name} argument or --{field_name}-file, not both");
    }
    if let Some(path) = file_path {
        if !path.exists() {
            bail!("{field_name} file not found: {}", path.display());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("could not read {field_name} file {}", path.display()))?;
        let cleaned = raw.trim().to_string();
        if cleaned.is_empty() {
            bail!("{field_name} file is empty: {}", path.display());
        }
        return Ok(cleaned);
    }
    let cleaned = value.unwrap_or("").trim().to_string();
    if cleaned.is_empty() {
        bail!("missing {field_name}; pass it as an argument or provide --{field_name}-file");
    }
    Ok(cleaned)
}

fn resolve_run_id(storage: &Storage, explicit: Option<&str>) -> Result<Option<String>> {
    if let Some(id) = explicit.filter(|s| !s.trim().is_empty()) {
        return Ok(Some(id.to_string()));
    }
    storage.fetch_current_run_id("default")
}

fn record_runtime_start(
    storage: &Storage,
    run_id: &str,
    pid: Option<u32>,
    log_path: &Path,
) -> Result<()> {
    let now = Utc::now();
    storage.upsert_run_runtime(&RunRuntimeRecord {
        run_id: run_id.to_string(),
        pid,
        log_path: Some(log_path.to_path_buf()),
        started_at: now,
        updated_at: now,
        finished_at: None,
        exit_code: None,
    })
}

fn spawn_worker(run_id: &str, request_file: &Path, log_path: &Path) -> Result<u32> {
    if let Some(parent) = log_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let log_err = log_file.try_clone()?;

    let exe = std::env::current_exe().context("failed to locate researchbuddy binary")?;
    let mut cmd = Command::new(exe);
    cmd.args([
        "_worker",
        run_id,
        "--request-file",
        &request_file.to_string_lossy(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::from(log_file))
    .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid() is async-signal-safe and detaches the worker into its own session.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    let child = cmd
        .spawn()
        .context("failed to spawn detached worker process")?;
    Ok(child.id())
}

fn build_status_payload(
    storage: &Storage,
    settings: &Settings,
    run_id: &str,
    override_dir: Option<&Path>,
) -> Result<Option<serde_json::Value>> {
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

    Ok(Some(json!({
        "run_id": run.run_id,
        "prompt": run.prompt,
        "created_at": run.created_at.to_rfc3339(),
        "status": run.status.as_str(),
        "pid": pid,
        "is_process_running": is_running,
        "output_dir": run_dir.display().to_string(),
        "log_path": log_path.display().to_string(),
        "synthesis_path": synthesis_path.exists().then(|| synthesis_path.display().to_string()),
        "urls": { "total": total, "fetched": fetched, "failed": failed },
        "started_at": runtime.as_ref().map(|r| r.started_at.to_rfc3339()),
        "finished_at": runtime.as_ref().and_then(|r| r.finished_at.map(|t| t.to_rfc3339())),
        "exit_code": runtime.as_ref().and_then(|r| r.exit_code),
    })))
}

fn print_status_payload(payload: &serde_json::Value) {
    let pid_str = payload["pid"]
        .as_u64()
        .map(|p| p.to_string())
        .unwrap_or_else(|| "-".into());
    let proc_label = if payload["is_process_running"].as_bool() == Some(true) {
        "running"
    } else {
        "not running"
    };
    println!("Run ID: {}", payload["run_id"].as_str().unwrap_or(""));
    println!("Status: {}", payload["status"].as_str().unwrap_or(""));
    println!("Process: {pid_str} ({proc_label})");
    println!("Prompt: {}", payload["prompt"].as_str().unwrap_or(""));
    println!(
        "URLs: total={} fetched={} failed={}",
        payload["urls"]["total"].as_u64().unwrap_or(0),
        payload["urls"]["fetched"].as_u64().unwrap_or(0),
        payload["urls"]["failed"].as_u64().unwrap_or(0),
    );
    println!(
        "Output Dir: {}",
        payload["output_dir"].as_str().unwrap_or("")
    );
    println!("Log: {}", payload["log_path"].as_str().unwrap_or(""));
    if let Some(s) = payload["synthesis_path"].as_str() {
        println!("Synthesis: {s}");
    }
}

fn current_run_report(storage: &Storage) -> String {
    let Ok(Some(run_id)) = storage.fetch_current_run_id("default") else {
        return "Current run: none".into();
    };
    let Ok(Some(run)) = storage.fetch_run(&run_id) else {
        return format!("Current run: {run_id} (missing run record)");
    };
    let pid = storage
        .fetch_run_runtime(&run_id)
        .ok()
        .flatten()
        .and_then(|r| r.pid);
    let proc_label = if pid.is_some_and(pid_is_running) {
        "running"
    } else {
        "not running"
    };
    let pid_str = pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into());
    format!(
        "Current run: {run_id} ({}, pid {pid_str} {proc_label})",
        run.status
    )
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

fn truncate_text(value: &str, limit: usize) -> String {
    let compact = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= limit {
        return compact;
    }
    let prefix: String = compact.chars().take(limit.saturating_sub(3)).collect();
    format!("{prefix}...")
}
