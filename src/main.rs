mod engine;

use clap::{Parser, Subcommand};
use engine::{Engine, Result, WmasError, os_label, os_name, parse_app_id, platform_label};
use serde_json::{Value, json};
use std::io::{self, IsTerminal, Write};
use std::process;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(name = "wmas", version = VERSION, about = "Find and download older versions of App Store apps. With no command it starts an interactive session.")]
struct Cli {
    #[arg(
        long,
        global = true,
        value_name = "NAME",
        help = "Apple ID profile to use (default: the last one selected)"
    )]
    profile: Option<String>,
    #[arg(
        long,
        global = true,
        value_name = "P",
        help = "mac, iphone or ipad (default: the last one used)"
    )]
    platform: Option<String>,
    #[arg(long, global = true, help = "print JSON; messages go to stderr")]
    json: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "find an app")]
    Search {
        term: String,
        #[arg(
            long,
            help = "search the account's purchases, including apps pulled from sale"
        )]
        owned: bool,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    #[command(about = "list an app's versions with the minimum system each needs")]
    Versions {
        #[arg(help = "App ID, App Store link, or name")]
        app: String,
        #[arg(long, help = "probe every version (slow the first time, cached after)")]
        full: bool,
        #[arg(long, help = "show only what is already cached")]
        cached: bool,
        #[arg(
            long = "for-os",
            alias = "for-macos",
            alias = "for-ios",
            value_name = "X",
            help = "find the newest version that runs on system version X"
        )]
        for_os: Option<String>,
        #[arg(long, help = "get the licence if a free app is not owned yet")]
        acquire: bool,
    },
    #[command(about = "download one version")]
    Download {
        #[arg(help = "App ID, App Store link, or name")]
        app: String,
        #[arg(help = "version (8.2.11) or version ID")]
        version: String,
        #[arg(short, long, help = "destination directory")]
        output: Option<String>,
        #[arg(long)]
        acquire: bool,
    },
    #[command(about = "manage Apple ID profiles")]
    Accounts {
        #[command(subcommand)]
        action: Option<AccountCommand>,
    },
}

#[derive(Subcommand)]
enum AccountCommand {
    List,
    Add {
        name: String,
        #[arg(long)]
        email: String,
    },
    Use {
        name: String,
    },
    Rename {
        old: String,
        new: String,
    },
    Remove {
        name: String,
    },
}

fn say(text: &str, json_mode: bool) {
    if json_mode {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

fn note(text: &str) {
    eprintln!("  · {text}");
}

fn probe_progress(row: &Value, os: &str) {
    if row["from_cache"].as_bool() == Some(true) {
        return;
    }
    if !row["error"].is_null() {
        note(&format!(
            "version {} did not answer",
            row["ext_id"].as_str().unwrap_or("?")
        ));
    } else {
        note(&format!(
            "probed {} — {}",
            row["display_version"].as_str().unwrap_or("?"),
            os_label(os, row["min_os"].as_str().unwrap_or(""))
        ));
    }
}

fn who(info: Option<&Value>) -> String {
    info.map(|v| {
        format!(
            "{} <{}>",
            v["name"].as_str().unwrap_or(""),
            v["email"].as_str().unwrap_or("")
        )
    })
    .unwrap_or_else(|| "not signed in".into())
}

fn price_label(app: &Value) -> String {
    match app.get("price") {
        None | Some(Value::Null) => String::new(),
        Some(Value::Number(n)) if n.as_f64().unwrap_or(0.0) == 0.0 => "free".into(),
        Some(v) => v.to_string().trim_matches('"').to_string(),
    }
}

fn print_apps(apps: &[Value]) {
    for (i, app) in apps.iter().enumerate() {
        let price = price_label(app);
        println!(
            " {:2}) {} — {} — id {}{}",
            i + 1,
            app["name"].as_str().unwrap_or("?"),
            app["bundleID"].as_str().unwrap_or("?"),
            app["id"],
            if price.is_empty() {
                String::new()
            } else {
                format!(" — {price}")
            }
        );
    }
}

fn print_versions(engine: &mut Engine, app: &Value) -> Result<Vec<Value>> {
    let rows = engine.table(app["id"].as_i64().unwrap_or_default())?;
    let os = os_name(&engine.platform);
    println!(
        "{} for {} — {} version{} offered by the Store",
        app["name"].as_str().unwrap_or("?"),
        platform_label(&engine.platform),
        rows.len(),
        if rows.len() == 1 { "" } else { "s" }
    );
    println!(
        "  #  {:<14} {:<11} {:<16} {:<16} Version ID",
        "Version",
        "Released",
        "Minimum system",
        if engine.platform == "macos" {
            "Architectures"
        } else {
            "Devices"
        }
    );
    let mut numbered = Vec::new();
    let mut pending = Vec::new();
    let flush = |pending: &mut Vec<Value>| {
        if pending.is_empty() {
            return;
        }
        let inferred: Vec<String> = pending
            .iter()
            .filter_map(|row| row["min_os_inferred"].as_str().map(str::to_string))
            .collect();
        let failed = pending
            .iter()
            .filter(|row| row["state"] == "failed")
            .count();
        let hint = if !inferred.is_empty()
            && inferred.iter().all(|v| v == &inferred[0])
            && inferred.len() == pending.len()
        {
            format!("({}, inferred)", os_label(os, &inferred[0]))
        } else {
            "(minimum system unknown)".into()
        };
        println!(
            "   ·  {} not probed {}{}",
            pending.len(),
            hint,
            if failed > 0 {
                format!(", {failed} did not answer")
            } else {
                String::new()
            }
        );
        pending.clear();
    };
    for row in rows {
        if row["state"] != "probed" {
            pending.push(row);
            continue;
        }
        flush(&mut pending);
        numbered.push(row.clone());
        println!(
            " {:3}  {:<14} {:<11} {:<16} {:<16} {}",
            numbered.len(),
            row["display_version"].as_str().unwrap_or(""),
            row["release_date"].as_str().unwrap_or(""),
            format!("({})", os_label(os, row["min_os"].as_str().unwrap_or(""))),
            row["arch"].as_str().unwrap_or(""),
            row["ext_id"].as_str().unwrap_or("")
        );
    }
    flush(&mut pending);
    let missing = engine.unoffered(app["id"].as_i64().unwrap_or_default())?;
    if !missing.is_empty() {
        println!(
            "\nListed on the App Store page but NOT offered for download ({}); the Store no longer serves them:",
            missing.len()
        );
        println!(
            "  {}",
            missing
                .iter()
                .map(|entry| format!(
                    "{} ({})",
                    entry["version"].as_str().unwrap_or(""),
                    entry["date"].as_str().unwrap_or("")
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(numbered)
}

fn resolve_app(engine: &mut Engine, text: &str, interactive: bool) -> Result<Value> {
    if let Some(app_id) = parse_app_id(text) {
        return engine.app(app_id);
    }
    let apps = engine.search(text, 10)?;
    let exact: Vec<Value> = apps
        .iter()
        .filter(|a| a["name"].as_str().unwrap_or("").eq_ignore_ascii_case(text))
        .cloned()
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if apps.len() == 1 {
        return Ok(apps[0].clone());
    }
    if apps.is_empty() {
        return Err(WmasError::Message(format!(
            "nothing found for {:?}; try: search --owned",
            text
        )));
    }
    print_apps(&apps);
    if !interactive {
        return Err(WmasError::Message(
            "several apps match — pass an App ID".into(),
        ));
    }
    let choice = ask("App number: ", "")?;
    let i = choice
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0 && *n <= apps.len())
        .ok_or_else(|| WmasError::Message("no app chosen".into()))?;
    Ok(apps[i - 1].clone())
}

fn ensure_owned(
    engine: &mut Engine,
    app: &Value,
    acquire: bool,
    interactive: bool,
    json_mode: bool,
) -> Result<bool> {
    let ids = engine.version_ids(app["id"].as_i64().unwrap_or_default(), false)?;
    let Some(newest) = ids.last() else {
        return Err(WmasError::Message(
            "the Store returned no version list".into(),
        ));
    };
    match engine.probe(app["id"].as_i64().unwrap_or_default(), newest, false) {
        Ok(_) => Ok(true),
        Err(WmasError::LicenseRequired(_)) => {
            if app["price"].as_f64().unwrap_or(0.0) > 0.0 {
                say(
                    "This is a paid app that this account has not bought, so it cannot be downloaded.",
                    json_mode,
                );
                return Ok(false);
            }
            if !acquire
                && !(interactive
                    && ask(
                        "This account does not own the app yet. Get the free licence? [y/N]: ",
                        "",
                    )?
                    .eq_ignore_ascii_case("y"))
            {
                say(
                    "A licence is needed. Repeat with --acquire to get it (the app is free).",
                    json_mode,
                );
                return Ok(false);
            }
            engine.purchase(app["id"].as_i64().unwrap_or_default())?;
            say("Licence obtained.", json_mode);
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

fn report_download(result: &Value, os: &str, json_mode: bool) {
    say(
        &format!("Done: {}", result["path"].as_str().unwrap_or("")),
        json_mode,
    );
    say(
        &format!(
            "  version {}, {}, {} bytes",
            result["version"].as_str().unwrap_or(""),
            os_label(os, result["min_os"].as_str().unwrap_or("")),
            result["size"]
        ),
        json_mode,
    );
    say(
        &format!("  SHA-256: {}", result["sha256"].as_str().unwrap_or("")),
        json_mode,
    );
    say(
        &format!(
            "  check: {}{}",
            result["signature"].as_str().unwrap_or(""),
            if result["verified"].as_bool() == Some(true) {
                ""
            } else {
                "  <- WARNING: verification failed"
            }
        ),
        json_mode,
    );
}

fn ask(prompt: &str, default: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout()
        .flush()
        .map_err(|e| WmasError::Message(e.to_string()))?;
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) => Ok("q".into()),
        Ok(_) => {
            let answer = line.trim().to_string();
            if answer.eq_ignore_ascii_case("q") {
                Ok("q".into())
            } else if answer.is_empty() {
                Ok(default.to_string())
            } else {
                Ok(answer)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok("q".into()),
        Err(error) => Err(WmasError::Message(error.to_string())),
    }
}

fn pick<T: Clone>(items: &[T], choice: &str) -> Option<T> {
    choice
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| items.get(i))
        .cloned()
}

fn sign_in(
    engine: &mut Engine,
    profile: &str,
    email: &str,
    json_mode: bool,
) -> Result<Option<Value>> {
    say(
        &format!(
            "Signing in to the App Store as profile \"{profile}\". The password and 2FA code go straight to ipatool."
        ),
        json_mode,
    );
    engine.login(email, Some(profile))?;
    let info = engine.account(Some(profile))?;
    if let Some(ref info) = info {
        engine.use_profile(profile)?;
        say(&format!("Signed in: {}", who(Some(info))), json_mode);
    } else {
        say("Sign-in failed.", json_mode);
    }
    Ok(info)
}

fn add_account(engine: &mut Engine, profile: &str, email: &str, json_mode: bool) -> Result<bool> {
    engine.add_profile(profile)?;
    if sign_in(engine, profile, email, json_mode)?.is_none() {
        engine.forget(profile)?;
        return Ok(false);
    }
    Ok(true)
}

fn print_accounts(engine: &mut Engine, json_mode: bool) -> Result<Vec<String>> {
    let names: Vec<String> = engine.profiles().keys().cloned().collect();
    for (i, name) in names.iter().enumerate() {
        let mark = if name == &engine.profile { "*" } else { " " };
        let info = engine.account(Some(name))?;
        say(
            &format!(" {mark} {}) {:<14} {}", i + 1, name, who(info.as_ref())),
            json_mode,
        );
    }
    Ok(names)
}

fn account_menu(engine: &mut Engine, json_mode: bool) -> Result<()> {
    loop {
        say("\nApple ID profiles (* = current):", json_mode);
        let names = print_accounts(engine, json_mode)?;
        let choice = ask(
            "number — use, n — new, r <number> — rename, d <number> — remove, Enter — back, q — quit: ",
            "",
        )?;
        if choice.is_empty() || choice == "q" {
            return Ok(());
        }
        let mut parts = choice.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or("").to_lowercase();
        let argument = parts.next().unwrap_or("").trim();
        match command.as_str() {
            "n" => {
                let email = ask("Apple ID (e-mail): ", "")?;
                if email.is_empty() || email == "q" {
                    continue;
                }
                let suggested = email.split('@').next().unwrap_or("app").to_lowercase();
                let profile = ask(
                    &format!(
                        "Profile name — any label you like, e.g. work or us-store [{suggested}]: "
                    ),
                    &suggested,
                )?;
                if profile != "q" {
                    add_account(engine, &profile, &email, json_mode)?;
                }
            }
            "r" => {
                if let Some(old) = pick(&names, argument) {
                    let new = ask(&format!("New name for \"{old}\": "), "")?;
                    if !new.is_empty() && new != "q" {
                        engine.rename_profile(&old, &new)?;
                    }
                }
            }
            "d" => {
                if let Some(name) = pick(&names, argument)
                    && ask(&format!("Sign out and remove \"{name}\"? [y/N]: "), "")?
                        .eq_ignore_ascii_case("y")
                {
                    let removed = engine.forget(&name)?;
                    say(
                        if removed {
                            "Removed."
                        } else {
                            "Signed out (this profile is kept as the base one)."
                        },
                        json_mode,
                    );
                }
            }
            _ => {
                if let Some(name) = pick(&names, &choice) {
                    if engine.account(Some(&name))?.is_some() {
                        engine.use_profile(&name)?;
                        return Ok(());
                    }
                    let known = engine
                        .profiles()
                        .get(&name)
                        .and_then(|p| p.email.clone())
                        .unwrap_or_default();
                    let email = ask(
                        &format!(
                            "Apple ID for \"{name}\"{}: ",
                            if known.is_empty() {
                                String::new()
                            } else {
                                format!(" [{known}]")
                            }
                        ),
                        &known,
                    )?;
                    if !email.is_empty() && email != "q" {
                        sign_in(engine, &name, &email, json_mode)?;
                    }
                }
            }
        }
    }
}

fn account_step(engine: &mut Engine, json_mode: bool) -> Result<bool> {
    let info = engine.account(None)?;
    if info.is_none() {
        say(
            &format!(
                "Profile \"{}\" is not signed in to the App Store.",
                engine.profile
            ),
            json_mode,
        );
        account_menu(engine, json_mode)?;
        return Ok(engine.account(None)?.is_some());
    }
    say(
        &format!(
            "Account: {}  [profile {}]",
            who(info.as_ref()),
            engine.profile
        ),
        json_mode,
    );
    if ask("Enter — continue, s — switch account, q — quit: ", "")?.to_lowercase() == "s" {
        account_menu(engine, json_mode)?;
    }
    Ok(engine.account(None)?.is_some())
}

fn version_menu(engine: &mut Engine, app: &Value, json_mode: bool) -> Result<()> {
    if !ensure_owned(engine, app, false, true, json_mode)? {
        return Ok(());
    }
    say("Locating minimum-system boundaries…", json_mode);
    let os = os_name(&engine.platform);
    let callback = |row: &Value| probe_progress(row, os);
    engine.boundaries(app["id"].as_i64().unwrap_or_default(), Some(&callback))?;
    loop {
        println!();
        let numbered = print_versions(engine, app)?;
        println!();
        let choice = ask(
            &format!(
                "# or version — download, f — probe all, m <{} version> — newest for that system, Enter — back, q — quit: ",
                os
            ),
            "",
        )?;
        if choice.is_empty() || choice == "q" {
            return Ok(());
        }
        let action: Result<Option<Value>> = (|| {
            let app_id = app["id"].as_i64().unwrap_or_default();
            if choice.eq_ignore_ascii_case("f") {
                let ids = engine.version_ids(app_id, false)?;
                let cached = engine
                    .table(app_id)?
                    .iter()
                    .filter(|r| r["state"] != "unprobed")
                    .count();
                let todo = ids.len().saturating_sub(cached);
                say(
                    &format!(
                        "Probing the remaining {todo} versions (about {} min). Ctrl-C stops; results so far are kept.",
                        (todo * 7 / 60).max(1)
                    ),
                    json_mode,
                );
                engine.fill(app_id, Some(&callback), None)?;
                return Ok(None);
            }
            if choice == "m" || choice.to_lowercase().starts_with("m ") {
                let target = choice[1..].trim().to_string();
                let target = if target.is_empty() {
                    ask(&format!("{os} version (for example 15): "), "")?
                } else {
                    target
                };
                let row = engine.newest_for(app_id, &target, Some(&callback))?;
                say(
                    &format!(
                        "Newest version for {os} {target}: {}",
                        row.as_ref()
                            .map(|r| format!(
                                "{} ({}, {})",
                                r["display_version"],
                                r["release_date"],
                                os_label(os, r["min_os"].as_str().unwrap_or(""))
                            ))
                            .unwrap_or_else(|| "none".into())
                    ),
                    json_mode,
                );
                if row.is_none() || !ask("Download it? [y/N]: ", "")?.eq_ignore_ascii_case("y") {
                    return Ok(None);
                }
                return Ok(row);
            }
            if let Some(row) = pick(&numbered, &choice) {
                return Ok(Some(row));
            }
            let row = engine.find_version(app_id, &choice, Some(&callback))?;
            if row.as_ref().is_none_or(|r| !r["error"].is_null()) {
                say(
                    &format!("Version {:?} is not offered by the Store.", choice),
                    json_mode,
                );
                return Ok(None);
            }
            Ok(row)
        })();
        match action {
            Ok(Some(row)) => {
                say(
                    &format!(
                        "Downloading {} {}…",
                        app["name"].as_str().unwrap_or("app"),
                        row["display_version"].as_str().unwrap_or("")
                    ),
                    json_mode,
                );
                let result = engine.download(
                    app["id"].as_i64().unwrap_or_default(),
                    row["ext_id"].as_str().unwrap_or(""),
                    None,
                    true,
                )?;
                report_download(&result, os, json_mode);
            }
            Ok(None) => {}
            Err(error) => say(&format!("Error: {error}"), json_mode),
        }
    }
}

fn interactive(engine: &mut Engine, json_mode: bool) -> Result<i32> {
    say("WMAS — older versions of App Store apps", json_mode);
    if !account_step(engine, json_mode)? {
        return Ok(1);
    }
    loop {
        let prompt = format!(
            "[{}] App name, App ID or App Store link  (p — platform, o <text> — search purchases, a — accounts, q — quit): ",
            platform_label(&engine.platform)
        );
        let text = ask(&prompt, "")?;
        if text == "q" {
            return Ok(0);
        }
        if text.is_empty() {
            continue;
        }
        let result: Result<()> = (|| {
            if text == "a" {
                return account_menu(engine, json_mode);
            }
            if text == "p" || text.to_lowercase().starts_with("p ") {
                let wanted = text[1..].trim().to_string();
                let wanted = if wanted.is_empty() {
                    ask("Platform — mac, iphone or ipad: ", "")?
                } else {
                    wanted
                };
                if !wanted.is_empty() && wanted != "q" {
                    engine.set_platform(&wanted)?;
                }
                return Ok(());
            }
            let apps = if text == "o" || text.to_lowercase().starts_with("o ") {
                engine.owned(Some(text[1..].trim()))?
            } else if let Some(app_id) = parse_app_id(&text) {
                vec![engine.app(app_id)?]
            } else {
                engine.search(&text, 10)?
            };
            if apps.is_empty() {
                say(
                    "Nothing found. Apps pulled from sale can still be found with: o <text>",
                    json_mode,
                );
                return Ok(());
            }
            let app = if apps.len() == 1 {
                apps[0].clone()
            } else {
                print_apps(&apps);
                let choice = ask("App number (Enter — back): ", "")?;
                if choice.is_empty() || choice == "q" {
                    return Ok(());
                }
                let Some(app) = pick(&apps, &choice) else {
                    return Ok(());
                };
                app
            };
            version_menu(engine, &app, json_mode)
        })();
        match result {
            Ok(()) => {}
            Err(WmasError::NotSignedIn(_)) => {
                say(
                    "The App Store session has expired — sign in again.",
                    json_mode,
                );
                account_menu(engine, json_mode)?;
            }
            Err(error) => say(&format!("Error: {error}"), json_mode),
        }
    }
}

fn run() -> i32 {
    let cli = Cli::parse();
    let json_mode = cli.json;
    let notify = Box::new(|message: &str| note(message));
    let mut engine = match Engine::new(
        cli.profile.as_deref(),
        cli.platform.as_deref(),
        Some(notify),
    ) {
        Ok(engine) => engine,
        Err(error) => {
            say(&format!("Error: {error}"), json_mode);
            return 1;
        }
    };
    if cli.command.is_none() {
        return match interactive(&mut engine, json_mode) {
            Ok(code) => code,
            Err(WmasError::NotSignedIn(_)) => {
                say(
                    "Not signed in to the App Store. Run wmas with no arguments, or: wmas accounts add NAME --email APPLE_ID",
                    json_mode,
                );
                5
            }
            Err(error) => {
                say(&format!("Error: {error}"), json_mode);
                1
            }
        };
    }
    let result: Result<i32> = (|| match cli.command.unwrap() {
        Commands::Accounts { action } => {
            match action.unwrap_or(AccountCommand::List) {
                AccountCommand::List => {
                    if json_mode {
                        let mut profiles = serde_json::Map::new();
                        for name in engine.profiles().keys() {
                            profiles.insert(
                                name.clone(),
                                engine.account(Some(name))?.unwrap_or(Value::Null),
                            );
                        }
                        println!(
                            "{}",
                            serde_json::to_string_pretty(
                                &json!({"current":engine.profile,"profiles":profiles})
                            )
                            .map_err(|e| WmasError::Message(e.to_string()))?
                        );
                    } else {
                        print_accounts(&mut engine, false)?;
                    }
                }
                AccountCommand::Add { name, email } => {
                    return Ok(if add_account(&mut engine, &name, &email, json_mode)? {
                        0
                    } else {
                        5
                    });
                }
                AccountCommand::Use { name } => {
                    engine.use_profile(&name)?;
                    say(&format!("Current profile: {}", engine.profile), json_mode);
                }
                AccountCommand::Rename { old, new } => {
                    engine.rename_profile(&old, &new)?;
                    say(&format!("Profile \"{old}\" is now \"{new}\"."), json_mode);
                }
                AccountCommand::Remove { name } => {
                    let removed = engine.forget(&name)?;
                    say(
                        &format!(
                            "Profile \"{name}\" {}.",
                            if removed { "removed" } else { "signed out" }
                        ),
                        json_mode,
                    );
                }
            }
            Ok(0)
        }
        Commands::Search { term, owned, limit } => {
            let apps = if owned {
                engine.owned(Some(&term))?
            } else {
                engine.search(&term, limit)?
            };
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&apps)
                        .map_err(|e| WmasError::Message(e.to_string()))?
                );
            } else if apps.is_empty() {
                say("Nothing found.", false);
            } else {
                print_apps(&apps);
            }
            Ok(0)
        }
        Commands::Versions {
            app: input,
            full,
            cached,
            for_os,
            acquire,
        } => {
            let app = resolve_app(&mut engine, &input, io::stdin().is_terminal() && !json_mode)?;
            if !(cached && for_os.is_none())
                && !ensure_owned(&mut engine, &app, acquire, false, json_mode)?
            {
                return Ok(2);
            }
            let os = os_name(&engine.platform);
            let callback = |row: &Value| probe_progress(row, os);
            if let Some(target) = for_os {
                let row = engine.newest_for(
                    app["id"].as_i64().unwrap_or_default(),
                    &target,
                    Some(&callback),
                )?;
                if json_mode {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&row)
                            .map_err(|e| WmasError::Message(e.to_string()))?
                    );
                } else if let Some(ref row) = row {
                    say(
                        &format!(
                            "{}: newest version for {os} {target} is {} ({}, {}), version ID {}",
                            app["name"].as_str().unwrap_or("app"),
                            row["display_version"].as_str().unwrap_or(""),
                            row["release_date"].as_str().unwrap_or(""),
                            os_label(os, row["min_os"].as_str().unwrap_or("")),
                            row["ext_id"].as_str().unwrap_or("")
                        ),
                        false,
                    );
                } else {
                    say(&format!("No offered version runs on {os} {target}."), false);
                }
                Ok(if row.is_some() { 0 } else { 3 })
            } else {
                if full {
                    engine.fill(
                        app["id"].as_i64().unwrap_or_default(),
                        Some(&callback),
                        None,
                    )?;
                } else if !cached {
                    engine.boundaries(app["id"].as_i64().unwrap_or_default(), Some(&callback))?;
                }
                if json_mode {
                    let data = json!({"app":app,"versions":engine.table(app["id"].as_i64().unwrap_or_default())?,
                            "unoffered":engine.unoffered(app["id"].as_i64().unwrap_or_default())?});
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&data)
                            .map_err(|e| WmasError::Message(e.to_string()))?
                    );
                } else {
                    print_versions(&mut engine, &app)?;
                }
                Ok(0)
            }
        }
        Commands::Download {
            app: input,
            version,
            output,
            acquire,
        } => {
            let app = resolve_app(&mut engine, &input, io::stdin().is_terminal() && !json_mode)?;
            if !ensure_owned(&mut engine, &app, acquire, false, json_mode)? {
                return Ok(2);
            }
            let os = os_name(&engine.platform);
            let callback = |row: &Value| probe_progress(row, os);
            let row = engine.find_version(
                app["id"].as_i64().unwrap_or_default(),
                &version,
                Some(&callback),
            )?;
            if row.as_ref().is_none_or(|r| !r["error"].is_null()) {
                return Err(WmasError::Message(format!(
                    "version {:?} is not offered by the Store",
                    version
                )));
            }
            let result = engine.download(
                app["id"].as_i64().unwrap_or_default(),
                row.as_ref().unwrap()["ext_id"].as_str().unwrap_or(""),
                output.as_deref(),
                true,
            )?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result)
                        .map_err(|e| WmasError::Message(e.to_string()))?
                );
            } else {
                report_download(&result, os, false);
            }
            Ok(if result["verified"].as_bool() == Some(true) {
                0
            } else {
                4
            })
        }
    })();
    match result {
        Ok(code) => code,
        Err(WmasError::NotSignedIn(_)) => {
            say(
                "Not signed in to the App Store. Run wmas with no arguments, or: wmas accounts add NAME --email APPLE_ID",
                json_mode,
            );
            5
        }
        Err(WmasError::Message(error))
        | Err(WmasError::Throttled(error))
        | Err(WmasError::LicenseRequired(error)) => {
            say(&format!("Error: {error}"), json_mode);
            1
        }
    }
}

fn main() {
    process::exit(run());
}
