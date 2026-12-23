//! `wshm models`, and the provider and model questions of
//! `wshm config init` and `wshm login`.

use std::io::IsTerminal;

use anyhow::{Context, Result};

use crate::ai::catalog::{self, Entry};
use crate::ai::models::{self, Model};
use crate::cli::ModelsArgs;
use crate::config::{AiConfig, Config};
use crate::login::read_line;

/// Models shown to choose from; the others are found with `wshm models`.
const SHOWN: usize = 20;

pub async fn run(args: &ModelsArgs, json: bool) -> Result<()> {
    let ai = Config::load_ai()?;
    if args.providers {
        return providers(&ai, json);
    }
    let id = args.provider.as_deref().unwrap_or(&ai.provider);
    let e = catalog::entry(&ai, id)?;
    let list = models::list(&e).await?;
    let default = e.provider.default_model.as_deref();
    let resolved = default.and_then(|d| match models::is_pattern(d) {
        true => models::pick(d, &list).map(|m| m.id.as_str()),
        false => Some(d),
    });
    if json {
        let out = serde_json::json!({
            "provider": e.id,
            "default_model": default,
            "default_resolved": resolved,
            "models": *list,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    println!("{}: {} models", e.name(), list.len());
    if let (Some(d), Some(r)) = (default, resolved) {
        println!("Default: {d} (now {r})");
    }
    println!();
    for m in list.iter() {
        println!("{}", line(m));
    }
    Ok(())
}

fn line(m: &Model) -> String {
    let day = m
        .created
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let ending = if m.deprecated { "  (deprecated)" } else { "" };
    format!("{day:<10}  {}{ending}", m.id)
}

fn providers(ai: &AiConfig, json: bool) -> Result<()> {
    let entries = catalog::entries(ai);
    if json {
        let all: Vec<_> = entries.iter().map(Entry::describe).collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    for e in &entries {
        println!("{:<16} {:<24} {}", e.id, e.name(), key_state(e));
    }
    Ok(())
}

fn key_state(e: &Entry) -> String {
    let names = e.provider.key_env.iter().flatten().cloned();
    let names = names.collect::<Vec<_>>().join(" or ");
    match (e.has_key(), e.needs_key()) {
        (true, _) => "key set".into(),
        (false, true) => format!("no key ({names})"),
        (false, false) => "no key needed".into(),
    }
}

pub fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Create the config template; asks for the provider and the model in a
/// terminal.
pub async fn init() -> Result<()> {
    if !interactive() || std::path::Path::new(".wshm/config.toml").exists() {
        return Config::init_template();
    }
    let ai = Config::load_ai()?;
    let e = ask_provider(&ai)?;
    let model = ask_model(&e).await?;
    Config::init_with(&e.id, &model)?;
    if e.needs_key() && !e.has_key() {
        println!("{} needs a key: run `wshm login --ai`.", e.name());
    }
    Ok(())
}

/// Ask for a provider, by number or by name.
pub fn ask_provider(ai: &AiConfig) -> Result<Entry> {
    let entries = catalog::entries(ai);
    let default = catalog::canonical(&ai.provider);
    println!("AI providers:");
    for (i, e) in entries.iter().enumerate() {
        println!("  {:>2}  {:<24} {}", i + 1, e.name(), key_state(e));
    }
    let answer = read_line(&format!("\nProvider, number or id [{default}]: "))?;
    let id = match answer.parse::<usize>() {
        Ok(n) => &entries.get(n.wrapping_sub(1)).context("no such number")?.id,
        Err(_) if answer.is_empty() => default,
        Err(_) => answer.as_str(),
    };
    catalog::entry(ai, id)
}

/// Ask for a model. Empty means the default of the provider.
async fn ask_model(e: &Entry) -> Result<String> {
    let default = e.provider.default_model.clone().unwrap_or_default();
    let list = match models::list(e).await {
        Ok(list) => list,
        Err(err) => {
            println!("\nNo list to choose from: {err:#}");
            Default::default()
        }
    };
    if !list.is_empty() {
        println!("\nModels of {}, newest first:", e.name());
    }
    for (i, m) in list.iter().take(SHOWN).enumerate() {
        println!("  {:>2}  {}", i + 1, line(m));
    }
    if list.len() > SHOWN {
        println!(
            "      {} more: `wshm models --provider {}`",
            list.len() - SHOWN,
            e.id
        );
    }
    let shown = if default.is_empty() {
        "its own"
    } else {
        &default
    };
    let answer = read_line(&format!(
        "\nModel, number, name or pattern (`*` is the newest version) [{shown}]: "
    ))?;
    Ok(match answer.parse::<usize>() {
        Ok(n) => list
            .get(n.wrapping_sub(1))
            .context("no such number")?
            .id
            .clone(),
        Err(_) if answer.is_empty() => default,
        Err(_) => answer,
    })
}
