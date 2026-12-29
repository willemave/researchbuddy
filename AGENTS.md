# ResearchBuddy

Fast, concurrent Rust CLI for deep multi-lane web and community research with cited synthesis and zero-recrawl follow-up Q&A.

## Architecture

- `src/bin/researchbuddy.rs` and `src/cli/` — `clap` CLI (`setup`, `start`, `followup`, `status`, `watch`, `doctor`, `list`, `skills install openclaw`, hidden `run`, `_worker`, `transcribe`, `tap export`).
- `src/config.rs` — layered environment configuration: process env > trusted ResearchBuddy `.env` (`$RESEARCHBUDDY_HOME/.env`, `~/.researchbuddy/.env`, `~/.config/researchbuddy/.env`) > Hermes/OpenClaw search keys (`~/.hermes/.env`, `~/.openclaw/.env`, `~/.openclaw/openclaw.json`). `X_BEARER_TOKEN` alone also falls back to `~/.env`. Untrusted working-directory `.env` files are never loaded. `src/cli/setup.rs` writes the first `.env` (mode 0600) and keeps its other lines.
- `src/providers/search/` — `SearchProvider` is either an API or Chrome, and each supplies its own `SearchLimiter`, query budget and report notes. `chrome.rs` reads Google result links that wrap a heading from a visible `chromiumoxide` window: explicit `SEARCH_PROVIDER=chrome` only, one search at a time, 15 per run. It waits up to 3 minutes for the user to clear a human check, then stops searching. It also stops when the window cannot open, and any failed search puts a partial-run warning on the report. Never solve or disguise a check, and never fall back to Chrome silently.
- `src/providers/search/mod.rs` — pooled `reqwest::Client` adapters for Exa (`auto` 10-result flat tier default, `lite` opt-in, `highlights` kept separate from full text, reads `costDollars.total`), Tavily, and Firecrawl.
- `src/providers/media/reddit.rs` and `src/providers/media/hackernews.rs` — native Reddit search + thread extraction (OAuth2 / `reddit-cli` / public JSON) and free Algolia Hacker News search + comment-tree extraction, run in parallel with Exa based on the selected `--domain`.
- `src/providers/media/x.rs` and `src/pipeline/x_lane.rs` — paid X lane with its own caps, checked before each request. Searches never ask for `expansions=author_id`; the authors of kept posts are looked up once.
- `src/providers/browser.rs` and `src/providers/media/` — bounded 8 MiB static HTTP fetch, native Rust readability + HTML-to-Markdown (`dom_smoothie`, `html-to-markdown-rs`, `scraper`), lazy `chromiumoxide` fallback, plus PDF (`pdf-extract`), podcast, and YouTube (`yt-dlp --no-simulate` + Whisper) adapters.
- `src/retrieval/mod.rs` — query expansion (`expand_queries`) and multi-query reconciliation (`reconcile`): RRF (`k=60`), canonical URL deduplication preserving semantic query params and hash routes, and soft host divisor (`1 + 0.25 * prior_on_host`). `work.rs` groups the URLs of one work (arXiv, DOI, or title + author + month) into one slot and one vote. `coverage.rs` lifts results that serve a query purpose the lane still lacks.
- `src/pipeline/` — concurrent lane planning (`parallel` lanes, or `dependent` lanes that search 2+1+1 queries and read each stage first), multi-lane search/crawl/refinement under a shared `SearchLimiter` (max 6 concurrent, 9 QPS ceiling), cross-lane discovery provenance merging, hierarchical token-budgeted synthesis (`tiktoken-rs` `o200k_base`), follow-up Q&A, and `retrieval_telemetry.jsonl` (every search, page read and lane round of a run). `[S#]` citations are bound to the source catalog in `citations.rs`, which is the only place that writes source links.
- `src/llm/harness.rs` — async local coding-agent subprocess runner (`codex`, `claude`, `amp`, or custom `AGENT_EXEC_COMMAND_TEMPLATE`) with strict JSON schemas, structured stdout error extraction, and inherited config-dir preservation.
- `src/storage/` — WAL-mode SQLite (`rusqlite`) with atomic `BEGIN IMMEDIATE` `start` admission, readable run directories and filenames, and backward compatibility with legacy Python v0.1.6/v0.1.7 runs (including relative paths).

## Models & Search Defaults

- **Harness priority**: `codex`, `claude`, `amp` (defaults to OpenAI / Codex).
- **Tiered defaults** (when `DEFAULT_MODEL` and stage overrides are unset):
  - **OpenAI (`codex`)**: `gpt-6.2-sol` for lane planning, final synthesis, and follow-up; `gpt-6.1-terra` for query refinement, lane/merge summaries, and PDF/YouTube/podcast summaries.
  - **Claude (`AGENT_EXEC_PATH=claude`)**: `opus` for planning, final synthesis, and follow-up; `sonnet` for refinement and summaries (`--model` is passed explicitly so global `~/.claude/settings.json` defaults do not override it).
- **Overrides**: `DEFAULT_MODEL`, `PLANNER_MODEL`, `REFINER_MODEL`, `SYNTHESIZER_MODEL`, `PDF_MODEL_NAME`, `YOUTUBE_SUMMARY_MODEL`, `PODCAST_SUMMARY_MODEL`, or `--planner-model` / `--sub-agent-model`.
- **Required `--domain` flag** on `start` and `run`: `services`, `product`, `dining`, `tech`, `science`, `business`, or `general`. Each domain tunes planner/refiner/synthesis guidance, Exa `category` routing (`publication`, `company`, `financial report`, `news`, `personal site`), parallel Reddit/Hacker News search, and media budgets.
- **Search budgets**: `MAX_URLS=100`, `MAX_AGENTS=10`, `SEARCH_QUERY_BUDGET=40` (`5` per lane), `CHROME_SEARCH_QUERY_BUDGET=15` (replaces it with Chrome), `REFINEMENT_ROUNDS=3`, `X_LANE_SIZE` (unset: `small` for `tech` and `business`, `off` otherwise), `SEARCH_NUM_RESULTS=10`, `REDDIT_SEARCH_ENABLED=true`, `HN_SEARCH_ENABLED=true`.
- **Synthesis**: `EVIDENCE_MAX_CHARS=3600`, `SYNTHESIS_MERGE_MAX_SOURCES=40`, `SYNTHESIS_FINAL_MAX_SOURCES=100`, `SYNTHESIS_VERIFY_CITATIONS=false`, `SYNTHESIS_GAP_CLOSURE_ENABLED=false`.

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
- Offline integration tests set `REDDIT_SEARCH_ENABLED=false`, `HN_SEARCH_ENABLED=false`, `X_LANE_SIZE=off`, `YOUTUBE_MAX_VIDEOS=0`, and `PODCAST_MAX_EPISODES=0` to avoid live network calls.
