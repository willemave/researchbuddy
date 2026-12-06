//! Local audio transcription using installed `whisper-cli` (whisper.cpp) or `whisper`.

use std::fs;
use std::path::Path;
use std::process::Stdio;

use anyhow::{anyhow, bail, Context, Result};
use tempfile::TempDir;
use tokio::process::Command;

pub async fn transcribe_audio_file(audio_path: &Path, model_name: &str) -> Result<String> {
    if !audio_path.exists() {
        bail!("audio file not found: {}", audio_path.display());
    }
    let meta = fs::metadata(audio_path)?;
    if meta.len() == 0 {
        bail!("audio file is empty: {}", audio_path.display());
    }

    // Prefer whisper.cpp (`whisper-cli`) when available, otherwise Python `whisper` CLI.
    if let Ok(whisper_cli) = which::which("whisper-cli") {
        if let Ok(text) = run_whisper_cpp(&whisper_cli, audio_path, model_name).await {
            if !text.trim().is_empty() {
                return Ok(text);
            }
        }
    }

    if let Ok(whisper_bin) = which::which("whisper") {
        return run_openai_whisper_cli(&whisper_bin, audio_path, model_name).await;
    }

    Err(anyhow!(
        "no local Whisper CLI found in PATH (expected `whisper-cli` or `whisper`)"
    ))
}

async fn run_whisper_cpp(bin: &Path, audio_path: &Path, model_name: &str) -> Result<String> {
    let model_path = resolve_whisper_cpp_model(model_name)
        .ok_or_else(|| anyhow!("whisper.cpp model file for '{model_name}' not found"))?;
    let temp = TempDir::new()?;
    let wav_path = temp.path().join("input.wav");
    // Convert to 16kHz mono wav via ffmpeg for whisper-cli compatibility
    let ff = Command::new("ffmpeg")
        .args([
            "-y",
            "-i",
            &audio_path.to_string_lossy(),
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            &wav_path.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to run ffmpeg for whisper-cli")?;
    if !ff.status.success() {
        bail!(
            "ffmpeg conversion failed: {}",
            String::from_utf8_lossy(&ff.stderr).trim()
        );
    }

    let out = Command::new(bin)
        .args([
            "-m",
            &model_path.to_string_lossy(),
            "-f",
            &wav_path.to_string_lossy(),
            "-nt",
            "-np",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to run whisper-cli")?;

    if !out.status.success() {
        bail!(
            "whisper-cli failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn resolve_whisper_cpp_model(model_name: &str) -> Option<std::path::PathBuf> {
    let as_path = Path::new(model_name);
    if as_path.is_file() {
        return Some(as_path.to_path_buf());
    }
    let home = dirs::home_dir()?;
    let candidates = [
        home.join(".cache")
            .join("whisper")
            .join(format!("ggml-{model_name}.bin")),
        home.join(".researchbuddy")
            .join("models")
            .join(format!("ggml-{model_name}.bin")),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

async fn run_openai_whisper_cli(bin: &Path, audio_path: &Path, model_name: &str) -> Result<String> {
    let temp = TempDir::new()?;
    let out = Command::new(bin)
        .args([
            &audio_path.to_string_lossy(),
            "--model",
            model_name,
            "--output_format",
            "txt",
            "--output_dir",
            &temp.path().to_string_lossy(),
            "--fp16",
            "False",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to run whisper CLI")?;

    if !out.status.success() {
        bail!(
            "whisper CLI failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let stem = audio_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("transcript");
    let txt_path = temp.path().join(format!("{stem}.txt"));
    if txt_path.exists() {
        return Ok(fs::read_to_string(txt_path)?.trim().to_string());
    }
    // Scan temp dir for any .txt
    for entry in fs::read_dir(temp.path())? {
        let p = entry?.path();
        if p.extension().and_then(|e| e.to_str()) == Some("txt") {
            return Ok(fs::read_to_string(p)?.trim().to_string());
        }
    }
    bail!("whisper CLI exited successfully but produced no transcript file")
}
