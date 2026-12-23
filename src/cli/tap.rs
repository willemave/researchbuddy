//! Homebrew tap repository exporter (`researchbuddy tap export`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;

pub struct TapExportRequest {
    pub output_dir: PathBuf,
    pub github_owner: String,
    pub source_repo: String,
    pub tap_repo: String,
    pub version: String,
    pub app_description: String,
}

pub fn detect_github_remote(repo_root: &Path) -> Option<(String, String)> {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let remote = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let slug = remote
        .strip_prefix("git@github.com:")
        .or_else(|| remote.strip_prefix("https://github.com/"))?;
    let slug = slug.strip_suffix(".git").unwrap_or(slug);
    let (owner, repo) = slug.split_once('/')?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

pub fn export_tap_repository(req: &TapExportRequest) -> Result<Vec<PathBuf>> {
    let formula_dir = req.output_dir.join("Formula");
    let workflow_dir = req.output_dir.join(".github").join("workflows");
    fs::create_dir_all(&formula_dir)?;
    fs::create_dir_all(&workflow_dir)?;

    let source_url = format!(
        "https://github.com/{}/{}/archive/refs/tags/v{}.tar.gz",
        req.github_owner, req.source_repo, req.version
    );
    let homepage = format!(
        "https://github.com/{}/{}",
        req.github_owner, req.source_repo
    );

    let formula = format!(
        r##"class Researchbuddy < Formula
  desc "{desc}"
  homepage "{homepage}"
  url "{source_url}"
  sha256 "REPLACE_WITH_RELEASE_SHA256"

  depends_on "cmake" => :build
  depends_on "rust" => :build
  depends_on "ffmpeg"

  def install
    system "cargo", "install", *std_cargo_args
    pkgshare.install "skills" if Dir.exist?("skills")
    pkgshare.install "docs" if Dir.exist?("docs")
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/researchbuddy --version")
    assert_match "ResearchBuddy", shell_output("#{{bin}}/researchbuddy --help")
    assert_path_exists pkgshare/"skills/research/SKILL.md"
  end
end
"##,
        desc = req.app_description
    );

    let readme = format!(
        "# {tap}\n\nHomebrew tap for [{repo}]({homepage}).\n\n## Install\n\n```bash\nbrew tap {owner}/{short}\nbrew install researchbuddy\n```\n",
        tap = req.tap_repo,
        repo = req.source_repo,
        owner = req.github_owner,
        short = req.tap_repo.strip_prefix("homebrew-").unwrap_or(&req.tap_repo),
    );

    let workflow = "name: validate\n\non:\n  push:\n    branches:\n      - main\n  pull_request:\n\njobs:\n  brew-validate:\n    runs-on: macos-latest\n    steps:\n      - uses: actions/checkout@v4\n      - run: brew audit --strict --online ./Formula/researchbuddy.rb\n";

    let files = vec![
        (req.output_dir.join("README.md"), readme),
        (formula_dir.join("researchbuddy.rb"), formula),
        (workflow_dir.join("validate.yml"), workflow.to_string()),
    ];

    let mut written = Vec::with_capacity(files.len());
    for (path, content) in files {
        fs::write(&path, content)?;
        written.push(path);
    }
    Ok(written)
}
