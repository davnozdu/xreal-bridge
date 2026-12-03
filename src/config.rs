//! Persistent runtime configuration stored in `<DATA_DIR>/config.json`.
//! Environment variables provide initial defaults; changes made in the Web Admin UI
//! take effect immediately without restarting the container.

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Optional password prefix for glasses URLs: `/p/<password>/...`
    pub password: String,
    /// Optional password protecting `/admin` Web UI
    pub admin_password: String,
    /// Official Torsher container URL (e.g. `http://torsher:8080`)
    pub torsher_url: String,
    /// Torsher owner username (for automatic sign-in)
    pub torsher_user: String,
    /// Torsher owner password (for automatic sign-in)
    pub torsher_password: String,
    /// Catalog language in TMDB format (e.g. `ru-RU`, `en-US`)
    pub torsher_lang: String,
    /// Optional Prowlarr URL for quick links / indexer setup (e.g. `http://prowlarr:9696`)
    pub prowlarr_url: String,
    /// Optional official Plex Media Server URL (e.g. `http://192.168.0.205:32400`)
    pub plex_url: String,
    /// Optional Plex token appended automatically when proxying `/plex/...`
    pub plex_token: String,
    /// Glasses IP address (auto-filled by UDP 8766 beacon or manual)
    pub glasses_ip: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            password: String::new(),
            admin_password: String::new(),
            torsher_url: String::new(),
            torsher_user: String::new(),
            torsher_password: String::new(),
            torsher_lang: "ru-RU".to_string(),
            prowlarr_url: String::new(),
            plex_url: String::new(),
            plex_token: String::new(),
            glasses_ip: String::new(),
        }
    }
}

impl Config {
    fn from_env() -> Self {
        let env = |k: &str| std::env::var(k).unwrap_or_default().trim().to_string();
        let lang = env("TORSHER_LANG");
        Self {
            password: env("PASSWORD"),
            admin_password: env("ADMIN_PASSWORD"),
            torsher_url: env("TORSHER_URL").trim_end_matches('/').to_string(),
            torsher_user: env("TORSHER_USER"),
            torsher_password: std::env::var("TORSHER_PASSWORD").unwrap_or_default(),
            torsher_lang: if lang.is_empty() { "ru-RU".to_string() } else { lang },
            prowlarr_url: env("PROWLARR_URL").trim_end_matches('/').to_string(),
            plex_url: env("PLEX_URL").trim_end_matches('/').to_string(),
            plex_token: env("PLEX_TOKEN"),
            glasses_ip: env("GLASSES_IP"),
        }
    }

    pub fn normalize(&mut self) {
        self.password = self.password.trim().to_string();
        self.admin_password = self.admin_password.trim().to_string();
        self.torsher_url = self.torsher_url.trim().trim_end_matches('/').to_string();
        self.torsher_user = self.torsher_user.trim().to_string();
        self.torsher_lang = if self.torsher_lang.trim().is_empty() {
            "ru-RU".to_string()
        } else {
            self.torsher_lang.trim().to_string()
        };
        self.prowlarr_url = self.prowlarr_url.trim().trim_end_matches('/').to_string();
        self.plex_url = self.plex_url.trim().trim_end_matches('/').to_string();
        self.plex_token = self.plex_token.trim().to_string();
        self.glasses_ip = self.glasses_ip.trim().to_string();
    }
}

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static CFG: OnceLock<RwLock<Config>> = OnceLock::new();

pub fn data_dir() -> &'static PathBuf {
    DATA_DIR.get_or_init(|| {
        let p = std::env::var("DATA_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/data"));
        let _ = std::fs::create_dir_all(&p);
        p
    })
}

fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn init() {
    let mut cfg = Config::from_env();
    if let Ok(raw) = std::fs::read_to_string(config_path()) {
        if let Ok(saved) = serde_json::from_str::<Config>(&raw) {
            cfg = saved;
        }
    }
    cfg.normalize();
    let _ = CFG.set(RwLock::new(cfg));
}

pub fn get() -> Config {
    CFG.get_or_init(|| RwLock::new(Config::from_env()))
        .read()
        .clone()
}

pub fn update(mut cfg: Config) -> Result<(), String> {
    cfg.normalize();
    let json = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    let path = config_path();
    let tmp = data_dir().join("config.json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("write config: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("save config: {e}"))?;
    *CFG.get_or_init(|| RwLock::new(Config::default())).write() = cfg;
    Ok(())
}
