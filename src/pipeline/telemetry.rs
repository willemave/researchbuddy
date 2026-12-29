//! Append-only `retrieval_telemetry.jsonl`: what each lane searched, read and skipped, and why.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::Serialize;
use tracing::warn;

use crate::constants::RETRIEVAL_TELEMETRY_FILENAME;
use crate::domain::QueryPurpose;
use crate::pipeline::crawl::PageReader;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    Web,
    Reddit,
    HackerNews,
    X,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOutcome {
    Hits,
    ZeroHits,
    Failed,
    /// Same request as an earlier one in this run, so nothing was sent.
    Reused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionReason {
    Ranked,
    /// Took the place of a page that could not be read.
    Backfill,
    /// Another URL of a work whose better version could not be read.
    AlternateVersion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    NoUrlBudget,
    UrlBudgetFull,
    SearchBudgetUsed,
    NoReadableEvidence,
    RefinementFailed,
    NoNewQueries,
    /// The refiner judged that the evidence answers the lane's goal.
    AdequateSupport,
    NoNewLead,
    RoundLimit,
}

/// `round` 0 is the seed search; refinement rounds start at 1.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TelemetryEvent<'a> {
    Search {
        lane: &'a str,
        round: usize,
        intent: &'a str,
        source_type: SearchSource,
        provider: &'a str,
        category: Option<&'a str>,
        query: &'a str,
        outcome: SearchOutcome,
        candidate_count: usize,
        request_count: usize,
        latency_ms: u64,
        error: Option<String>,
    },
    PageRead {
        lane: &'a str,
        round: usize,
        intent: &'a str,
        source_type: &'a str,
        provider: Option<&'a str>,
        url: &'a str,
        /// Position of this page in each result list that found it.
        candidate_ranks: Vec<usize>,
        selection_reason: SelectionReason,
        /// Kinds of evidence this page was wanted for.
        purposes: &'a [QueryPurpose],
        reader: Option<PageReader>,
        extraction: Option<&'a str>,
        usable_evidence: bool,
        evidence_chars: usize,
        latency_ms: u64,
        /// Every reader that failed before the page was read or given up on.
        failed_readers: &'a [String],
    },
    LaneRound {
        lane: &'a str,
        round: usize,
        request_count: usize,
        candidate_count: usize,
        selected_count: usize,
        latency_ms: u64,
    },
    LaneDone {
        lane: &'a str,
        usable_evidence: usize,
        stop_reason: StopReason,
        latency_ms: u64,
    },
}

pub struct TelemetryLog {
    file: Mutex<File>,
}

impl TelemetryLog {
    pub fn create(run_dir: &Path) -> Result<Self> {
        let path = run_dir.join(RETRIEVAL_TELEMETRY_FILENAME);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        Ok(Self {
            file: Mutex::new(file),
        })
    }

    /// Telemetry must not fail a run, so a write error is only logged.
    pub fn record(&self, event: &TelemetryEvent<'_>) {
        let written = serde_json::to_string(event)
            .map_err(std::io::Error::from)
            .and_then(|line| {
                let mut file = self.file.lock().expect("telemetry lock poisoned");
                file.write_all(format!("{line}\n").as_bytes())
            });
        if let Err(err) = written {
            warn!("could not write retrieval telemetry: {err}");
        }
    }
}
