//! `researchbuddy setup`: choose how to search the web, test it once, and save the choice.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{ensure, Context, Result};
use clap::Args;

use crate::config::{resolve_x_token_in_env, SearchProviderSetting, Settings};
use crate::domain::SearchProviderName;
use crate::providers::browser::build_http_client;
use crate::providers::media::x::XPlan;
use crate::providers::search::SearchProvider;

#[derive(Args, Debug)]
pub struct SetupArgs {
    /// Search provider. Without it, setup asks.
    #[arg(long = "provider", value_enum)]
    pub provider: Option<SearchProviderName>,

    /// API key for the provider. Without it, a key that is already configured is used.
    #[arg(long = "api-key", requires = "provider")]
    pub api_key: Option<String>,

    /// Bearer token for the X lane (optional).
    #[arg(long = "x-bearer-token")]
    pub x_bearer_token: Option<String>,

    /// Save without running the test search.
    #[arg(long = "skip-test", default_value_t = false)]
    pub skip_test: bool,
}

pub async fn run_setup(args: SetupArgs, settings: &Settings) -> Result<i32> {
    let interactive = args.provider.is_none();
    ensure!(
        !interactive || io::stdin().is_terminal(),
        "setup asks questions, so it needs a terminal. For scripts, pass --provider exa|tavily|firecrawl"
    );
    let provider = match args.provider {
        Some(provider) => provider,
        None => ask_provider()?,
    };
    let new_key = match args.api_key {
        Some(key) => Some(checked_secret(&key, "API key")?),
        None if interactive => ask_api_key(provider, settings)?,
        None => None,
    };
    let x_token = match args.x_bearer_token {
        Some(token) => Some(checked_secret(&token, "X bearer token")?),
        None if interactive && settings.x_bearer_token.is_empty() => {
            println!(
                "\nThe X lane searches posts on X for tech and business questions, for at most ${:.2} a run by default.",
                XPlan::SMALL.max_usd()
            );
            ask_optional_secret("X bearer token (Enter to skip): ", "X bearer token")?
        }
        None => None,
    };

    let mut chosen = settings.clone();
    chosen.search_provider = SearchProviderSetting::Explicit(provider);
    let key_name = provider.env_key_name();
    match &new_key {
        Some(key) => chosen.set_search_provider_api_key(provider, key),
        None => ensure!(
            !settings.search_provider_api_key(provider).is_empty(),
            "no {key_name} is configured: pass --api-key"
        ),
    }

    if args.skip_test {
        println!("Skipped the test search.");
    } else {
        println!("Testing {provider} with one search...");
        test_search(&chosen)
            .await
            .context("the test search failed, so nothing was saved")?;
        println!("The test search worked.");
    }

    let mut values = vec![("SEARCH_PROVIDER", provider.as_str())];
    if let Some(key) = new_key.as_deref() {
        values.push((key_name, key));
    }
    values.extend(x_token.as_deref().map(|token| ("X_BEARER_TOKEN", token)));
    let path = settings.data_dir.join(".env");
    update_env_file(&path, &values)?;
    println!("Saved to {}.", path.display());
    if x_token.is_some() {
        println!("The X token was saved without a test, because X bills for each read.");
    }
    let process_env: HashMap<String, String> = std::env::vars().collect();
    for (name, saved) in values {
        if let Some(overriding) = process_env_override(&process_env, name, saved) {
            println!("Note: a different {overriding} in your environment overrides this file. Unset it to use the saved value.");
        }
    }
    println!("Next: researchbuddy doctor");
    Ok(0)
}

fn process_env_override(
    process_env: &HashMap<String, String>,
    name: &str,
    saved: &str,
) -> Option<String> {
    if name == "X_BEARER_TOKEN" {
        let (env_key, current) = resolve_x_token_in_env(process_env)?;
        return (current != saved).then(|| env_key.to_string());
    }
    let current = process_env.get(name)?.trim();
    if current.is_empty() {
        return None;
    }
    let same = if name == "SEARCH_PROVIDER" {
        current.eq_ignore_ascii_case(saved)
    } else {
        current == saved
    };
    (!same).then(|| name.to_string())
}

async fn test_search(settings: &Settings) -> Result<()> {
    let provider = SearchProvider::from_settings(build_http_client()?, settings)?;
    let result = provider.search("deep research tools", 1).await;
    ensure!(!result?.hits.is_empty(), "the search returned no results");
    Ok(())
}

fn ask_provider() -> Result<SearchProviderName> {
    println!("How should ResearchBuddy search the web? (All three offer a monthly $0 free tier with no credit card.)");
    for (number, provider) in (1..).zip(SearchProviderName::ALL) {
        let about = match provider {
            SearchProviderName::Exa => "Exa (recommended — $10/mo free, no card)",
            SearchProviderName::Tavily => "Tavily (1,000 credits/mo free, no card)",
            SearchProviderName::Firecrawl => "Firecrawl (1,000 credits/mo free, no card)",
        };
        println!("  {number}. {about}");
    }
    loop {
        let answer = ask("Choice [1]: ")?;
        if let Some(provider) = parse_choice(&answer) {
            return Ok(provider);
        }
        println!(
            "Enter a number from 1 to {}.",
            SearchProviderName::ALL.len()
        );
    }
}

/// A number from the menu or a provider's name. Nothing means the first option.
fn parse_choice(answer: &str) -> Option<SearchProviderName> {
    if answer.is_empty() {
        return SearchProviderName::ALL.first().copied();
    }
    match answer.parse::<usize>() {
        Ok(number) => SearchProviderName::ALL.get(number.checked_sub(1)?).copied(),
        Err(_) => SearchProviderName::parse(answer),
    }
}

/// A new key, or `None` to keep the configured one.
fn ask_api_key(provider: SearchProviderName, settings: &Settings) -> Result<Option<String>> {
    let name = provider.env_key_name();
    let signup = provider.signup_url();
    if settings.search_provider_api_key(provider).is_empty() {
        println!("\nGet a free API key at {signup}");
        let key = ask_optional_secret(&format!("{name}: "), name)?;
        ensure!(key.is_some(), "no key entered, so nothing was saved");
        return Ok(key);
    }
    ask_optional_secret(&format!("{name} (Enter to keep the current one): "), name)
}

fn ask(question: &str) -> Result<String> {
    print!("{question}");
    io::stdout().flush()?;
    let mut answer = String::new();
    let read = io::stdin().lock().read_line(&mut answer)?;
    ensure!(read > 0, "input ended, so nothing was saved");
    Ok(answer.trim().to_string())
}

fn ask_optional_secret(question: &str, what: &str) -> Result<Option<String>> {
    let set_echo = |mode: &str| {
        let status = Command::new("stty")
            .arg(mode)
            .stdin(Stdio::inherit())
            .stderr(Stdio::null())
            .status();
        status.is_ok_and(|s| s.success())
    };
    // Fail closed if terminal echo cannot be disabled so secrets are never printed on screen.
    ensure!(
        set_echo("-echo"),
        "could not hide terminal input for {what}; pass it via CLI flags or edit ~/.researchbuddy/.env directly"
    );
    let answer = ask(question);
    let _ = set_echo("echo");
    println!();
    match answer?.as_str() {
        "" => Ok(None),
        secret => checked_secret(secret, what).map(Some),
    }
}

/// Only characters that need no quoting in a `.env` file. Real keys have no others.
fn checked_secret(raw: &str, what: &str) -> Result<String> {
    let secret = raw.trim();
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_.%+/=:~".contains(c);
    ensure!(!secret.is_empty(), "the {what} is empty");
    ensure!(
        secret.chars().all(is_plain),
        "the {what} contains a space or another character that keys do not have"
    );
    Ok(secret.to_string())
}

/// Set `values` and keep every other line as it is. Serialized with a lock file, replaced in one
/// step, and readable only by the owner.
fn update_env_file(path: &Path, values: &[(&str, &str)]) -> Result<()> {
    // Write through a valid symlink instead of replacing it; a dangling symlink is replaced.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().context("the settings file has no folder")?;
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let lock_path = dir.join(".env.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("could not open lock file {}", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("could not lock {}", lock_path.display()))?;

    let current = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("could not read {}", path.display())),
    };

    let mut lines: Vec<String> = current.lines().map(str::to_string).collect();
    for (key, value) in values {
        let new_line = format!("{key}={value}");
        // The first line for a key is the one that counts.
        match lines.iter_mut().find(|line| env_key(line) == Some(*key)) {
            Some(line) => *line = new_line,
            None => lines.push(new_line),
        }
    }

    // Temporary files are created with mode 0600.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(file, "{}", lines.join("\n"))?;
    file.persist(&path)
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(())
}

fn env_key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let line = line.strip_prefix("export ").unwrap_or(line);
    line.split_once('=').map(|(key, _)| key.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_keeps_other_settings_and_hides_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("home/.env");
        update_env_file(&path, &[("SEARCH_PROVIDER", "exa")]).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "SEARCH_PROVIDER=exa\n");

        let before = "# mine\nMAX_URLS=5\n#SEARCH_PROVIDER=old\nexport SEARCH_PROVIDER=tavily\nNOT_EXA_API_KEY=x\n";
        fs::write(&path, before).unwrap();
        update_env_file(&path, &[("SEARCH_PROVIDER", "exa"), ("EXA_API_KEY", "k1")]).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\nMAX_URLS=5\n#SEARCH_PROVIDER=old\nSEARCH_PROVIDER=exa\nNOT_EXA_API_KEY=x\nEXA_API_KEY=k1\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn menu_accepts_numbers_names_and_enter() {
        assert_eq!(parse_choice(""), Some(SearchProviderName::Exa));
        assert_eq!(parse_choice("3"), Some(SearchProviderName::Firecrawl));
        assert_eq!(parse_choice("Tavily"), Some(SearchProviderName::Tavily));
        for wrong in ["0", "4", "chrome", "bing"] {
            assert_eq!(parse_choice(wrong), None);
        }
    }

    #[test]
    fn rejects_keys_that_would_break_the_file() {
        assert_eq!(checked_secret(" abc-1%2F= ", "key").unwrap(), "abc-1%2F=");
        for wrong in ["", "a b", "a\nX=1", "a#b", "\"a\""] {
            assert!(checked_secret(wrong, "key").is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn warns_when_x_token_alias_in_process_env_overrides_saved_token() {
        let env = HashMap::from([("X_APP_BEARER_TOKEN".into(), "other_tok".into())]);
        assert_eq!(
            process_env_override(&env, "X_BEARER_TOKEN", "saved_tok").as_deref(),
            Some("X_APP_BEARER_TOKEN")
        );
        assert_eq!(
            process_env_override(&env, "X_BEARER_TOKEN", "other_tok"),
            None
        );
        // API secrets are case-sensitive.
        let key_env = HashMap::from([("EXA_API_KEY".into(), "AbC".into())]);
        assert_eq!(
            process_env_override(&key_env, "EXA_API_KEY", "abc").as_deref(),
            Some("EXA_API_KEY")
        );
    }

    #[cfg(unix)]
    #[test]
    fn updating_env_follows_valid_symlink_and_replaces_dangling_symlink() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();

        let target = dir.path().join("real.env");
        fs::write(&target, "KEEP=1\n").unwrap();
        let valid_link = dir.path().join("valid.env");
        symlink(&target, &valid_link).unwrap();
        update_env_file(&valid_link, &[("SEARCH_PROVIDER", "exa")]).unwrap();
        assert!(fs::symlink_metadata(&valid_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "KEEP=1\nSEARCH_PROVIDER=exa\n"
        );

        let dangling = dir.path().join("dangling.env");
        symlink(dir.path().join("missing.env"), &dangling).unwrap();
        update_env_file(&dangling, &[("SEARCH_PROVIDER", "tavily")]).unwrap();
        assert!(!fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(&dangling).unwrap(),
            "SEARCH_PROVIDER=tavily\n"
        );
    }
}
