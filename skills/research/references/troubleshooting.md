# ResearchBuddy Troubleshooting

Use this file when `researchbuddy doctor` fails or a target machine is missing runtime dependencies.

## `ffmpeg` missing

Symptom:
- `researchbuddy doctor` reports `ffmpeg not found in PATH`.

Fix:
- macOS with Homebrew: `brew install ffmpeg`
- Ubuntu/Debian: `sudo apt-get update && sudo apt-get install -y ffmpeg`
- Fedora: `sudo dnf install -y ffmpeg`
- Arch: `sudo pacman -S ffmpeg`
- Windows with winget: `winget install Gyan.FFmpeg`

Verify:
- Run `ffmpeg -version`
- Then rerun `researchbuddy doctor`

If package-manager access is blocked:
- Report the exact install command needed for the host OS.
- Do not treat the runtime as ready until `doctor` passes.

## No search key

Symptom:
- `researchbuddy start` stops with `web search needs EXA_API_KEY, which is not set` (or another provider's key).

Fix:
- Ask the user to run `researchbuddy setup`. Do not choose Chrome for them.

## `codex` missing or not authenticated

Symptom:
- `researchbuddy doctor` fails the `local agent harness` or `codex auth` check.
- Runtime commands fail when `codex exec` cannot start.

Fix:
- Install the `codex` CLI for that machine.
- Authenticate it with `codex login`.
- Rerun `researchbuddy doctor`.

## Search provider key missing

Symptom:
- `researchbuddy doctor` fails the selected search provider check.

OpenClaw-first fix:
- Inspect `~/.openclaw/openclaw.json` for:
  - `plugins.entries.<provider>.config.webSearch.apiKey`
  - legacy `tools.web.search.<provider>.apiKey`
  - legacy `tools.web.search.apiKey` with `tools.web.search.provider`
- ResearchBuddy also reads `~/.openclaw/.env` when those config values are env SecretRefs.
- Supported providers are `exa`, `tavily`, and `firecrawl`.
- Ask once whether ResearchBuddy should reuse that provider/key.
- If approved, run `researchbuddy doctor --fix` so ResearchBuddy loads OpenClaw config without copying credentials into local `.env`.

Manual fix:
- Run `researchbuddy setup --provider exa|tavily|firecrawl --api-key <key>`.
- Or set `SEARCH_PROVIDER` plus the matching key (`EXA_API_KEY`, `TAVILY_API_KEY` or `FIRECRAWL_API_KEY`) in the environment.
- Without a key, `researchbuddy setup --provider chrome` searches Google in a visible Chrome window. It is less accurate, so ask the user first.
- Rerun `researchbuddy doctor`.

## A Chrome run stops at a human check

Symptom:
- `worker.log` says that Google is asking for a human check.

Fix:
- Ask the user to clear it in the Chrome window within 3 minutes. Never try to solve it for them.
- If the time ran out, the report says so at the top. Start the run again later, or set up an API key.

Do not store provider secrets in skill files, docs, or chat logs.

## Playwright browsers missing

Symptom:
- `researchbuddy doctor` reports `playwright browsers` failed.

Fix:
- Run `researchbuddy doctor --fix`.
- The fix installs Chromium into the same Python/uv tool runtime that executes ResearchBuddy.

## Unexpected files in an OpenClaw workspace

Symptom:
- ResearchBuddy created `data/researchbuddy.db` or `data/storage` inside a repo or OpenClaw workspace.

Fix:
- Upgrade ResearchBuddy and run `researchbuddy doctor --fix`.
- Current releases default to `~/.researchbuddy`; set `RESEARCHBUDDY_HOME` when a different per-user state directory is required.
