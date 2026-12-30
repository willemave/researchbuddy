# ResearchBuddy CLI For Agents

Entrypoints:
- `researchbuddy`
- `scripts/researchbuddy`

## setup
Usage: `researchbuddy setup --provider exa|tavily|firecrawl|chrome [--api-key KEY] [--x-bearer-token TOKEN] [--skip-test]`
Purpose: Choose, test and save the search provider.
Behavior:
- Always pass `--provider`. Without it the command asks questions and needs a terminal.
- Reuses a key that is already configured when `--api-key` is absent.
- Saves nothing when the test search fails.
- `chrome` needs no key but is less accurate, opens a visible window and may need the user to clear a human check. Ask the user before choosing it.

## start
Usage: `researchbuddy start "<prompt>" --domain services|product|dining|tech|science|business|general [--x off|small|medium|large] [--json]`
Purpose: Start a new research prompt in the background and make it current.
Behavior:
- Refuses to start when another ResearchBuddy run is already active, or when no search key is set and Chrome is not chosen. Then ask the user to run `researchbuddy setup`.
- Returns the run ID, PID, log path, and exact status/watch commands.
- Writes artifacts under `~/.researchbuddy/storage/<run_id>/` by default.
- Use `--json` for machine-readable startup output.
- Use `--prompt-file` for file-backed prompts.
- `--x` sets the size of the paid X lane: at most $0.15, $0.40 or $1.00. Default: `small` for `tech` and `business`, else `off`.
Example:
- `researchbuddy start "best dishwasher for quiet apartment" --domain product`

## followup
Usage: `researchbuddy followup "<question>" [--run-id RUN_ID] [--result-file answer.txt]`
Purpose: Answer a follow-up question from the current completed run.
Behavior:
- Defaults to the current run selected by `researchbuddy start`.
- Use `--run-id` only when intentionally targeting an older run.
- Does not re-crawl sources.
Example:
- `researchbuddy followup "What were the main warranty concerns?"`

## status
Usage: `researchbuddy status [--run-id RUN_ID] [--json]`
Purpose: Print status for the current run.
Behavior:
- Defaults to the current run.
- Shows status, PID health, URL counts, output directory, log path, and synthesis path.
- Use `--json` for machine-readable output.
Example:
- `researchbuddy status --json`

## watch
Usage: `researchbuddy watch [--run-id RUN_ID] [--interval SECONDS] [--timeout SECONDS]`
Purpose: Watch the current run until it completes or fails.
Behavior:
- Defaults to the current run.
- Streams worker logs.
- Exits non-zero if the worker process disappears while the run is still in progress.
- Exits zero on completion and non-zero on failure.
Example:
- `researchbuddy watch --timeout 900`

## doctor
Usage: `researchbuddy doctor [--fix]`
Purpose: Check whether the current machine is ready to run the CLI.
Behavior:
- Validates search provider configuration and API keys, X lane config, local agent harness (`codex`, `claude`, or `amp`), Chromium binary, `ffmpeg`, and writable storage/database paths.
- Use `--fix` to prepare storage/database and repair stale in-progress run records.
- Run this before starting research on a new machine.
Example:
- `researchbuddy doctor`
- `researchbuddy doctor --fix`

## skills install
Usage: `researchbuddy skills install openclaw [--scope shared|workspace] [--method auto|symlink|copy] [--json]`
Purpose: Install the bundled research skill into OpenClaw.
Behavior:
- Defaults to a shared install at `~/.openclaw/skills/research`.
- Use `--scope workspace` to install into `<workspace>/skills/research`.
- Uses `--method auto` by default: shared installs use a symlink, workspace installs use a copy.
- Refuses to replace an existing different skill unless `--force` is passed.
- Use `--dry-run` to preview the install plan without writing.
- Use `--json` for machine-readable output.
Example:
- `researchbuddy skills install openclaw --json`

## list
Usage: `researchbuddy list [--limit 20] [--json]`
Purpose: List saved prompts and mark the current run.
Behavior:
- Reads local SQLite run history.
- Marks the current run with `*` in human output.
- Use `--json` for machine-readable output.
Example:
- `researchbuddy list --json`
