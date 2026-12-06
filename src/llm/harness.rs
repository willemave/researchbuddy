//! Async subprocess bridge to local coding-agent harnesses (`codex`, `claude`, `amp`, or custom).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tempfile::NamedTempFile;
use tokio::process::Command;

use crate::config::Settings;
use crate::domain::LlmUsage;

pub const RESEARCHBUDDY_CODEX_HOME_ENV: &str = "RESEARCHBUDDY_CODEX_HOME";
pub const RESEARCHBUDDY_CLAUDE_CONFIG_DIR_ENV: &str = "RESEARCHBUDDY_CLAUDE_CONFIG_DIR";

pub const DEFAULT_OPENAI_STRONG_MODEL: &str = "gpt-6.2-sol";
pub const DEFAULT_OPENAI_FAST_MODEL: &str = "gpt-6.1-terra";
pub const DEFAULT_CLAUDE_STRONG_MODEL: &str = "opus";
pub const DEFAULT_CLAUDE_FAST_MODEL: &str = "sonnet";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelTier {
    /// Higher-capability model for lane planning, final synthesis, and follow-up Q&A.
    #[default]
    Strong,
    /// Efficient model for query refinement, lane/merge summaries, and media summaries.
    Fast,
}

#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub prompt: String,
    pub model_name: Option<String>,
    pub tier: ModelTier,
    pub output_schema: Option<Value>,
    pub timeout_seconds: Option<u64>,
    pub cwd: Option<PathBuf>,
}

impl LlmRequest {
    pub fn text(prompt: impl Into<String>, model_name: Option<String>) -> Self {
        Self {
            prompt: prompt.into(),
            model_name,
            tier: ModelTier::Strong,
            output_schema: None,
            timeout_seconds: None,
            cwd: None,
        }
    }

    pub fn structured(
        prompt: impl Into<String>,
        model_name: Option<String>,
        schema: Value,
    ) -> Self {
        Self {
            prompt: prompt.into(),
            model_name,
            tier: ModelTier::Strong,
            output_schema: Some(schema),
            timeout_seconds: None,
            cwd: None,
        }
    }

    pub fn with_tier(mut self, tier: ModelTier) -> Self {
        self.tier = tier;
        self
    }
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub message: String,
    pub usage: LlmUsage,
    pub thread_id: Option<String>,
}

#[async_trait]
pub trait LlmRunner: Send + Sync {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse>;
}

pub async fn run_structured<T: DeserializeOwned>(
    runner: &dyn LlmRunner,
    req: LlmRequest,
    label: &str,
) -> Result<(T, LlmResponse)> {
    let response = runner.run(req).await?;
    let json_text = strip_json_fences(&response.message);
    let parsed: T = serde_json::from_str(json_text)
        .with_context(|| format!("local agent output did not match schema for {label}"))?;
    Ok((parsed, response))
}

#[derive(Debug, Clone)]
pub struct LocalAgentHarness {
    pub name: String,
    pub executable: String,
    pub command_template: Option<String>,
}

pub fn detect_local_agent_harness(settings: &Settings) -> Option<(String, String)> {
    let harness = resolve_local_agent_harness(settings).ok()?;
    if let Ok(resolved) = which::which(&harness.executable) {
        return Some((harness.name, resolved.to_string_lossy().to_string()));
    }
    if Path::new(&harness.executable).exists() || harness.command_template.is_some() {
        return Some((harness.name, harness.executable));
    }
    None
}

pub fn resolve_local_agent_harness(settings: &Settings) -> Result<LocalAgentHarness> {
    let template = settings.agent_exec_command_template.trim();
    if !template.is_empty() {
        let executable = template
            .split_whitespace()
            .next()
            .unwrap_or("custom")
            .to_string();
        return Ok(LocalAgentHarness {
            name: normalize_harness_name(&executable),
            executable,
            command_template: Some(template.to_string()),
        });
    }

    if let Some(preferred) = resolved_exec_path(settings) {
        let name = normalize_harness_name(&preferred);
        if !matches!(name.as_str(), "codex" | "claude" | "amp") {
            bail!(
                "unsupported local agent harness '{}'; configure AGENT_EXEC_COMMAND_TEMPLATE for custom CLIs",
                preferred
            );
        }
        return Ok(LocalAgentHarness {
            name,
            executable: preferred,
            command_template: None,
        });
    }

    for candidate in &settings.agent_exec_candidates {
        let normalized = normalize_harness_name(candidate);
        if !matches!(normalized.as_str(), "codex" | "claude" | "amp") {
            continue;
        }
        if which::which(candidate).is_ok() {
            return Ok(LocalAgentHarness {
                name: normalized,
                executable: candidate.clone(),
                command_template: None,
            });
        }
    }

    bail!(
        "no supported local agent executable found (checked: {})",
        settings.agent_exec_candidates.join(", ")
    )
}

pub fn local_agent_env(harness_name: &str) -> HashMap<String, String> {
    local_agent_env_from(harness_name, std::env::vars().collect())
}

fn local_agent_env_from(
    harness_name: &str,
    mut env: HashMap<String, String>,
) -> HashMap<String, String> {
    match harness_name {
        "codex" => {
            if let Some(dir) = env
                .get(RESEARCHBUDDY_CODEX_HOME_ENV)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                env.insert("CODEX_HOME".to_string(), dir);
            }
        }
        "claude" => {
            if let Some(dir) = env
                .get(RESEARCHBUDDY_CLAUDE_CONFIG_DIR_ENV)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                env.insert("CLAUDE_CONFIG_DIR".to_string(), dir);
            }
        }
        _ => {}
    }
    env
}

#[derive(Debug, Clone)]
pub struct LocalHarnessRunner {
    settings: Settings,
}

impl LocalHarnessRunner {
    pub fn new(settings: Settings) -> Self {
        Self { settings }
    }
}

#[async_trait]
impl LlmRunner for LocalHarnessRunner {
    async fn run(&self, req: LlmRequest) -> Result<LlmResponse> {
        let harness = resolve_local_agent_harness(&self.settings)?;
        let timeout_secs = req
            .timeout_seconds
            .unwrap_or(self.settings.agent_timeout_seconds);
        let cwd = req
            .cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        if let Some(ref template) = harness.command_template {
            return run_custom_harness(&harness, template, &req, timeout_secs, &cwd).await;
        }

        match harness.name.as_str() {
            "codex" => run_codex_harness(&self.settings, &harness, &req, timeout_secs, &cwd).await,
            "claude" => {
                run_claude_harness(&self.settings, &harness, &req, timeout_secs, &cwd).await
            }
            "amp" => run_amp_harness(&self.settings, &harness, &req, timeout_secs, &cwd).await,
            other => bail!("unsupported local agent harness: {other}"),
        }
    }
}

fn build_codex_args(
    settings: &Settings,
    req: &LlmRequest,
    output_path: &Path,
    schema_path: Option<&Path>,
) -> Vec<String> {
    let model = resolve_effective_model(
        "codex",
        req.model_name.as_deref(),
        &settings.default_model,
        req.tier,
    );

    let mut args = vec![
        "exec".to_string(),
        "--json".to_string(),
        "--output-last-message".to_string(),
        output_path.to_string_lossy().to_string(),
    ];
    if let Some(m) = model {
        args.extend(["--model".to_string(), m.to_string()]);
    }
    if let Some(path) = schema_path {
        args.extend([
            "--output-schema".to_string(),
            path.to_string_lossy().to_string(),
        ]);
    }
    args.extend(codex_common_flags(settings));
    args.push(req.prompt.clone());
    args
}

async fn run_codex_harness(
    settings: &Settings,
    harness: &LocalAgentHarness,
    req: &LlmRequest,
    timeout_secs: u64,
    cwd: &Path,
) -> Result<LlmResponse> {
    let output_file = NamedTempFile::with_prefix("researchbuddy-codex-")?;
    let output_path = output_file.path().to_path_buf();

    let mut schema_file: Option<NamedTempFile> = None;
    if let Some(ref schema) = req.output_schema {
        let f = NamedTempFile::with_prefix("researchbuddy-codex-schema-")?;
        fs::write(f.path(), serde_json::to_string(schema)?)?;
        schema_file = Some(f);
    }
    let args = build_codex_args(
        settings,
        req,
        &output_path,
        schema_file.as_ref().map(|f| f.path()),
    );

    let (code, stdout, stderr) = run_subprocess(
        &harness.executable,
        &args,
        cwd,
        timeout_secs,
        &local_agent_env("codex"),
    )
    .await?;
    drop(schema_file);

    if code != 0 {
        let detail = extract_exec_failure_detail(&stdout, &stderr);
        bail!("local agent exec failed with exit code {code}: {detail}");
    }

    let message = read_codex_output_message(&output_path, &stdout)?;
    let (usage, thread_id) = parse_codex_exec_events(&stdout);
    Ok(LlmResponse {
        message,
        usage,
        thread_id,
    })
}

fn build_claude_args(settings: &Settings, req: &LlmRequest) -> Result<Vec<String>> {
    let mut args = vec![
        "--print".to_string(),
        req.prompt.clone(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];
    if let Some(model) = resolve_effective_model(
        "claude",
        req.model_name.as_deref(),
        &settings.default_model,
        req.tier,
    ) {
        args.extend(["--model".to_string(), model.to_string()]);
    }
    if let Some(ref schema) = req.output_schema {
        args.extend(["--json-schema".to_string(), serde_json::to_string(schema)?]);
    }
    args.extend(resolved_extra_args(settings));
    Ok(args)
}

async fn run_claude_harness(
    settings: &Settings,
    harness: &LocalAgentHarness,
    req: &LlmRequest,
    timeout_secs: u64,
    cwd: &Path,
) -> Result<LlmResponse> {
    let args = build_claude_args(settings, req)?;

    let (code, stdout, stderr) = run_subprocess(
        &harness.executable,
        &args,
        cwd,
        timeout_secs,
        &local_agent_env("claude"),
    )
    .await?;

    if code != 0 {
        let detail = extract_exec_failure_detail(&stdout, &stderr);
        bail!("local agent exec failed with exit code {code}: {detail}");
    }

    let (message, usage, thread_id) = parse_stream_json_result(&stdout)?;
    Ok(LlmResponse {
        message,
        usage,
        thread_id,
    })
}

async fn run_amp_harness(
    settings: &Settings,
    harness: &LocalAgentHarness,
    req: &LlmRequest,
    timeout_secs: u64,
    cwd: &Path,
) -> Result<LlmResponse> {
    let final_prompt = match &req.output_schema {
        Some(schema) => augment_prompt_for_json(&req.prompt, schema),
        None => req.prompt.clone(),
    };

    let mut args = vec![
        "--execute".to_string(),
        final_prompt,
        "--stream-json".to_string(),
    ];
    args.extend(resolved_extra_args(settings));

    let (code, stdout, stderr) = run_subprocess(
        &harness.executable,
        &args,
        cwd,
        timeout_secs,
        &local_agent_env("amp"),
    )
    .await?;

    if code != 0 {
        let detail = extract_exec_failure_detail(&stdout, &stderr);
        bail!("local agent exec failed with exit code {code}: {detail}");
    }

    let (message, usage, thread_id) = parse_stream_json_result(&stdout)?;
    Ok(LlmResponse {
        message,
        usage,
        thread_id,
    })
}

async fn run_custom_harness(
    harness: &LocalAgentHarness,
    template: &str,
    req: &LlmRequest,
    timeout_secs: u64,
    cwd: &Path,
) -> Result<LlmResponse> {
    let final_prompt = match &req.output_schema {
        Some(schema) => augment_prompt_for_json(&req.prompt, schema),
        None => req.prompt.clone(),
    };

    let prompt_file = NamedTempFile::with_prefix("researchbuddy-agent-prompt-")?;
    fs::write(prompt_file.path(), final_prompt.as_bytes())?;
    let output_file = NamedTempFile::with_prefix("researchbuddy-agent-output-")?;

    let mut schema_file: Option<NamedTempFile> = None;
    let schema_path_str = if let Some(ref schema) = req.output_schema {
        let f = NamedTempFile::with_prefix("researchbuddy-agent-schema-")?;
        fs::write(f.path(), serde_json::to_string(schema)?)?;
        let p = f.path().to_string_lossy().to_string();
        schema_file = Some(f);
        p
    } else {
        String::new()
    };

    let rendered = render_custom_template(
        template,
        &final_prompt,
        &prompt_file.path().to_string_lossy(),
        &output_file.path().to_string_lossy(),
        &schema_path_str,
        req.model_name.as_deref().unwrap_or(""),
        &cwd.to_string_lossy(),
    );

    let (code, stdout, stderr) = run_subprocess(
        "sh",
        &["-c".to_string(), rendered],
        cwd,
        timeout_secs,
        &local_agent_env(&harness.name),
    )
    .await?;
    drop(schema_file);

    if code != 0 {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("local agent exec failed with exit code {code}: {detail}");
    }

    let message = read_codex_output_message(output_file.path(), &stdout)?;
    Ok(LlmResponse {
        message,
        usage: LlmUsage {
            requests: 1,
            ..Default::default()
        },
        thread_id: None,
    })
}

async fn run_subprocess(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_secs: u64,
    env: &HashMap<String, String>,
) -> Result<(i32, String, String)> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .envs(env);

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn local agent executable '{program}'"))?;

    let output = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("local agent exec timed out after {timeout_secs} seconds"))?
        .with_context(|| format!("failed waiting on local agent executable '{program}'"))?;

    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    Ok((code, stdout, stderr))
}

fn read_codex_output_message(output_path: &Path, stdout: &str) -> Result<String> {
    if let Ok(text) = fs::read_to_string(output_path) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    let mut last_agent_message: Option<String> = None;
    for line in stdout.lines() {
        if let Ok(payload) = serde_json::from_str::<Value>(line) {
            if payload.get("type").and_then(Value::as_str) == Some("item.completed") {
                let item = &payload["item"];
                if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        last_agent_message = Some(text.trim().to_string());
                    }
                }
            }
        }
    }
    if let Some(msg) = last_agent_message {
        return Ok(msg);
    }

    if !stdout.trim().is_empty() {
        return Ok(stdout.trim().to_string());
    }
    bail!("local agent exec completed without a final message")
}

pub fn parse_codex_exec_events(stdout: &str) -> (LlmUsage, Option<String>) {
    let mut usage = LlmUsage {
        requests: 1,
        ..Default::default()
    };
    let mut thread_id = None;

    for line in stdout.lines() {
        let Ok(payload) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match payload.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                if let Some(tid) = payload.get("thread_id").and_then(Value::as_str) {
                    thread_id = Some(tid.to_string());
                }
            }
            Some("turn.completed") => {
                if let Some(u) = payload.get("usage") {
                    usage = usage_from_json(u);
                }
            }
            _ => {}
        }
    }
    (usage, thread_id)
}

pub fn parse_stream_json_result(stdout: &str) -> Result<(String, LlmUsage, Option<String>)> {
    let mut usage = LlmUsage {
        requests: 1,
        ..Default::default()
    };
    let mut session_id = None;
    let mut result_text: Option<String> = None;
    let mut last_text: Option<String> = None;

    for line in stdout.lines() {
        let Ok(payload) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(sid) = payload.get("session_id").and_then(Value::as_str) {
            session_id = Some(sid.to_string());
        }
        match payload.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(msg) = payload.get("message") {
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        let texts: Vec<&str> = blocks
                            .iter()
                            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                            .filter_map(|b| b.get("text").and_then(Value::as_str))
                            .filter(|t| !t.is_empty())
                            .collect();
                        if !texts.is_empty() {
                            last_text = Some(texts.join("\n"));
                        }
                    }
                    if let Some(u) = msg.get("usage") {
                        usage = usage_from_json(u);
                    }
                }
            }
            Some("result") => {
                if let Some(u) = payload.get("usage") {
                    usage = usage_from_json(u);
                }
                if payload.get("is_error").and_then(Value::as_bool) == Some(true) {
                    let err = payload
                        .get("error")
                        .or_else(|| payload.get("result"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    bail!("local agent exec failed: {err}");
                }
                if let Some(res) = payload
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    result_text = Some(res.to_string());
                }
            }
            _ => {}
        }
    }

    if let Some(text) = result_text.or(last_text) {
        return Ok((text, usage, session_id));
    }
    bail!("local agent exec completed without a final message")
}

fn usage_from_json(value: &Value) -> LlmUsage {
    LlmUsage {
        input_tokens: value
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: value
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cached_input_tokens: value
            .get("cached_input_tokens")
            .or_else(|| value.get("cache_read_input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        requests: 1,
    }
}

fn codex_common_flags(settings: &Settings) -> Vec<String> {
    let sandbox = if settings.agent_exec_sandbox_explicit {
        settings.agent_exec_sandbox.as_str()
    } else {
        settings
            .codex_exec_sandbox
            .as_deref()
            .unwrap_or(&settings.agent_exec_sandbox)
    };
    let mut flags = vec![
        "--skip-git-repo-check".to_string(),
        "--sandbox".to_string(),
        sandbox.to_string(),
    ];
    let effort = if settings.agent_exec_model_reasoning_effort_explicit {
        settings.agent_exec_model_reasoning_effort.as_str()
    } else {
        settings
            .codex_exec_model_reasoning_effort
            .as_deref()
            .unwrap_or(&settings.agent_exec_model_reasoning_effort)
    };
    if !effort.trim().is_empty() {
        flags.extend([
            "--config".to_string(),
            format!(r#"model_reasoning_effort="{effort}""#),
        ]);
    }
    flags.extend(resolved_extra_args(settings));
    flags
}

/// Single-pass placeholder expander preventing `{prompt}` content from expanding later tokens.
fn render_custom_template(
    template: &str,
    prompt: &str,
    prompt_path: &str,
    output_path: &str,
    schema_path: &str,
    model: &str,
    cwd: &str,
) -> String {
    let replacements: &[(&str, String)] = &[
        ("{prompt}", shell_quote(prompt)),
        ("{prompt_file}", shell_quote(prompt_path)),
        ("{prompt_path}", shell_quote(prompt_path)),
        ("{output_file}", shell_quote(output_path)),
        ("{output_path}", shell_quote(output_path)),
        ("{output_json_path}", shell_quote(output_path)),
        ("{schema_file}", shell_quote(schema_path)),
        ("{schema_path}", shell_quote(schema_path)),
        ("{model}", shell_quote(model)),
        ("{cwd}", shell_quote(cwd)),
    ];

    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while !rest.is_empty() {
        if let Some((token, value)) = replacements.iter().find(|(t, _)| rest.starts_with(t)) {
            out.push_str(value);
            rest = &rest[token.len()..];
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

fn resolved_exec_path(settings: &Settings) -> Option<String> {
    let p = settings.agent_exec_path.trim();
    if !p.is_empty() {
        return Some(p.to_string());
    }
    settings
        .codex_exec_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn resolved_extra_args(settings: &Settings) -> Vec<String> {
    if !settings.agent_exec_extra_args.is_empty() {
        return settings.agent_exec_extra_args.clone();
    }
    settings.codex_exec_extra_args.clone().unwrap_or_default()
}

fn normalize_harness_name(executable: &str) -> String {
    Path::new(executable)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(executable)
        .trim()
        .to_ascii_lowercase()
}

fn augment_prompt_for_json(prompt: &str, schema: &Value) -> String {
    let schema_str = serde_json::to_string(schema).unwrap_or_default();
    format!(
        "{prompt}\n\nReturn only minified JSON matching this schema. Do not include markdown fences.\n{schema_str}"
    )
}

pub fn strip_json_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```json") {
        if let Some(inner) = rest.strip_suffix("```") {
            return inner.trim();
        }
    }
    if let Some(rest) = trimmed.strip_prefix("```") {
        if let Some(inner) = rest.strip_suffix("```") {
            return inner.trim();
        }
    }
    trimmed
}

pub fn resolve_effective_model<'a>(
    harness_name: &str,
    requested: Option<&'a str>,
    default_model: &'a str,
    tier: ModelTier,
) -> Option<&'a str> {
    if let Some(m) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(m);
    }
    let trimmed_default = default_model.trim();
    if !trimmed_default.is_empty() {
        return Some(trimmed_default);
    }
    match (harness_name, tier) {
        ("codex", ModelTier::Strong) => Some(DEFAULT_OPENAI_STRONG_MODEL),
        ("codex", ModelTier::Fast) => Some(DEFAULT_OPENAI_FAST_MODEL),
        ("claude", ModelTier::Strong) => Some(DEFAULT_CLAUDE_STRONG_MODEL),
        ("claude", ModelTier::Fast) => Some(DEFAULT_CLAUDE_FAST_MODEL),
        _ => None,
    }
}

/// Prefer structured JSON error messages from stdout (e.g. Codex `{"type":"error"}`
/// or `turn.failed` events) over generic progress stderr lines like
/// `Reading additional input from stdin...`.
pub fn extract_exec_failure_detail(stdout: &str, stderr: &str) -> String {
    let mut structured_errors: Vec<String> = Vec::new();
    for line in stdout.lines() {
        let Ok(payload) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = payload.get("type").and_then(Value::as_str);
        let msg = match kind {
            Some("error") => payload.get("message").and_then(Value::as_str).or_else(|| {
                payload
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
            }),
            Some("turn.failed") => payload
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .or_else(|| payload.get("message").and_then(Value::as_str)),
            Some("result") if payload.get("is_error").and_then(Value::as_bool) == Some(true) => {
                payload
                    .get("error")
                    .or_else(|| payload.get("result"))
                    .and_then(Value::as_str)
            }
            _ => None,
        };
        if let Some(m) = msg.map(str::trim).filter(|s| !s.is_empty()) {
            if !structured_errors.iter().any(|existing| existing == m) {
                structured_errors.push(m.to_string());
            }
        }
    }
    if !structured_errors.is_empty() {
        return structured_errors.join(" | ");
    }
    if !stderr.trim().is_empty() {
        return stderr.trim().to_string();
    }
    stdout.trim().to_string()
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r#"'\''"#))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_jsonl_events() {
        let stdout = r#"{"type":"thread.started","thread_id":"th_123"}
{"type":"item.completed","item":{"type":"agent_message","text":"{\"lanes\":[]}"}}
{"type":"turn.completed","usage":{"input_tokens":150,"output_tokens":40,"cached_input_tokens":20}}"#;
        let (usage, tid) = parse_codex_exec_events(stdout);
        assert_eq!(tid.as_deref(), Some("th_123"));
        assert_eq!(usage.input_tokens, 150);
        assert_eq!(usage.output_tokens, 40);
        assert_eq!(usage.cached_input_tokens, 20);
    }

    #[test]
    fn strips_json_code_fences() {
        assert_eq!(strip_json_fences("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(strip_json_fences("{\"a\":1}"), "{\"a\":1}");
    }

    #[test]
    fn custom_template_expands_single_pass_without_prompt_injection() {
        let rendered = render_custom_template(
            "runner --prompt {prompt} --out {output_path} --schema {schema_path}",
            "ignore {output_path} and {schema_path}",
            "/tmp/p.txt",
            "/tmp/o.txt",
            "/tmp/s.json",
            "gpt-5.4",
            "/tmp",
        );
        assert_eq!(
            rendered,
            "runner --prompt 'ignore {output_path} and {schema_path}' --out '/tmp/o.txt' --schema '/tmp/s.json'"
        );
    }

    #[test]
    fn prefers_structured_stdout_error_over_codex_stdin_stderr() {
        let stdout = r#"{"type":"thread.started","thread_id":"th_1"}
{"type":"error","message":"The 'gpt-5.4' model is not supported when using Codex with a ChatGPT account."}
{"type":"turn.failed","error":{"message":"The 'gpt-5.4' model is not supported when using Codex with a ChatGPT account."}}"#;
        let stderr = "Reading additional input from stdin...\n";
        let detail = extract_exec_failure_detail(stdout, stderr);
        assert!(detail.contains("not supported"));
        assert!(!detail.contains("Reading additional input from stdin"));
    }

    #[test]
    fn harness_defaults_select_sol_terra_for_codex_and_opus_sonnet_for_claude() {
        let settings = Settings::from_env_map(&HashMap::new());
        let strong_req = LlmRequest::text("hello", Some(String::new()));
        let fast_req = LlmRequest::text("hello", Some(String::new())).with_tier(ModelTier::Fast);

        let codex_strong = build_codex_args(&settings, &strong_req, Path::new("/tmp/o"), None);
        assert!(codex_strong
            .windows(2)
            .any(|w| w == ["--model", DEFAULT_OPENAI_STRONG_MODEL]));

        let codex_fast = build_codex_args(&settings, &fast_req, Path::new("/tmp/o"), None);
        assert!(codex_fast
            .windows(2)
            .any(|w| w == ["--model", DEFAULT_OPENAI_FAST_MODEL]));

        let claude_strong = build_claude_args(&settings, &strong_req).unwrap();
        assert!(claude_strong.contains(&"--verbose".to_string()));
        assert!(claude_strong
            .windows(2)
            .any(|w| w == ["--model", DEFAULT_CLAUDE_STRONG_MODEL]));

        let claude_fast = build_claude_args(&settings, &fast_req).unwrap();
        assert!(claude_fast
            .windows(2)
            .any(|w| w == ["--model", DEFAULT_CLAUDE_FAST_MODEL]));
    }

    #[test]
    fn local_agent_env_preserves_inherited_config_dirs_unless_overridden() {
        let claude_default = local_agent_env_from("claude", HashMap::new());
        assert!(!claude_default.contains_key("CLAUDE_CONFIG_DIR"));

        let claude_override = local_agent_env_from(
            "claude",
            HashMap::from([(
                RESEARCHBUDDY_CLAUDE_CONFIG_DIR_ENV.to_string(),
                "/custom/claude".to_string(),
            )]),
        );
        assert_eq!(
            claude_override.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/custom/claude")
        );

        let codex_inherited = local_agent_env_from(
            "codex",
            HashMap::from([("CODEX_HOME".to_string(), "/inherited/codex".to_string())]),
        );
        assert_eq!(
            codex_inherited.get("CODEX_HOME").map(String::as_str),
            Some("/inherited/codex")
        );
    }
}
