---
name: verify
description: Verify ResearchBuddy CLI, retrieval or synthesis after changes, before handoff, or when asked to reproduce a regression.
---

# Verify ResearchBuddy CLI, retrieval or synthesis

Read the repository AGENTS.md. Identify the expected observable result and reproduce the issue first when possible.

From repo root use the fake providers in tests/workflow_integration.rs. Keep live providers disabled and use temporary run storage.

    export REDDIT_SEARCH_ENABLED=false HN_SEARCH_ENABLED=false YOUTUBE_MAX_VIDEOS=0 PODCAST_MAX_EPISODES=0
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test --test workflow_integration
    cargo test
    cargo build --release
    target/release/researchbuddy start --help

Check full_review_workflow_and_followup_work_end_to_end and all_search_401_fails_run_and_withholds_synthesis actually ran. Trace citations to fixture URLs and verify follow-up reuses evidence without recrawling. Assert total retrieval failure yields Failed with no synthesis.md. For CLI changes check help and invalid arguments including missing --domain before any paid request.

Confirm relevant tests actually ran. Fix in-scope failures and repeat the failing scenario and adjacent checks. Report commands, expected and observed outcomes, evidence locations and any blocked or skipped checks. Distinguish simulated results from live behavior.
