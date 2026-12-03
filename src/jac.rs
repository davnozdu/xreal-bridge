//! Built-in JacCollector-style public JacRed server finder & Torznab/Jackett aggregator.
//!
//! Fetches the community server list from `Steklorez/JacCollector` (`sources.json`),
//! probes which public JacRed servers are alive and fast, and exposes a local Torznab XML
//! endpoint (`/torznab`) that Torsher can use directly as an indexer without Prowlarr.

use crate::{config, enc, esc, header, query};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tiny_http::{Request, Response, StatusCode};

const COMMUNITY_SOURCES_URL: &str =
    "https://raw.githubusercontent.com/Steklorez/JacCollector/main/sources.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JacSource {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub alive: Option<bool>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub last_count: Option<usize>,
    #[serde(default)]
    pub last_error: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_sources() -> Vec<JacSource> {
    [
        ("jac.black", "https://jac.black", "ru,uk,en"),
        ("jr.maxvol.pro", "https://jr.maxvol.pro", "ru"),
        ("jacred.su", "https://jacred.su", "ru"),
        ("jac.red", "https://jac.red", "ru"),
        ("lampa.app", "https://lampa.app", "ru"),
        ("jacred.freebie.tom.ru", "https://jacred.freebie.tom.ru", "ru"),
        ("jac-red.ru", "https://jac-red.ru", "ru,en"),
    ]
    .into_iter()
    .map(|(name, url, lang)| JacSource {
        name: name.into(),
        url: url.into(),
        lang: lang.into(),
        api_key: String::new(),
        enabled: true,
        alive: None,
        latency_ms: None,
        last_count: None,
        last_error: None,
    })
    .collect()
}

struct CacheEntry {
    at: Instant,
    items: Vec<Value>,
}

static SOURCES: OnceLock<Mutex<Vec<JacSource>>> = OnceLock::new();
static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();

fn sources_lock() -> &'static Mutex<Vec<JacSource>> {
    SOURCES.get_or_init(|| Mutex::new(default_sources()))
}

fn cache_lock() -> &'static Mutex<HashMap<String, CacheEntry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn sources_file() -> PathBuf {
    config::data_dir().join("jac_sources.json")
}

fn save_sources(list: &[JacSource]) {
    if let Ok(s) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(sources_file(), s);
    }
}

fn agent(timeout_secs: u64) -> ureq::Agent {
    let cfg = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .build();
    ureq::Agent::new_with_config(cfg)
}

pub fn init() {
    if let Ok(raw) = std::fs::read_to_string(sources_file()) {
        if let Ok(list) = serde_json::from_str::<Vec<JacSource>>(&raw) {
            if !list.is_empty() {
                *sources_lock().lock() = list;
            }
        }
    }
    eprintln!(
        "xreal-bridge/jac: initialized with {} public JacRed sources",
        sources_lock().lock().len()
    );

    // Background auto-maintenance: refresh community list + probe health on startup and every 6h
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        loop {
            let _ = refresh_community_list();
            let _ = probe_all();
            std::thread::sleep(Duration::from_secs(6 * 3600));
        }
    });
}

pub fn list_json() -> Value {
    let list = sources_lock().lock().clone();
    let alive = list.iter().filter(|s| s.enabled && s.alive == Some(true)).count();
    json!({
        "sources": list,
        "aliveCount": alive,
        "totalCount": list.len(),
        "torznabUrl": "http://xreal-bridge:27300/torznab",
    })
}

/// Downloads latest community `sources.json` from Steklorez/JacCollector and merges new servers.
pub fn refresh_community_list() -> Result<Value, String> {
    let mut resp = agent(12)
        .get(COMMUNITY_SOURCES_URL)
        .header("User-Agent", "Mozilla/5.0 xreal-bridge/1.0")
        .call()
        .map_err(|e| format!("Не удалось загрузить список серверов: {e}"))?;
    if resp.status().as_u16() != 200 {
        return Err(format!("GitHub HTTP {}", resp.status().as_u16()));
    }
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&text).map_err(|e| format!("JSON: {e}"))?;
    let removed: HashSet<String> = val["removed"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim_end_matches('/').to_lowercase()))
                .collect()
        })
        .unwrap_or_default();

    let mut list = sources_lock().lock();
    list.retain(|s| !removed.contains(&s.url.trim_end_matches('/').to_lowercase()));

    if let Some(arr) = val["sources"].as_array() {
        for item in arr {
            let Some(url) = item["url"].as_str() else {
                continue;
            };
            let norm = url.trim().trim_end_matches('/').to_string();
            let exists = list
                .iter()
                .any(|s| s.url.trim_end_matches('/').eq_ignore_ascii_case(&norm));
            if !exists {
                list.push(JacSource {
                    name: item["name"].as_str().unwrap_or(&norm).to_string(),
                    url: norm,
                    lang: item["lang"].as_str().unwrap_or("ru").to_string(),
                    api_key: String::new(),
                    enabled: true,
                    alive: None,
                    latency_ms: None,
                    last_count: None,
                    last_error: None,
                });
            }
        }
    }
    save_sources(&list);
    drop(list);
    Ok(list_json())
}

fn query_one_source(src: &JacSource, query_text: &str, timeout_secs: u64) -> Result<Vec<Value>, String> {
    let base = src.url.trim_end_matches('/');
    let mut url = format!(
        "{base}/api/v2.0/indexers/all/results?Query={}",
        enc(query_text)
    );
    if !src.api_key.is_empty() {
        url.push_str(&format!("&apikey={}", enc(&src.api_key)));
    }
    let mut resp = agent(timeout_secs)
        .get(&url)
        .header("User-Agent", "Mozilla/5.0 (Linux; Android) JacCollector/1.0")
        .header("Accept", "application/json")
        .call()
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&text).map_err(|_| "not JSON".to_string())?;
    Ok(val["Results"].as_array().cloned().unwrap_or_default())
}

/// Probes all configured public JacRed servers in parallel and updates alive/latency status.
pub fn probe_all() -> Value {
    let snapshot = sources_lock().lock().clone();
    let results: Arc<Mutex<Vec<(String, bool, u64, usize, Option<String>)>>> =
        Arc::new(Mutex::new(Vec::new()));

    let mut handles = Vec::new();
    for src in snapshot {
        let out = results.clone();
        handles.push(std::thread::spawn(move || {
            let t0 = Instant::now();
            match query_one_source(&src, "matrix", 7) {
                Ok(items) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    let ok = !items.is_empty();
                    out.lock().push((
                        src.url.clone(),
                        ok,
                        ms,
                        items.len(),
                        if ok { None } else { Some("0 результатов".into()) },
                    ));
                }
                Err(e) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    out.lock().push((src.url.clone(), false, ms, 0, Some(e)));
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }

    let res = results.lock();
    let mut list = sources_lock().lock();
    for (url, ok, ms, cnt, err) in res.iter() {
        if let Some(s) = list.iter_mut().find(|x| &x.url == url) {
            s.alive = Some(*ok);
            s.latency_ms = Some(*ms);
            s.last_count = Some(*cnt);
            s.last_error = err.clone();
        }
    }
    // Sort alive & fastest first
    list.sort_by_key(|s| {
        (
            if s.alive == Some(true) { 0 } else { 1 },
            s.latency_ms.unwrap_or(99_999),
        )
    });
    save_sources(&list);
    drop(list);
    list_json()
}

pub fn add_custom_source(name: &str, url: &str, api_key: &str) -> Result<Value, String> {
    let norm = url.trim().trim_end_matches('/').to_string();
    if !norm.starts_with("http://") && !norm.starts_with("https://") {
        return Err("URL должен начинаться с http:// или https://".into());
    }
    let mut list = sources_lock().lock();
    if let Some(existing) = list
        .iter_mut()
        .find(|s| s.url.eq_ignore_ascii_case(&norm))
    {
        existing.name = name.to_string();
        existing.api_key = api_key.to_string();
        existing.enabled = true;
    } else {
        list.push(JacSource {
            name: name.to_string(),
            url: norm,
            lang: "ru".into(),
            api_key: api_key.to_string(),
            enabled: true,
            alive: None,
            latency_ms: None,
            last_count: None,
            last_error: None,
        });
    }
    save_sources(&list);
    drop(list);
    Ok(list_json())
}

pub fn toggle_source(url: &str, enabled: bool) -> Value {
    let mut list = sources_lock().lock();
    if let Some(s) = list.iter_mut().find(|x| x.url == url) {
        s.enabled = enabled;
    }
    save_sources(&list);
    drop(list);
    list_json()
}

fn dedup_key(item: &Value) -> String {
    if let Some(h) = item["InfoHash"].as_str().filter(|s| !s.is_empty()) {
        return h.to_lowercase();
    }
    if let Some(m) = item["MagnetUri"].as_str() {
        if let Some(idx) = m.to_lowercase().find("btih:") {
            let rest = &m[idx + 5..];
            let hash = rest.split('&').next().unwrap_or("");
            if hash.len() >= 32 {
                return hash.to_lowercase();
            }
        }
    }
    let title = item["Title"].as_str().unwrap_or("").to_lowercase();
    let size = item["Size"].as_i64().unwrap_or(0);
    format!("{title}|{size}")
}

/// Searches all active public JacRed servers in parallel, merges and deduplicates results.
pub fn aggregate_search(query_text: &str) -> Vec<Value> {
    let q_trim = query_text.trim();
    if q_trim.is_empty() {
        return Vec::new();
    }
    let key = q_trim.to_lowercase();
    {
        let c = cache_lock().lock();
        if let Some(hit) = c.get(&key) {
            if hit.at.elapsed() < Duration::from_secs(600) {
                return hit.items.clone();
            }
        }
    }

    let snapshot = {
        let list = sources_lock().lock();
        let alive: Vec<JacSource> = list
            .iter()
            .filter(|s| s.enabled && s.alive != Some(false))
            .cloned()
            .collect();
        if alive.is_empty() {
            list.iter().filter(|s| s.enabled).cloned().collect()
        } else {
            alive
        }
    };

    let merged: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut handles = Vec::new();
    for src in snapshot {
        let m = merged.clone();
        let q = q_trim.to_string();
        handles.push(std::thread::spawn(move || {
            if let Ok(items) = query_one_source(&src, &q, 6) {
                let mut map = m.lock();
                for it in items {
                    let dk = dedup_key(&it);
                    let seeds = it["Seeders"].as_i64().unwrap_or(0);
                    match map.get(&dk) {
                        Some(prev) if prev["Seeders"].as_i64().unwrap_or(0) >= seeds => {}
                        _ => {
                            map.insert(dk, it);
                        }
                    }
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }

    let mut out: Vec<Value> = merged.lock().values().cloned().collect();
    out.sort_by(|a, b| {
        b["Seeders"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["Seeders"].as_i64().unwrap_or(0))
    });
    out.truncate(300);

    {
        let mut c = cache_lock().lock();
        if c.len() > 200 {
            c.retain(|_, v| v.at.elapsed() < Duration::from_secs(600));
        }
        c.insert(
            key,
            CacheEntry {
                at: Instant::now(),
                items: out.clone(),
            },
        );
    }
    out
}

fn torznab_caps_xml() -> String {
    concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<caps>\n",
        "  <server title=\"XREAL JacCollector\"/>\n",
        "  <limits default=\"1000\" max=\"1000\"/>\n",
        "  <searching>\n",
        "    <search available=\"yes\" supportedParams=\"q\"/>\n",
        "    <tv-search available=\"yes\" supportedParams=\"q,season,ep\"/>\n",
        "    <movie-search available=\"yes\" supportedParams=\"q\"/>\n",
        "  </searching>\n",
        "  <categories>\n",
        "    <category id=\"2000\" name=\"Movies\"/>\n",
        "    <category id=\"5000\" name=\"TV\"/>\n",
        "  </categories>\n",
        "</caps>\n"
    )
    .to_string()
}

fn torznab_results_xml(items: &[Value]) -> String {
    let mut out = String::with_capacity(items.len() * 320 + 256);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\n<channel>\n<title>XREAL JacCollector</title>\n");
    for it in items {
        let title = it["Title"].as_str().unwrap_or("");
        let magnet = it["MagnetUri"].as_str().unwrap_or("");
        let link = it["Link"].as_str().unwrap_or(magnet);
        let dl = if !magnet.is_empty() { magnet } else { link };
        if title.is_empty() || dl.is_empty() {
            continue;
        }
        let size = it["Size"].as_i64().unwrap_or(0);
        let seeds = it["Seeders"].as_i64().unwrap_or(0);
        let peers = it["Peers"].as_i64().unwrap_or(seeds);
        let guid = it["InfoHash"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(dl);
        let pub_date = it["PublishDate"].as_str().unwrap_or("");
        let tracker = it["Tracker"].as_str().unwrap_or("JacRed");
        out.push_str(&format!(
            "<item>\n  <title>{}</title>\n  <guid>{}</guid>\n  <link>{}</link>\n  <size>{size}</size>\n  <enclosure url=\"{}\" length=\"{size}\" type=\"application/x-bittorrent\"/>\n",
            esc(title),
            esc(guid),
            esc(dl),
            esc(dl)
        ));
        if !pub_date.is_empty() {
            out.push_str(&format!("  <pubDate>{}</pubDate>\n", esc(pub_date)));
        }
        out.push_str(&format!(
            "  <torznab:attr name=\"seeders\" value=\"{seeds}\"/>\n  <torznab:attr name=\"peers\" value=\"{peers}\"/>\n  <torznab:attr name=\"tracker\" value=\"{}\"/>\n",
            esc(tracker)
        ));
        if let Some(h) = it["InfoHash"].as_str().filter(|s| !s.is_empty()) {
            out.push_str(&format!(
                "  <torznab:attr name=\"infohash\" value=\"{}\"/>\n",
                esc(h)
            ));
        }
        if !magnet.is_empty() {
            out.push_str(&format!(
                "  <torznab:attr name=\"magneturl\" value=\"{}\"/>\n",
                esc(magnet)
            ));
        }
        out.push_str("</item>\n");
    }
    out.push_str("</channel>\n</rss>\n");
    out
}

/// Handles `/torznab` and `/jac/...` requests (Torznab XML for Torsher + Jackett JSON).
pub fn handle(req: Request, url: &str) {
    let path = url.split('?').next().unwrap_or("");
    let q = query(url);

    // Torznab XML endpoint: /torznab, /torznab/api, /jac/api/v2.0/indexers/.../torznab/api
    if path.starts_with("/torznab") || path.contains("/torznab") {
        let t = q.get("t").map(|s| s.as_str()).unwrap_or("caps");
        let xml_body = if t == "caps" {
            torznab_caps_xml()
        } else {
            let base_q = q.get("q").cloned().unwrap_or_default();
            let full_q = match q.get("season") {
                Some(s) if !s.is_empty() && !base_q.is_empty() => format!("{base_q} s{s}"),
                _ => base_q,
            };
            let items = if full_q.trim().is_empty() {
                // Torsher test query often sends t=search without q
                aggregate_search("matrix")
            } else {
                aggregate_search(&full_q)
            };
            torznab_results_xml(&items)
        };
        let _ = req.respond(
            Response::from_data(xml_body.into_bytes())
                .with_header(header("Content-Type", "application/xml; charset=utf-8")),
        );
        return;
    }

    // Jackett JSON endpoint: /jac/api/v2.0/indexers/all/results?Query=...
    if path.contains("/results") {
        let qs = q
            .get("Query")
            .or_else(|| q.get("query"))
            .or_else(|| q.get("q"))
            .cloned()
            .unwrap_or_default();
        let items = aggregate_search(&qs);
        let body = serde_json::to_vec(&json!({ "Results": items })).unwrap_or_default();
        let _ = req.respond(
            Response::from_data(body)
                .with_header(header("Content-Type", "application/json; charset=utf-8")),
        );
        return;
    }

    let _ = req.respond(Response::empty(StatusCode(404)));
}
