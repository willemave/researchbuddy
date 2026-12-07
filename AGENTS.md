# ResearchBuddy

Fast, concurrent Rust CLI for deep multi-lane web and community research with cited synthesis and zero-recrawl follow-up Q&A.

## Architecture

- `src/bin/researchbuddy.rs` and `src/cli/` — `clap` CLI (`start`, `followup`, `status`, `watch`, `doctor`, `list`, `skills install openclaw`, hidden `run`, `_worker`, `transcribe`, `tap export`).
- `src/config.rs` — layered environment configuration: process env > trusted ResearchBuddy `.env` (`$RESEARCHBUDDY_HOME/.env`, `~/.researchbuddy/.env`, `~/.config/researchbuddy/.env`) > Hermes/OpenClaw search keys (`~/.hermes/.env`, `~/.openclaw/.env`, `~/.openclaw/openclaw.json`). Untrusted working-directory `.env` files are never loaded.
- `src/providers/search/mod.rs` — pooled `reqwest::Client` adapters for Exa (`auto` 10-result flat tier default, `lite` opt-in, `highlights` kept separate from full text, reads `costDollars.total`), Tavily, and Firecrawl.
- `src/providers/media/reddit.rs` and `src/providers/media/hackernews.rs` — native Reddit search + thread extraction (OAuth2 / `reddit-cli` / public JSON) and free Algolia Hacker News search + comment-tree extraction, run in parallel with Exa based on the selected `--domain`.
- `src/providers/browser.rs` and `src/providers/media/` — bounded 8 MiB static HTTP fetch, native Rust readability + HTML-to-Markdown (`dom_smoothie`, `html-to-markdown-rs`, `scraper`), lazy `chromiumoxide` fallback, plus PDF (`pdf-extract`), podcast, and YouTube (`yt-dlp --no-simulate` + Whisper) adapters.
- `src/retrieval/mod.rs` — query expansion (`expand_queries`) and multi-query reconciliation (`reconcile`): RRF (`k=60`), canonical URL deduplication preserving semantic query params and hash routes, and soft host divisor (`1 + 0.25 * prior_on_host`).
- `src/pipeline/` — concurrent lane planning, multi-lane search/crawl/refinement under a shared `SearchLimiter` (max 6 concurrent, 9 QPS ceiling), cross-lane discovery provenance merging, hierarchical token-budgeted synthesis (`tiktoken-rs` `o200k_base`), and follow-up Q&A.
- `src/llm/harness.rs` — async local coding-agent subprocess runner (`codex`, `claude`, `amp`, or custom `AGENT_EXEC_COMMAND_TEMPLATE`) with strict JSON schemas, structured stdout error extraction, and inherited config-dir preservation.
- `src/storage/` — WAL-mode SQLite (`rusqlite`) with atomic `BEGIN IMMEDIATE` `start` admission, readable run directories and filenames, and backward compatibility with legacy Python v0.1.6/v0.1.7 runs (including relative paths).

## Models & Search Defaults

- **Harness priority**: `codex`, `claude`, `amp` (defaults to OpenAI / Codex).
- **Tiered defaults** (when `DEFAULT_MODEL` and stage overrides are unset):
  - **OpenAI (`codex`)**: `gpt-6.2-sol` for lane planning, final synthesis, and follow-up; `gpt-6.1-terra` for query refinement, lane/merge summaries, and PDF/YouTube/podcast summaries.
  - **Claude (`AGENT_EXEC_PATH=claude`)**: `opus` for planning, final synthesis, and follow-up; `sonnet` for refinement and summaries (`--model` is passed explicitly so global `~/.claude/settings.json` defaults do not override it).
- **Overrides**: `DEFAULT_MODEL`, `PLANNER_MODEL`, `REFINER_MODEL`, `SYNTHESIZER_MODEL`, `PDF_MODEL_NAME`, `YOUTUBE_SUMMARY_MODEL`, `PODCAST_SUMMARY_MODEL`, or `--planner-model` / `--sub-agent-model`.
- **Required `--domain` flag** on `start` and `run`: `services`, `product`, `dining`, `tech`, `science`, `business`, or `general`. Each domain tunes planner/refiner/synthesis guidance, Exa `category` routing (`publication`, `company`, `financial report`, `news`, `personal site`), parallel Reddit/Hacker News search, and media budgets.
- **Search budgets**: `MAX_URLS=100`, `MAX_AGENTS=10`, `SEARCH_QUERY_BUDGET=40` (`5` per lane), `SEARCH_NUM_RESULTS=10`, `REDDIT_SEARCH_ENABLED=true`, `HN_SEARCH_ENABLED=true`.

## Build, Lint, and Test

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

- `scripts/researchbuddy` (invoked by `~/.local/bin/researchbuddy`) builds and runs `target/release/researchbuddy`.
- Keep `html-to-markdown-rs` pinned to `"=3.1.0"` unless the toolchain MSRV is upgraded past 1.99.
- Total search failure (zero retrieved evidence) must fail the run (`RunStatus::Failed`) and withhold `synthesis.md`.
- Offline integration tests set `REDDIT_SEARCH_ENABLED=false`, `HN_SEARCH_ENABLED=false`, `YOUTUBE_MAX_VIDEOS=0`, and `PODCAST_MAX_EPISODES=0` to avoid live network calls.
