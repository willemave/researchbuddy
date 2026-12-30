# ResearchBuddy CLI Reference

Primary entry points:
- Installed command: `researchbuddy`
- Local wrapper: `scripts/researchbuddy`

## `researchbuddy setup [--provider exa|tavily|firecrawl|chrome] [--api-key KEY] [--x-bearer-token TOKEN] [--skip-test]`
Choose how ResearchBuddy searches the web, test it with one search, and save the choice.

- Without `--provider` it asks each question, so it needs a terminal.
- Saves `SEARCH_PROVIDER` and any new key to `~/.researchbuddy/.env` (or `$RESEARCHBUDDY_HOME/.env`). Only you can read the file, and its other lines stay as they are.
- Without `--api-key` it uses a key that is already configured, and does not copy it.
- Saves nothing when the test search fails. `--skip-test` saves without a test.
- `--x-bearer-token` turns on the X lane. The token is saved without a test, because X bills for each read.
- Keys passed as flags can end up in shell history. Use the questions to avoid that.

Providers:
- `exa` (recommended), `tavily` or `firecrawl` (both have a free tier without a card): search APIs that also return page text.
- `chrome`: Google in a visible Chrome window, without a key. Less accurate. Fewer searches (15/run), ~3 in 10 pages fail to read without provider text, slower, Google may pause for a human check, and Google's terms restrict automated searches. ResearchBuddy never switches to it on its own.

During a Chrome run, clear a human check in the window within 3 minutes. Otherwise the remaining web searches are skipped and the report starts with a partial-run warning. The window keeps its own profile in `~/.researchbuddy/chrome-profile`, so only one Chrome run can search at a time.

Example:
- `researchbuddy setup`
- `researchbuddy setup --provider chrome`

## `researchbuddy start "<prompt>" --domain services|product|dining|tech|science|business|general [--x off|small|medium|large] [--json]`
Start a new research prompt in the background and make it current.

- Refuses to start when another ResearchBuddy run is already active, or when no search key is set and Chrome is not chosen.
- Returns the run ID, PID, log path, and exact status/watch commands.
- Writes artifacts under `~/.researchbuddy/storage/<run_id>/` by default.
- Use `--json` when another agent or script needs the startup response.
- `--domain` is required. It sets the sources, search categories and report style.
- `--x` searches X for posts by people with direct experience. It needs `X_BEARER_TOKEN` and is skipped with a log line without one. The default is `small` for `tech` and `business`, and `off` for other domains. Set `X_LANE_SIZE` to change the default for every domain.
- `--no-headful` keeps page reads from opening a visible Chrome window. By default one opens when a site blocks every other way to read a page.
- Use `--prompt-file` only when you explicitly want to read the prompt from a UTF-8 text file.

Example:
- `researchbuddy start "best dishwasher for quiet apartment" --domain product`
- `researchbuddy start "postgres failover options" --domain tech --x medium`

| `--x` | X searches | Posts read, at most | Authors looked up | Cost, at most |
|---|---|---|---|---|
| `small` | 2 | 20 | 5 | $0.15 |
| `medium` | 4 | 60 | 10 | $0.40 |
| `large` | 6, plus 2 reply threads | 160 | 20 | $1.00 |

## `researchbuddy followup "<question>" [--run-id RUN_ID] [--result-file answer.txt]`
Answer a follow-up question from the current completed run.

- Defaults to the current run selected by `researchbuddy start`.
- Use `--run-id` only when you intentionally want an older run.
- Loads persisted follow-up memory and does not re-crawl sources.
- Prints the answer to stdout and can also write it to `--result-file`.

Example:
- `researchbuddy followup "What were the main warranty concerns?"`

## `researchbuddy status [--run-id RUN_ID] [--json]`
Print status for the current run.

- Defaults to the current run selected by `researchbuddy start`.
- Shows run ID, status, PID health, URL counts, output directory, log path, and synthesis path when available.
- Use `--json` for scripts and agents.

Example:
- `researchbuddy status`
- `researchbuddy status --json`

## `researchbuddy watch [--run-id RUN_ID] [--interval SECONDS] [--timeout SECONDS]`
Watch the current run until it completes or fails.

- Defaults to the current run selected by `researchbuddy start`.
- Prints a compact status block and streams worker log output.
- Exits non-zero when the worker process disappears while the run is still in progress.
- Exits zero when the run completes and non-zero when it fails.

Example:
- `researchbuddy watch`
- `researchbuddy watch --interval 2 --timeout 900`

## `researchbuddy doctor [--fix] [--skip-playwright]`
Check whether the current machine is ready to run the CLI, and optionally fix local setup gaps.

- Validates the search provider (an API key, or Chrome and its profile), X lane readiness, required binaries, Codex auth, and writable storage paths.
- Use `--fix` to run setup before the final report when local dependencies need remediation.
- Reports current-run health and repairs stale in-progress run records when `--fix` is used.

Example:
- `researchbuddy doctor`
- `researchbuddy doctor --fix`

## `researchbuddy skills install openclaw [--scope shared|workspace] [--method auto|symlink|copy] [--json]`
Install the bundled research skill into OpenClaw.

- Defaults to a shared install at `~/.openclaw/skills/research`.
- Use `--scope workspace` to install into `<workspace>/skills/research`.
- Uses `--method auto` by default: shared installs use a symlink, workspace installs use a copy.
- Use `--method symlink` for workspace installs only when the target OpenClaw config allows that symlink target.
- Refuses to replace an existing different skill unless `--force` is passed.
- Use `--dry-run` to preview the install plan without writing.
- Use `--json` for scripts and agents.

Example:
- `researchbuddy skills install openclaw`
- `researchbuddy skills install openclaw --scope workspace --workspace /path/to/workspace`
- `researchbuddy skills install openclaw --dry-run --json`

## `researchbuddy list [--limit 20] [--json]`
List saved prompts and mark the current run.

- Reads the recent run history from the local SQLite database.
- Outputs run ID, created time, status, and a truncated prompt summary.
- Marks the current run with `*` in human output.
- Use `--json` for scripts and agents.

Example:
- `researchbuddy list --limit 10`

## Settings

Set these in the environment or in `~/.researchbuddy/.env`.

| Variable | Default | Purpose |
|---|---|---|
| `SEARCH_PROVIDER` | first key found | `exa`, `tavily`, `firecrawl` or `chrome` |
| `SEARCH_QUERY_BUDGET` | 40 | Web searches per run with an API |
| `CHROME_SEARCH_QUERY_BUDGET` | 15 | Web searches per run with Chrome (2 to 40) |
| `REFINEMENT_ROUNDS` | 3 | Rounds of follow-up searches per lane, 1 to 6 |
| `X_LANE_SIZE` | by domain | `off`, `small`, `medium` or `large` |
| `X_BEARER_TOKEN` | none | X API token. Also read from `~/.env`, where `x-cli` keeps it |
| `EVIDENCE_MAX_CHARS` | 3600 | Text kept from each source |
| `SYNTHESIS_VERIFY_CITATIONS` | false | Check cited statements against their sources with a fast model |
| `SYNTHESIS_GAP_CLOSURE_ENABLED` | false | Up to 4 more searches for open questions. Not used with Chrome |

## Run files

- `synthesis.md`: the report. Every `[S#]` link matches an entry in its source list.
- `retrieval_telemetry.jsonl`: one line per search, page read and lane round, with the query, provider, reader, result and reason for each choice.
- `followup_memory.json`: the source cards that `followup` uses.
- `lanes/`, `markdown/` and `html/`: what each lane read.
