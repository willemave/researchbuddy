# ResearchBuddy Deploy And Release

## Current production shape

This repository is production-ready as a packaged CLI.

It is not yet a generic hosted web service:
- There is no FastAPI or frontend entrypoint in the current tree.
- Core agent execution depends on the external `codex` CLI in `app/services/codex_exec.py`.
- Any runtime that executes ResearchBuddy must have `codex` installed and authenticated.

For bots, the shortest path is:
1. Push the repo to GitHub.
2. Let the bot install the CLI from Git or from a release artifact.
3. Let the bot install the skill from `skills/research` if it supports SKILL.md skills.
4. Run `researchbuddy doctor` inside the bot environment.

For Hermes/OpenClaw-style agents, the easiest install prompt is:

```text
Install ResearchBuddy with Homebrew:

brew tap willemave/researchbuddy
brew install researchbuddy

Before asking for any new search-provider key, check ~/.openclaw/openclaw.json.
If exa, tavily, or firecrawl is already configured there under the current plugin credential paths or legacy `tools.web.search` paths, ask whether ResearchBuddy should reuse that existing provider/key.
If the user says yes, do not ask for a duplicate secret. Let ResearchBuddy doctor --fix use the OpenClaw config without copying credentials into ResearchBuddy .env.

researchbuddy doctor
researchbuddy doctor --fix
researchbuddy list

Install the bundled OpenClaw skill:
researchbuddy skills install openclaw --scope shared

For a single OpenClaw workspace instead:
researchbuddy skills install openclaw --scope workspace --workspace /path/to/workspace

Do not start research runs until `researchbuddy doctor` passes.
```

## Skill repository format

Based on the public Agent Skills examples and documentation, the safest GitHub layout for installable skills is:

```text
skills/
  <skill-name>/
    SKILL.md
    references/
    scripts/
    assets/
```

Only `SKILL.md` is required. `references/`, `scripts/`, and `assets/` are optional.

This repository now exposes the skill at:

```text
skills/research
```

Example Codex install URL:

```text
$skill-installer https://github.com/<owner>/<repo>/tree/main/skills/research
```

## Bot install paths

From Homebrew:
```bash
brew tap willemave/researchbuddy && brew install researchbuddy
researchbuddy doctor
```

From Git:
```bash
cargo install --locked --git https://github.com/<owner>/<repo>.git
researchbuddy doctor
```

## Local pre-release check

Run:
```bash
./scripts/release-check.sh
```

This runs `cargo fmt --check`, `clippy`, the offline tests and a release build, then checks the version and the main commands of the built binary.

## GitHub CI

`.github/workflows/release.yml` runs the same checks when you push a tag such as `v0.3.0`, then creates a GitHub Release if there is none. Start it by hand (`gh workflow run release.yml`) to run only the checks.

## Release flow

1. Set the new version in `Cargo.toml` and run `cargo check` to update `Cargo.lock`.
2. Commit, push to `main`, and run the release workflow by hand.
3. Tag the commit and push the tag, for example `git tag v0.3.0 && git push origin v0.3.0`.
4. Update the Homebrew formula as described in [`homebrew.md`](homebrew.md).

## Runtime requirements for the bot

- The `researchbuddy` binary and `ffmpeg`
- `codex`, `claude` or `amp`, installed and logged in
- One search provider: run `researchbuddy setup`, or set its API key in the environment
- Chrome, only as a fallback for pages that a plain request and provider content API cannot read

## Important limitation

If you want a normal hosted production deployment on Railway, Render, Fly, or Kubernetes, the next step is not release automation. The next step is to replace or wrap `codex exec` with a first-party API integration and then add a real server entrypoint.
