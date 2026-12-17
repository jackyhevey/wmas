use regex::Regex;
use reqwest::blocking::Client;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const VERSION_LIST_TTL: u64 = 6 * 60 * 60;
const FAILED_PROBE_TTL: u64 = 24 * 60 * 60;
const HISTORY_TTL: u64 = 6 * 60 * 60;
const AUTO_FILL_LIMIT: usize = 8;
const HISTORY_COUNTRIES: [&str; 4] = ["us", "ru", "gb", "de"];
const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";

#[derive(Debug)]
pub enum WmasError {
    Message(String),
    Throttled(String),
    NotSignedIn(String),
    LicenseRequired(String),
}

impl std::fmt::Display for WmasError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(s)
            | Self::Throttled(s)
            | Self::NotSignedIn(s)
            | Self::LicenseRequired(s) => {
                write!(f, "{s}")
            }
        }
    }
}

impl std::error::Error for WmasError {}

pub type Result<T> = std::result::Result<T, WmasError>;
type Notify = Box<dyn Fn(&str)>;

fn fail(error: impl std::fmt::Display) -> WmasError {
    WmasError::Message(error.to_string())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn value_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn version_key(text: &str) -> Vec<i64> {
    let re = Regex::new(r"\d+").expect("static regex");
    let mut parts: Vec<i64> = re
        .find_iter(text)
        .filter_map(|m| m.as_str().parse().ok())
        .collect();
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    if parts.is_empty() { vec![-1] } else { parts }
}

pub fn parse_app_id(text: &str) -> Option<i64> {
    let text = text.trim();
    let re = Regex::new(r"(?i)^(?:id)?(\d+)$|/id(\d+)").expect("static regex");
    re.captures(text)
        .and_then(|caps| caps.get(1).or_else(|| caps.get(2)))
        .and_then(|m| m.as_str().parse().ok())
}

fn safe_name(text: &str) -> String {
    let re = Regex::new(r"[^A-Za-z0-9._-]+").expect("static regex");
    let value = re.replace_all(text, "-").trim_matches('-').to_string();
    if value.is_empty() {
        "app".into()
    } else {
        value
    }
}

pub fn normalize_platform(text: Option<&str>) -> Result<String> {
    let name = text.unwrap_or("macos").trim().to_lowercase();
    let normalized = match name.as_str() {
        "mac" | "osx" => "macos",
        "ios" => "iphone",
        "ipados" => "ipad",
        _ => name.as_str(),
    };
    if !matches!(normalized, "macos" | "iphone" | "ipad") {
        return Err(WmasError::Message(format!(
            "unknown platform {:?}: use mac, iphone or ipad",
            text.unwrap_or("")
        )));
    }
    Ok(normalized.to_string())
}

pub fn platform_label(platform: &str) -> &'static str {
    match platform {
        "iphone" => "iPhone",
        "ipad" => "iPad",
        _ => "Mac",
    }
}

pub fn os_name(platform: &str) -> &'static str {
    match platform {
        "iphone" => "iOS",
        "ipad" => "iPadOS",
        _ => "macOS",
    }
}

fn platform_entity(platform: &str) -> &'static str {
    match platform {
        "iphone" => "software",
        "ipad" => "iPadSoftware",
        _ => "macSoftware",
    }
}

fn platform_page(platform: &str) -> &'static str {
    match platform {
        "iphone" => "iphone",
        "ipad" => "ipad",
        _ => "mac",
    }
}

fn platform_extension(platform: &str) -> &'static str {
    if platform == "macos" { ".pkg" } else { ".ipa" }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub storage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_profile")]
    pub current: String,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

fn default_profile() -> String {
    "default".into()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            current: default_profile(),
            profiles: BTreeMap::new(),
            platform: None,
        }
    }
}

pub struct Engine {
    pub profile: String,
    pub platform: String,
    config: Config,
    config_path: PathBuf,
    db: Connection,
    ipatool: PathBuf,
    pace: Duration,
    last_call: SystemTime,
    notify: Option<Notify>,
    client: Client,
}

impl Engine {
    pub fn new(
        profile: Option<&str>,
        platform: Option<&str>,
        notify: Option<Notify>,
    ) -> Result<Self> {
        let state = Path::new(ROOT).join("state");
        fs::create_dir_all(&state).map_err(fail)?;
        let config_path = state.join("config.json");
        let mut config = if config_path.exists() {
            serde_json::from_slice::<Config>(&fs::read(&config_path).map_err(fail)?)
                .map_err(fail)?
        } else {
            Config::default()
        };
        for (label, entry) in &mut config.profiles {
            if entry.storage.is_empty() && label != "default" {
                entry.storage = label.clone();
            }
        }
        if config.profiles.is_empty() {
            config.profiles.insert("default".into(), Profile::default());
        }
        if !config.profiles.contains_key(&config.current) {
            config.current = config
                .profiles
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(default_profile);
        }
        let selected = profile.unwrap_or(&config.current).to_string();
        if !config.profiles.contains_key(&selected) {
            return Err(WmasError::Message(format!(
                "unknown profile {:?}; run 'wmas accounts' to list profiles",
                selected
            )));
        }
        let selected_platform = normalize_platform(platform.or(config.platform.as_deref()))?;
        let db = Connection::open(state.join("cache.sqlite3")).map_err(fail)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS apps (
                app_id INTEGER PRIMARY KEY, bundle_id TEXT, name TEXT, price REAL, seen_at REAL);
             CREATE TABLE IF NOT EXISTS version_lists (
                app_id INTEGER PRIMARY KEY, ids TEXT NOT NULL, fetched_at REAL NOT NULL);
             CREATE TABLE IF NOT EXISTS versions (
                app_id INTEGER NOT NULL, ext_id TEXT NOT NULL, display_version TEXT,
                bundle_version TEXT, release_date TEXT, min_os TEXT, arch TEXT,
                package_size INTEGER, error TEXT, probed_at REAL NOT NULL,
                PRIMARY KEY (app_id, ext_id));
             CREATE TABLE IF NOT EXISTS histories (
                app_id INTEGER PRIMARY KEY, entries TEXT NOT NULL, fetched_at REAL NOT NULL);
             CREATE TABLE IF NOT EXISTS version_lists_v2 (
                app_id INTEGER NOT NULL, platform TEXT NOT NULL, ids TEXT NOT NULL, fetched_at REAL NOT NULL,
                PRIMARY KEY (app_id, platform));
             CREATE TABLE IF NOT EXISTS histories_v2 (
                app_id INTEGER NOT NULL, platform TEXT NOT NULL, entries TEXT NOT NULL, fetched_at REAL NOT NULL,
                PRIMARY KEY (app_id, platform));
             INSERT OR IGNORE INTO version_lists_v2 SELECT app_id, 'macos', ids, fetched_at FROM version_lists;
             CREATE TABLE IF NOT EXISTS downloads (
                app_id INTEGER, ext_id TEXT, path TEXT, sha256 TEXT, signature TEXT, at REAL);",
        ).map_err(fail)?;
        let ipatool = env::var_os("WMAS_IPATOOL")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(ROOT).join("bin/ipatool"));
        let client = Client::builder()
            .user_agent(BROWSER_UA)
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(fail)?;
        Ok(Self {
            profile: selected,
            platform: selected_platform,
            config,
            config_path,
            db,
            ipatool,
            pace: Duration::from_millis(2500),
            last_call: SystemTime::UNIX_EPOCH,
            notify,
            client,
        })
    }

    fn save_config(&self) -> Result<()> {
        let text = serde_json::to_string_pretty(&self.config).map_err(fail)? + "\n";
        fs::write(&self.config_path, text).map_err(fail)
    }

    fn entry(&self, label: Option<&str>) -> Result<&Profile> {
        let name = label.unwrap_or(&self.profile);
        self.config
            .profiles
            .get(name)
            .ok_or_else(|| WmasError::Message(format!("unknown profile {:?}", name)))
    }

    fn env_for(&self, profile: Option<&str>) -> Result<HashMap<String, String>> {
        let mut vars: HashMap<String, String> = env::vars().collect();
        let storage = &self.entry(profile)?.storage;
        if storage.is_empty() {
            vars.remove("IPATOOL_PROFILE");
        } else {
            vars.insert("IPATOOL_PROFILE".into(), storage.clone());
        }
        Ok(vars)
    }

    fn ipatool(
        &mut self,
        args: &[String],
        paced: bool,
        profile: Option<&str>,
        show_progress: bool,
    ) -> Result<Value> {
        let mut soft_retry = false;
        let mut attempt = 0;
        loop {
            if paced
                && let Ok(elapsed) = self.last_call.elapsed()
                && elapsed < self.pace
            {
                thread::sleep(self.pace - elapsed);
            }
            let mut command = Command::new(&self.ipatool);
            command
                .args(args)
                .args(["--format", "json", "--non-interactive"])
                .envs(self.env_for(profile)?);
            command.stdout(Stdio::piped());
            command.stderr(if show_progress {
                Stdio::inherit()
            } else {
                Stdio::piped()
            });
            let output = command.output().map_err(|e| {
                WmasError::Message(format!(
                    "could not run ipatool at {}: {e}",
                    self.ipatool.display()
                ))
            })?;
            self.last_call = SystemTime::now();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let data = stdout.lines().rev().find_map(|line| {
                let line = line.trim();
                if line.starts_with('{') {
                    serde_json::from_str::<Value>(line).ok()
                } else {
                    None
                }
            });
            if let Some(value) = data.as_ref()
                && output.status.success()
                && value["level"] != "error"
                && value.get("error").is_none()
            {
                return Ok(value.clone());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            let error = data
                .as_ref()
                .and_then(|v| v.get("error"))
                .map(value_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if stderr.trim().is_empty() {
                        "ipatool returned no reply".into()
                    } else {
                        let tail: String = stderr
                            .chars()
                            .rev()
                            .take(400)
                            .collect::<String>()
                            .chars()
                            .rev()
                            .collect();
                        tail.trim().to_string()
                    }
                });
            let lower = error.to_lowercase();
            if lower.contains("not be found in the keyring")
                || lower.contains("failed to get account")
                || lower.contains("password token")
                || lower.contains("sign-in")
                || lower.contains("sign in")
                || lower.contains("signin")
            {
                return Err(WmasError::NotSignedIn(error));
            }
            if lower.contains("license") {
                return Err(WmasError::LicenseRequired(error));
            }
            let throttled = [
                "http 429",
                "http 403",
                "http 5",
                "eof",
                "connection reset",
                "timeout",
                "non-plist",
                "invalid response",
            ]
            .iter()
            .any(|needle| lower.contains(needle));
            if throttled {
                if attempt >= 4 {
                    return Err(WmasError::Throttled(error));
                }
                let delay = 20 * (1u64 << attempt);
                attempt += 1;
                if let Some(notify) = &self.notify {
                    notify(&format!(
                        "Apple is throttling requests; waiting {delay} s (retry {attempt} of 4)"
                    ));
                }
                thread::sleep(Duration::from_secs(delay));
                continue;
            }
            if !soft_retry {
                soft_retry = true;
                thread::sleep(Duration::from_secs(8));
                continue;
            }
            return Err(WmasError::Message(error));
        }
    }

    pub fn set_platform(&mut self, platform: &str) -> Result<()> {
        self.platform = normalize_platform(Some(platform))?;
        self.config.platform = Some(self.platform.clone());
        self.save_config()
    }

    pub fn profiles(&self) -> BTreeMap<String, Profile> {
        self.config.profiles.clone()
    }

    pub fn account(&mut self, profile: Option<&str>) -> Result<Option<Value>> {
        let label = profile.unwrap_or(&self.profile).to_string();
        let result = self.ipatool(&["auth".into(), "info".into()], false, Some(&label), false);
        match result {
            Err(WmasError::NotSignedIn(_)) => Ok(None),
            Err(e) => Err(e),
            Ok(data) => {
                let info = json!({"name": data["name"].as_str().unwrap_or(""), "email": data["email"].as_str().unwrap_or("")});
                if let Some(entry) = self.config.profiles.get_mut(&label) {
                    entry.name = info["name"].as_str().map(str::to_string);
                    entry.email = info["email"].as_str().map(str::to_string);
                }
                self.save_config()?;
                Ok(Some(info))
            }
        }
    }

    pub fn use_profile(&mut self, name: &str) -> Result<()> {
        self.entry(Some(name))?;
        self.profile = name.to_string();
        self.config.current = name.to_string();
        self.save_config()
    }

    fn check_profile_label(label: &str) -> Result<()> {
        let re = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$").expect("static regex");
        if !re.is_match(label) {
            return Err(WmasError::Message(format!(
                "invalid profile name {:?}: use letters, digits, dot, underscore or hyphen",
                label
            )));
        }
        Ok(())
    }

    pub fn add_profile(&mut self, label: &str) -> Result<()> {
        Self::check_profile_label(label)?;
        if self
            .config
            .profiles
            .keys()
            .any(|name| name.eq_ignore_ascii_case(label))
        {
            return Err(WmasError::Message(format!(
                "profile {:?} already exists",
                label
            )));
        }
        let used: HashSet<String> = self
            .config
            .profiles
            .values()
            .map(|p| p.storage.clone())
            .collect();
        let base = safe_name(label).to_lowercase();
        let mut storage = base.clone();
        let mut suffix = 2;
        while used.contains(&storage) {
            storage = format!("{base}-{suffix}");
            suffix += 1;
        }
        self.config.profiles.insert(
            label.into(),
            Profile {
                storage,
                name: None,
                email: None,
            },
        );
        self.save_config()
    }

    pub fn rename_profile(&mut self, old: &str, new: &str) -> Result<()> {
        let entry = self.entry(Some(old))?.clone();
        Self::check_profile_label(new)?;
        if self
            .config
            .profiles
            .iter()
            .any(|(name, _)| name != old && name.eq_ignore_ascii_case(new))
        {
            return Err(WmasError::Message(format!(
                "profile {:?} already exists",
                new
            )));
        }
        let mut renamed = BTreeMap::new();
        for (name, value) in std::mem::take(&mut self.config.profiles) {
            renamed.insert(if name == old { new.to_string() } else { name }, value);
        }
        self.config.profiles = renamed;
        if self.config.current == old {
            self.config.current = new.into();
        }
        if self.profile == old {
            self.profile = new.into();
        }
        self.save_config()?;
        let _ = entry;
        Ok(())
    }

    pub fn login(&mut self, email: &str, profile: Option<&str>) -> Result<()> {
        let mut command = Command::new(&self.ipatool);
        command
            .args(["auth", "login", "-e", email])
            .envs(self.env_for(profile)?);
        let status = command.status().map_err(fail)?;
        if !status.success() {
            return Err(WmasError::Message(format!(
                "ipatool sign-in exited with status {status}"
            )));
        }
        Ok(())
    }

    pub fn forget(&mut self, profile: &str) -> Result<bool> {
        let storage = self.entry(Some(profile))?.storage.clone();
        let _ = self.ipatool(
            &["auth".into(), "revoke".into()],
            false,
            Some(profile),
            false,
        );
        let removed;
        if storage.is_empty() || self.config.profiles.len() == 1 {
            if let Some(entry) = self.config.profiles.get_mut(profile) {
                *entry = Profile {
                    storage,
                    name: None,
                    email: None,
                };
            }
            removed = false;
        } else {
            self.config.profiles.remove(profile);
            removed = true;
            if self.config.current == profile {
                self.config.current = self
                    .config
                    .profiles
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_else(default_profile);
            }
            if self.profile == profile {
                self.profile = self.config.current.clone();
            }
        }
        self.save_config()?;
        Ok(removed)
    }

    fn remember_app(&self, app: &Value) -> Result<()> {
        let app_id = app["id"]
            .as_i64()
            .ok_or_else(|| WmasError::Message("invalid app ID".into()))?;
        self.db
            .execute(
                "INSERT INTO apps (app_id,bundle_id,name,price,seen_at) VALUES (?,?,?,?,?)
             ON CONFLICT(app_id) DO UPDATE SET bundle_id=excluded.bundle_id,name=excluded.name,
             price=excluded.price,seen_at=excluded.seen_at",
                params![
                    app_id,
                    app["bundleID"].as_str().unwrap_or(""),
                    app["name"].as_str().unwrap_or(""),
                    app["price"].as_f64().unwrap_or(0.0),
                    now()
                ],
            )
            .map_err(fail)?;
        Ok(())
    }

    pub fn search(&mut self, term: &str, limit: usize) -> Result<Vec<Value>> {
        let args = vec![
            "search".into(),
            term.into(),
            "--platform".into(),
            self.platform.clone(),
            "--limit".into(),
            limit.to_string(),
        ];
        let data = self.ipatool(&args, true, None, false)?;
        let apps: Vec<Value> = data["apps"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|app| {
                app["platforms"]
                    .as_array()
                    .is_none_or(|p| p.iter().any(|v| v.as_str() == Some(&self.platform)))
            })
            .collect();
        for app in &apps {
            self.remember_app(app)?;
        }
        Ok(apps)
    }

    pub fn owned(&mut self, term: Option<&str>) -> Result<Vec<Value>> {
        let mut found = Vec::new();
        let mut page = 1;
        loop {
            let args = vec![
                "list-purchases".into(),
                "--platform".into(),
                self.platform.clone(),
                "-l".into(),
                "100".into(),
                "-p".into(),
                page.to_string(),
            ];
            let data = self.ipatool(&args, true, None, false)?;
            let apps = data["apps"].as_array().cloned().unwrap_or_default();
            for app in &apps {
                self.remember_app(app)?;
            }
            let total = data["totalCount"].as_u64().unwrap_or(0) as usize;
            found.extend(apps);
            if found.len() >= total || data["apps"].as_array().is_none_or(|a| a.is_empty()) {
                break;
            }
            page += 1;
        }
        if let Some(term) = term {
            let needle = term.to_lowercase();
            found.retain(|app| {
                format!(
                    "{} {}",
                    app["name"].as_str().unwrap_or(""),
                    app["bundleID"].as_str().unwrap_or("")
                )
                .to_lowercase()
                .contains(&needle)
            });
        }
        Ok(found)
    }

    pub fn app(&mut self, app_id: i64) -> Result<Value> {
        let cached: Option<(String, String, f64)> = self
            .db
            .query_row(
                "SELECT bundle_id,name,price FROM apps WHERE app_id=?",
                [app_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(fail)?;
        if let Some((bundle, name, price)) = cached {
            return Ok(json!({"id":app_id,"bundleID":bundle,"name":name,"price":price}));
        }
        let mut app =
            json!({"id":app_id,"bundleID":"","name":format!("app-{app_id}"),"price":null});
        let response = self
            .client
            .get("https://itunes.apple.com/lookup")
            .query(&[
                ("id", app_id.to_string()),
                ("entity", platform_entity(&self.platform).to_string()),
            ])
            .send();
        if let Ok(reply) = response
            && let Ok(data) = reply.json::<Value>()
            && let Some(first) = data["results"].as_array().and_then(|rows| rows.first())
        {
            app["bundleID"] = first["bundleId"].clone();
            app["name"] = first
                .get("trackName")
                .cloned()
                .unwrap_or(app["name"].clone());
            app["price"] = first.get("price").cloned().unwrap_or(Value::Null);
            self.remember_app(&app)?;
        }
        Ok(app)
    }

    pub fn version_ids(&mut self, app_id: i64, refresh: bool) -> Result<Vec<String>> {
        let cached: Option<(String, u64)> = self
            .db
            .query_row(
                "SELECT ids,fetched_at FROM version_lists_v2 WHERE app_id=? AND platform=?",
                params![app_id, self.platform],
                |row| Ok((row.get(0)?, row.get::<_, f64>(1)? as u64)),
            )
            .optional()
            .map_err(fail)?;
        if let Some((ids, fetched)) = cached
            && !refresh
            && now().saturating_sub(fetched) < VERSION_LIST_TTL
        {
            return serde_json::from_str(&ids).map_err(fail);
        }
        let args = vec![
            "list-versions".into(),
            "-i".into(),
            app_id.to_string(),
            "--platform".into(),
            self.platform.clone(),
        ];
        let data = self.ipatool(&args, true, None, false)?;
        let ids: Vec<String> = data["externalVersionIdentifiers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(value_string)
            .collect();
        if ids.is_empty() {
            return Err(WmasError::Message(
                "the Store returned no version list".into(),
            ));
        }
        self.db
            .execute(
                "INSERT OR REPLACE INTO version_lists_v2 VALUES (?,?,?,?)",
                params![
                    app_id,
                    self.platform,
                    serde_json::to_string(&ids).map_err(fail)?,
                    now()
                ],
            )
            .map_err(fail)?;
        Ok(ids)
    }

    fn cached(&self, app_id: i64) -> Result<HashMap<String, Value>> {
        let listed: Option<String> = self
            .db
            .query_row(
                "SELECT ids FROM version_lists_v2 WHERE app_id=? AND platform=?",
                params![app_id, self.platform],
                |row| row.get(0),
            )
            .optional()
            .map_err(fail)?;
        let wanted: Option<HashSet<String>> = listed
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(fail)?;
        let mut statement = self.db.prepare("SELECT ext_id,display_version,bundle_version,release_date,min_os,arch,package_size,error,probed_at FROM versions WHERE app_id=?").map_err(fail)?;
        let rows = statement
            .query_map([app_id], |row| {
                Ok(json!({
                    "app_id":app_id, "ext_id":row.get::<_,String>(0)?,
                    "display_version":row.get::<_,Option<String>>(1)?,
                    "bundle_version":row.get::<_,Option<String>>(2)?,
                    "release_date":row.get::<_,Option<String>>(3)?,
                    "min_os":row.get::<_,Option<String>>(4)?,
                    "arch":row.get::<_,Option<String>>(5)?,
                    "package_size":row.get::<_,Option<i64>>(6)?,
                    "error":row.get::<_,Option<String>>(7)?,
                    "probed_at":row.get::<_,f64>(8)?,
                }))
            })
            .map_err(fail)?;
        let mut values = HashMap::new();
        for item in rows {
            let row = item.map_err(fail)?;
            let id = row["ext_id"].as_str().unwrap_or_default().to_string();
            if wanted.as_ref().is_none_or(|set| set.contains(&id)) {
                values.insert(id, row);
            }
        }
        Ok(values)
    }

    pub fn probe(&mut self, app_id: i64, ext_id: &str, force: bool) -> Result<Value> {
        let row: Option<Value> = self.db.query_row(
            "SELECT app_id,ext_id,display_version,bundle_version,release_date,min_os,arch,package_size,error,probed_at FROM versions WHERE app_id=? AND ext_id=?",
            params![app_id, ext_id], |r| Ok(json!({
                "app_id":r.get::<_,i64>(0)?,"ext_id":r.get::<_,String>(1)?,
                "display_version":r.get::<_,Option<String>>(2)?,"bundle_version":r.get::<_,Option<String>>(3)?,
                "release_date":r.get::<_,Option<String>>(4)?,"min_os":r.get::<_,Option<String>>(5)?,
                "arch":r.get::<_,Option<String>>(6)?,"package_size":r.get::<_,Option<i64>>(7)?,
                "error":r.get::<_,Option<String>>(8)?,"probed_at":r.get::<_,f64>(9)?
            })),
        ).optional().map_err(fail)?;
        if let Some(mut row) = row {
            let failed = !row["error"].is_null();
            let old = row["probed_at"].as_f64().unwrap_or(0.0) as u64;
            if !force && (!failed || now().saturating_sub(old) < FAILED_PROBE_TTL) {
                row["from_cache"] = json!(true);
                return Ok(row);
            }
        }
        let mut record = json!({
            "app_id":app_id,"ext_id":ext_id,"display_version":null,"bundle_version":null,
            "release_date":null,"min_os":null,"arch":null,"package_size":null,"error":null,
            "probed_at":now()
        });
        let mut args = vec![
            "get-version-metadata".into(),
            "-i".into(),
            app_id.to_string(),
            "--platform".into(),
            self.platform.clone(),
            "--external-version-id".into(),
            ext_id.into(),
        ];
        if self.platform == "macos" {
            args.push("--probe-only".into());
        }
        match self.ipatool(&args, true, None, false) {
            Ok(data) => {
                record["display_version"] =
                    data.get("displayVersion").cloned().unwrap_or(Value::Null);
                record["bundle_version"] =
                    data.get("bundleVersion").cloned().unwrap_or(Value::Null);
                record["release_date"] = json!(
                    data["releaseDate"]
                        .as_str()
                        .unwrap_or("")
                        .chars()
                        .take(10)
                        .collect::<String>()
                );
                record["min_os"] = data
                    .get("minimumOS")
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or(json!(""));
                record["arch"] = data
                    .get("architectures")
                    .or_else(|| data.get("deviceFamilies"))
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or(json!(""));
                record["package_size"] = data.get("packageSize").cloned().unwrap_or(Value::Null);
            }
            Err(WmasError::Throttled(e)) => return Err(WmasError::Throttled(e)),
            Err(WmasError::NotSignedIn(e)) => return Err(WmasError::NotSignedIn(e)),
            Err(WmasError::LicenseRequired(e)) => return Err(WmasError::LicenseRequired(e)),
            Err(error) => record["error"] = json!(error.to_string()),
        }
        self.db
            .execute(
                "INSERT OR REPLACE INTO versions VALUES (?,?,?,?,?,?,?,?,?,?)",
                params![
                    app_id,
                    ext_id,
                    record["display_version"].as_str(),
                    record["bundle_version"].as_str(),
                    record["release_date"].as_str(),
                    record["min_os"].as_str(),
                    record["arch"].as_str(),
                    record["package_size"].as_i64(),
                    record["error"].as_str(),
                    now()
                ],
            )
            .map_err(fail)?;
        Ok(record)
    }

    fn usable(
        &mut self,
        app_id: i64,
        ids: &[String],
        index: isize,
        low: isize,
        high: isize,
        progress: Option<&dyn Fn(&Value)>,
    ) -> Result<Option<usize>> {
        for offset in [0isize, 1, -1, 2, -2, 3, -3] {
            let candidate = index + offset;
            if candidate <= low
                || candidate >= high
                || candidate < 0
                || candidate as usize >= ids.len()
            {
                continue;
            }
            let row = self.probe(app_id, &ids[candidate as usize], false)?;
            if let Some(cb) = progress {
                cb(&row);
            }
            if row["error"].is_null() {
                return Ok(Some(candidate as usize));
            }
        }
        Ok(None)
    }

    pub fn boundaries(
        &mut self,
        app_id: i64,
        progress: Option<&dyn Fn(&Value)>,
    ) -> Result<Vec<String>> {
        let ids = self.version_ids(app_id, false)?;
        let last = ids.len() as isize - 1;
        let top = self
            .usable(app_id, &ids, last, -1, ids.len() as isize, progress)?
            .ok_or_else(|| {
                WmasError::Message("none of the newest versions could be probed".into())
            })?;
        let bottom = if top > 0 {
            match self.usable(app_id, &ids, 0, -1, top as isize, progress)? {
                Some(i) => i,
                None => {
                    let (mut dead, mut alive) = (0usize, top);
                    while alive - dead > 1 {
                        let middle = (dead + alive) / 2;
                        let row = self.probe(app_id, &ids[middle], false)?;
                        if let Some(cb) = progress {
                            cb(&row);
                        }
                        if !row["error"].is_null() {
                            dead = middle;
                        } else {
                            alive = middle;
                        }
                    }
                    alive
                }
            }
        } else {
            top
        };
        fn split(
            engine: &mut Engine,
            app_id: i64,
            ids: &[String],
            low: usize,
            high: usize,
            progress: Option<&dyn Fn(&Value)>,
        ) -> Result<()> {
            if high - low <= 1 {
                return Ok(());
            }
            let known = engine.cached(app_id)?;
            if known[&ids[low]]["min_os"] == known[&ids[high]]["min_os"] {
                return Ok(());
            }
            if let Some(middle) = engine.usable(
                app_id,
                ids,
                ((low + high) / 2) as isize,
                low as isize,
                high as isize,
                progress,
            )? {
                split(engine, app_id, ids, low, middle, progress)?;
                split(engine, app_id, ids, middle, high, progress)?;
            }
            Ok(())
        }
        if bottom < top {
            split(self, app_id, &ids, bottom, top, progress)?;
        }
        let cached = self.cached(app_id)?.len();
        if ids.len().saturating_sub(cached) <= AUTO_FILL_LIMIT && ids.len() > cached {
            self.fill(app_id, progress, None)?;
        }
        Ok(ids)
    }

    pub fn fill(
        &mut self,
        app_id: i64,
        progress: Option<&dyn Fn(&Value)>,
        limit: Option<usize>,
    ) -> Result<Vec<String>> {
        let ids = self.version_ids(app_id, false)?;
        let known = self.cached(app_id)?;
        let mut todo = Vec::new();
        for id in ids.iter().rev() {
            match known.get(id) {
                None => todo.push(id.clone()),
                Some(row)
                    if !row["error"].is_null()
                        && now()
                            .saturating_sub(row["probed_at"].as_f64().unwrap_or(0.0) as u64)
                            >= FAILED_PROBE_TTL =>
                {
                    todo.push(id.clone())
                }
                _ => {}
            }
        }
        for id in todo.into_iter().take(limit.unwrap_or(usize::MAX)) {
            let row = self.probe(app_id, &id, false)?;
            if let Some(cb) = progress {
                cb(&row);
            }
        }
        Ok(ids)
    }

    pub fn table(&mut self, app_id: i64) -> Result<Vec<Value>> {
        let ids = self.version_ids(app_id, false)?;
        let known = self.cached(app_id)?;
        let mut rows = Vec::new();
        let mut below: Option<Value> = None;
        for id in &ids {
            match known.get(id) {
                Some(row) if row["error"].is_null() => {
                    below = Some(row["min_os"].clone());
                    let mut row = row.clone();
                    row["state"] = json!("probed");
                    rows.push(row);
                }
                Some(row) => rows.push(
                    json!({"ext_id":id,"state":"failed","error":row["error"],"_below":below}),
                ),
                None => {
                    rows.push(json!({"ext_id":id,"state":"unprobed","error":null,"_below":below}))
                }
            }
        }
        let mut above: Option<Value> = None;
        for row in rows.iter_mut().rev() {
            if row["state"] == "probed" {
                above = Some(row["min_os"].clone());
            } else {
                let lower = row.get("_below").cloned().filter(|value| !value.is_null());
                row.as_object_mut().unwrap().remove("_below");
                row["min_os_inferred"] = match lower {
                    Some(value) if Some(value.clone()) == above => value,
                    _ => Value::Null,
                };
            }
        }
        rows.reverse();
        Ok(rows)
    }

    pub fn newest_for(
        &mut self,
        app_id: i64,
        target: &str,
        progress: Option<&dyn Fn(&Value)>,
    ) -> Result<Option<Value>> {
        let ids = self.version_ids(app_id, false)?;
        let wanted = version_key(target);
        fn fits(
            engine: &mut Engine,
            app_id: i64,
            ids: &[String],
            i: usize,
            progress: Option<&dyn Fn(&Value)>,
            target: &[i64],
        ) -> Result<Option<bool>> {
            let row = engine.probe(app_id, &ids[i], false)?;
            if let Some(cb) = progress {
                cb(&row);
            }
            if !row["error"].is_null() {
                return Ok(None);
            }
            Ok(Some(
                version_key(row["min_os"].as_str().unwrap_or("")).as_slice() <= target,
            ))
        }
        let mut high = ids.len() - 1;
        while fits(self, app_id, &ids, high, progress, &wanted)?.is_none() {
            if high == 0 {
                return Ok(None);
            }
            high -= 1;
        }
        if fits(self, app_id, &ids, high, progress, &wanted)? == Some(true) {
            return Ok(Some(self.probe(app_id, &ids[high], false)?));
        }
        let mut low = 0;
        while low < high && fits(self, app_id, &ids, low, progress, &wanted)?.is_none() {
            low += 1;
        }
        if low >= high || fits(self, app_id, &ids, low, progress, &wanted)? != Some(true) {
            return Ok(None);
        }
        while high - low > 1 {
            let mut middle = (low + high) / 2;
            let mut verdict = fits(self, app_id, &ids, middle, progress, &wanted)?;
            let mut step = 1;
            while verdict.is_none() && middle + step < high {
                middle += step;
                verdict = fits(self, app_id, &ids, middle, progress, &wanted)?;
                step += 1;
            }
            match verdict {
                Some(true) => low = middle,
                Some(false) => high = middle,
                None => break,
            }
        }
        Ok(Some(self.probe(app_id, &ids[low], false)?))
    }

    pub fn history(&mut self, app_id: i64, refresh: bool) -> Result<Vec<Value>> {
        let cached: Option<(String, u64)> = self
            .db
            .query_row(
                "SELECT entries,fetched_at FROM histories_v2 WHERE app_id=? AND platform=?",
                params![app_id, self.platform],
                |r| Ok((r.get(0)?, r.get::<_, f64>(1)? as u64)),
            )
            .optional()
            .map_err(fail)?;
        if let Some((entries, fetched)) = cached
            && !refresh
            && now().saturating_sub(fetched) < HISTORY_TTL
        {
            return serde_json::from_str(&entries).map_err(fail);
        }
        let version_re = Regex::new(r#"<span[^>]*>\s*([0-9][0-9A-Za-z.\-]*)\s*</span>\s*<time datetime="(\d{4}-\d{2}-\d{2})""#).expect("static regex");
        let mut entries = Vec::new();
        for country in HISTORY_COUNTRIES {
            let url = format!(
                "https://apps.apple.com/{country}/app/id{app_id}?platform={}",
                platform_page(&self.platform)
            );
            if let Ok(response) = self.client.get(url).header("User-Agent", BROWSER_UA).send()
                && let Ok(page) = response.text()
            {
                let mut seen = HashSet::new();
                for captures in version_re.captures_iter(&page) {
                    let version = captures[1].to_string();
                    if seen.insert(version.clone()) {
                        entries.push(json!({"version":version,"date":&captures[2]}));
                    }
                }
            }
            if !entries.is_empty() {
                break;
            }
        }
        entries.sort_by(|a, b| {
            version_key(b["version"].as_str().unwrap_or(""))
                .cmp(&version_key(a["version"].as_str().unwrap_or("")))
        });
        if !entries.is_empty() {
            self.db
                .execute(
                    "INSERT OR REPLACE INTO histories_v2 VALUES (?,?,?,?)",
                    params![
                        app_id,
                        self.platform,
                        serde_json::to_string(&entries).map_err(fail)?,
                        now()
                    ],
                )
                .map_err(fail)?;
        }
        Ok(entries)
    }

    pub fn unoffered(&mut self, app_id: i64) -> Result<Vec<Value>> {
        let ids = self.version_ids(app_id, false)?;
        let probed: Vec<Value> = self
            .cached(app_id)?
            .into_values()
            .filter(|row| row["error"].is_null())
            .collect();
        if probed.is_empty() {
            return Ok(Vec::new());
        }
        let offered: HashSet<Vec<i64>> = probed
            .iter()
            .map(|r| version_key(r["display_version"].as_str().unwrap_or("")))
            .collect();
        let oldest = offered.iter().min().cloned().unwrap_or_default();
        let complete = probed.len() == ids.len();
        Ok(self
            .history(app_id, false)?
            .into_iter()
            .filter(|entry| {
                let key = version_key(entry["version"].as_str().unwrap_or(""));
                !offered.contains(&key) && (key < oldest || complete)
            })
            .collect())
    }

    pub fn find_version(
        &mut self,
        app_id: i64,
        text: &str,
        progress: Option<&dyn Fn(&Value)>,
    ) -> Result<Option<Value>> {
        let ids = self.version_ids(app_id, false)?;
        let text = text.trim();
        if ids.iter().any(|id| id == text) {
            return Ok(Some(self.probe(app_id, text, false)?));
        }
        let wanted = version_key(text);
        for row in self.cached(app_id)?.values() {
            if row["error"].is_null()
                && version_key(row["display_version"].as_str().unwrap_or("")) == wanted
            {
                return Ok(Some(row.clone()));
            }
        }
        let (mut low, mut high) = (0isize, ids.len() as isize - 1);
        while low <= high {
            let middle = (low + high) / 2;
            let Some(index) = self.usable(app_id, &ids, middle, low - 1, high + 1, progress)?
            else {
                break;
            };
            let row = self.probe(app_id, &ids[index], false)?;
            let version = version_key(row["display_version"].as_str().unwrap_or(""));
            if version == wanted {
                return Ok(Some(row));
            }
            if version < wanted {
                low = index as isize + 1;
            } else {
                high = index as isize - 1;
            }
        }
        Ok(None)
    }

    pub fn purchase(&mut self, app_id: i64) -> Result<Value> {
        self.ipatool(
            &[
                "purchase".into(),
                "-i".into(),
                app_id.to_string(),
                "--platform".into(),
                self.platform.clone(),
            ],
            true,
            None,
            false,
        )
    }

    pub fn download(
        &mut self,
        app_id: i64,
        ext_id: &str,
        directory: Option<&str>,
        show_progress: bool,
    ) -> Result<Value> {
        let app = self.app(app_id)?;
        let row = self.probe(app_id, ext_id, false)?;
        if !row["error"].is_null() {
            return Err(WmasError::Message(format!(
                "version unavailable: {}",
                row["error"]
            )));
        }
        let folder = directory.map(PathBuf::from).unwrap_or_else(|| {
            Path::new(ROOT)
                .join("artifacts")
                .join(safe_name(app["name"].as_str().unwrap_or("app")).to_lowercase())
        });
        fs::create_dir_all(&folder).map_err(fail)?;
        let file_name = format!(
            "{}-{}{}",
            safe_name(app["name"].as_str().unwrap_or("app")),
            safe_name(row["display_version"].as_str().unwrap_or("unknown")),
            platform_extension(&self.platform)
        );
        let target = folder.join(file_name);
        let args = vec![
            "download".into(),
            "-i".into(),
            app_id.to_string(),
            "--platform".into(),
            self.platform.clone(),
            "--external-version-id".into(),
            ext_id.into(),
            "-o".into(),
            target.display().to_string(),
        ];
        self.ipatool(&args, true, None, show_progress)?;
        if !target.exists() {
            return Err(WmasError::Message(format!(
                "ipatool reported success but the file is missing: {}",
                target.display()
            )));
        }
        let mut file = fs::File::open(&target).map_err(fail)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 1024 * 1024];
        loop {
            let count = file.read(&mut buffer).map_err(fail)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        let digest = format!("{:x}", hasher.finalize());
        let (status, verified) = if self.platform == "macos" {
            let check = Command::new("pkgutil")
                .arg("--check-signature")
                .arg(&target)
                .output()
                .map_err(fail)?;
            let stdout = String::from_utf8_lossy(&check.stdout);
            let status = stdout
                .lines()
                .find_map(|line| {
                    line.split_once("Status:")
                        .map(|(_, v)| v.trim().to_string())
                })
                .unwrap_or_else(|| "signature status unknown".into());
            let verified = status.contains("signed by Apple");
            (status, verified)
        } else {
            let result = (|| -> std::result::Result<String, String> {
                let file = fs::File::open(&target).map_err(|e| e.to_string())?;
                let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
                let name = (0..archive.len())
                    .find_map(|i| {
                        let entry = archive.by_index(i).ok()?;
                        let name = entry.name().to_string();
                        Regex::new(r"^Payload/[^/]+\.app/Info\.plist$")
                            .ok()?
                            .is_match(&name)
                            .then_some(name)
                    })
                    .ok_or_else(|| "Info.plist not found in IPA".to_string())?;
                let mut entry = archive.by_name(&name).map_err(|e| e.to_string())?;
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                let plist = plist::Value::from_reader(std::io::Cursor::new(bytes))
                    .map_err(|e| e.to_string())?;
                plist
                    .as_dictionary()
                    .and_then(|d| d.get("CFBundleShortVersionString"))
                    .and_then(plist::Value::as_string)
                    .map(str::to_string)
                    .ok_or_else(|| "CFBundleShortVersionString missing".into())
            })();
            match result {
                Ok(found) => {
                    let verified = version_key(&found)
                        == version_key(row["display_version"].as_str().unwrap_or(""));
                    let suffix = if verified {
                        ""
                    } else {
                        " — NOT the requested one"
                    };
                    (format!("IPA contains version {found}{suffix}"), verified)
                }
                Err(error) => (format!("IPA could not be read: {error}"), false),
            }
        };
        let size = fs::metadata(&target).map_err(fail)?.len();
        let result = json!({"path":target.display().to_string(),"sha256":digest,"signature":status,
            "verified":verified,"signed_by_apple":verified && self.platform == "macos","size":size,
            "version":row["display_version"],"min_os":row["min_os"],"platform":self.platform});
        self.db
            .execute(
                "INSERT INTO downloads VALUES (?,?,?,?,?,?)",
                params![
                    app_id,
                    ext_id,
                    target.display().to_string(),
                    digest,
                    result["signature"].as_str(),
                    now()
                ],
            )
            .map_err(fail)?;
        let sums_path = folder.join("SHA256SUMS");
        let mut sums = BTreeMap::new();
        if sums_path.exists()
            && let Ok(text) = fs::read_to_string(&sums_path)
        {
            for line in text.lines() {
                if let Some((hash, name)) = line.split_once(char::is_whitespace) {
                    let name = name.trim();
                    if !name.is_empty() {
                        sums.insert(name.to_string(), hash.to_string());
                    }
                }
            }
        }
        sums.insert(
            target
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            digest,
        );
        let mut out = fs::File::create(sums_path).map_err(fail)?;
        for (name, hash) in sums {
            writeln!(out, "{hash}  {name}").map_err(fail)?;
        }
        Ok(result)
    }
}

pub fn os_label(os: &str, min_os: &str) -> String {
    if min_os.is_empty() {
        format!("min. {os} not stated")
    } else {
        format!("{os} {min_os}+")
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_platform, parse_app_id, version_key};

    #[test]
    fn dotted_versions_ignore_trailing_zero_components() {
        assert_eq!(version_key("11.0"), version_key("11"));
        assert!(version_key("11.0.1") > version_key("11"));
        assert!(version_key("unknown") < version_key("1"));
    }

    #[test]
    fn parses_numeric_and_store_url_app_ids() {
        assert_eq!(parse_app_id("1476245357"), Some(1_476_245_357));
        assert_eq!(parse_app_id("id1476245357"), Some(1_476_245_357));
        assert_eq!(
            parse_app_id("https://apps.apple.com/us/app/example/id1476245357"),
            Some(1_476_245_357)
        );
        assert_eq!(parse_app_id("not-an-app"), None);
    }

    #[test]
    fn normalizes_platform_aliases_and_rejects_unknown_values() {
        assert_eq!(normalize_platform(Some("mac")).unwrap(), "macos");
        assert_eq!(normalize_platform(Some("ios")).unwrap(), "iphone");
        assert_eq!(normalize_platform(Some("ipados")).unwrap(), "ipad");
        assert!(normalize_platform(Some("watch")).is_err());
    }
}
