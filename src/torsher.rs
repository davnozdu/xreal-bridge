//! Torsher bridge: translates the official Torsher REST API (ghcr.io/torsher-app/torsher)
//! into the Plex-compatible XML + HLS protocol that `xreal_plex` already speaks.
//!
//! Official Torsher stays untouched and updates normally; this module acts purely as an
//! external TV-like client over HTTP.

use crate::{config, enc, error, esc, header, prefix, query, xml};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tiny_http::{Request, Response, StatusCode};

// ------------------------------------------------------------------ config

pub fn base_url() -> String {
    config::get().torsher_url
}

pub fn enabled() -> bool {
    !base_url().is_empty()
}

fn lang() -> String {
    config::get().torsher_lang
}

fn short_lang() -> String {
    lang().split('-').next().unwrap_or("ru").to_string()
}

fn creds() -> Option<(String, String)> {
    let c = config::get();
    if c.torsher_user.trim().is_empty() || c.torsher_password.is_empty() {
        return None;
    }
    Some((c.torsher_user, c.torsher_password))
}

fn agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| {
        let cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .build();
        ureq::Agent::new_with_config(cfg)
    })
}

// ------------------------------------------------------------------ auth & cookies

#[derive(Default)]
struct AuthState {
    cookies: HashMap<String, String>,
    pairing_secret: Option<String>,
    loaded: bool,
}

static AUTH: OnceLock<Mutex<AuthState>> = OnceLock::new();

fn auth_state() -> &'static Mutex<AuthState> {
    AUTH.get_or_init(|| Mutex::new(AuthState::default()))
}

fn cookie_file() -> PathBuf {
    config::data_dir().join("torsher_cookies.json")
}

fn load_saved_cookies(st: &mut AuthState) {
    if st.loaded {
        return;
    }
    st.loaded = true;
    if let Ok(raw) = std::fs::read_to_string(cookie_file()) {
        if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&raw) {
            st.cookies = map;
        }
    }
}

fn save_cookies(cookies: &HashMap<String, String>) {
    if let Ok(s) = serde_json::to_string(cookies) {
        let _ = std::fs::write(cookie_file(), s);
    }
}

fn ingest_set_cookies(st: &mut AuthState, resp: &ureq::http::Response<ureq::Body>) {
    let mut changed = false;
    for val in resp.headers().get_all("set-cookie") {
        if let Ok(s) = val.to_str() {
            if let Some(pair) = s.split(';').next() {
                if let Some((k, v)) = pair.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if v.is_empty() {
                        st.cookies.remove(k);
                    } else {
                        st.cookies.insert(k.to_string(), v.to_string());
                    }
                    changed = true;
                }
            }
        }
    }
    if changed {
        save_cookies(&st.cookies);
    }
}

fn cookie_header(st: &AuthState) -> String {
    st.cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn signin_owner() -> Result<(), String> {
    let Some((username, password)) = creds() else {
        return Err("TORSHER_USER / TORSHER_PASSWORD not set".into());
    };
    let url = format!("{}/api/auth/signin", base_url());
    let resp = agent()
        .post(&url)
        .header("Content-Type", "application/json")
        .send_json(json!({ "username": username, "password": password }))
        .map_err(|e| format!("torsher signin: {e}"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("torsher signin HTTP {status}"));
    }
    let mut st = auth_state().lock();
    ingest_set_cookies(&mut st, &resp);
    eprintln!("xreal-bridge/torsher: signed in as {username}");
    Ok(())
}

fn try_refresh() -> bool {
    let cookie = {
        let mut st = auth_state().lock();
        load_saved_cookies(&mut st);
        if st.cookies.is_empty() {
            return false;
        }
        cookie_header(&st)
    };
    let url = format!("{}/api/auth/refresh", base_url());
    let Ok(resp) = agent()
        .post(&url)
        .header("Cookie", &cookie)
        .send_empty()
    else {
        return false;
    };
    if resp.status().as_u16() == 200 {
        let mut st = auth_state().lock();
        ingest_set_cookies(&mut st, &resp);
        return true;
    }
    false
}

pub fn init() {
    if !enabled() {
        return;
    }
    {
        let mut st = auth_state().lock();
        load_saved_cookies(&mut st);
    }
    if creds().is_some() {
        if let Err(e) = signin_owner() {
            eprintln!("xreal-bridge/torsher: initial signin deferred ({e})");
        }
    }
    eprintln!("xreal-bridge/torsher: enabled -> {} (lang {})", base_url(), lang());
}

fn ensure_cookie() -> String {
    let mut st = auth_state().lock();
    load_saved_cookies(&mut st);
    let empty = st.cookies.is_empty();
    let hdr = cookie_header(&st);
    drop(st);
    if empty && creds().is_some() && signin_owner().is_ok() {
        let st = auth_state().lock();
        return cookie_header(&st);
    }
    hdr
}

fn api_call(method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
    if !enabled() {
        return Err("TORSHER_URL is not configured".into());
    }
    for attempt in 0..2 {
        let cookie = ensure_cookie();
        let url = format!("{}{path}", base_url());
        let resp = match method {
            "GET" => {
                let mut r = agent().get(&url);
                if !cookie.is_empty() {
                    r = r.header("Cookie", &cookie);
                }
                r.call()
            }
            "DELETE" => {
                let mut r = agent().delete(&url);
                if !cookie.is_empty() {
                    r = r.header("Cookie", &cookie);
                }
                r.call()
            }
            "POST" => {
                let mut r = agent().post(&url);
                if !cookie.is_empty() {
                    r = r.header("Cookie", &cookie);
                }
                match body {
                    Some(v) => r.send_json(v),
                    None => r.send_empty(),
                }
            }
            "PUT" => {
                let mut r = agent().put(&url);
                if !cookie.is_empty() {
                    r = r.header("Cookie", &cookie);
                }
                match body {
                    Some(v) => r.send_json(v),
                    None => r.send_empty(),
                }
            }
            _ => return Err("unsupported method".into()),
        }
        .map_err(|e| format!("torsher {method} {path}: {e}"))?;

        let status = resp.status().as_u16();
        {
            let mut st = auth_state().lock();
            ingest_set_cookies(&mut st, &resp);
        }
        if status == 401 && attempt == 0 {
            if try_refresh() || signin_owner().is_ok() {
                continue;
            }
        }
        let mut resp = resp;
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        let val = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
        return Ok((status, val));
    }
    Err("torsher unauthorized".into())
}

fn api_get(path: &str) -> Result<Value, String> {
    let (status, val) = api_call("GET", path, None)?;
    if status >= 400 {
        let msg = val["message"].as_str().unwrap_or("request failed");
        return Err(format!("HTTP {status}: {msg}"));
    }
    Ok(val)
}

// ------------------------------------------------------------------ compact ratingKey <-> Torsher ID

/* xreal_plex stores rating_key in char[16] (max 15 chars):
 *   movie   tmdb:movie:<N>       -> m<N>
 *   series  tmdb:tv:<N>          -> s<N>
 *   season  tmdb:tv:<N> S        -> n<N>_<S>
 *   episode tmdb:tv:<N> S E      -> e<N>_<S>_<E>
 * Non-TMDB IDs (if any) fall back to an in-memory map x<8hex>. */

static OPAQUE_IDS: OnceLock<Mutex<(HashMap<String, String>, HashMap<String, String>)>> =
    OnceLock::new();

fn opaque_map() -> &'static Mutex<(HashMap<String, String>, HashMap<String, String>)> {
    OPAQUE_IDS.get_or_init(|| Mutex::new((HashMap::new(), HashMap::new())))
}

fn encode_title_key(id: &str) -> String {
    if let Some(n) = id.strip_prefix("tmdb:movie:") {
        return format!("m{n}");
    }
    if let Some(n) = id.strip_prefix("tmdb:tv:") {
        return format!("s{n}");
    }
    let mut m = opaque_map().lock();
    if let Some(k) = m.0.get(id) {
        return k.clone();
    }
    let h = Sha256::digest(id.as_bytes());
    let key = format!("x{:02x}{:02x}{:02x}{:02x}", h[0], h[1], h[2], h[3]);
    m.0.insert(id.to_string(), key.clone());
    m.1.insert(key.clone(), id.to_string());
    key
}

fn encode_season_key(title_id: &str, season: i64) -> String {
    if let Some(n) = title_id.strip_prefix("tmdb:tv:") {
        return format!("n{n}_{season}");
    }
    format!("{}_{season}", encode_title_key(title_id))
}

fn encode_episode_key(title_id: &str, season: i64, episode: i64) -> String {
    if let Some(n) = title_id.strip_prefix("tmdb:tv:") {
        return format!("e{n}_{season}_{episode}");
    }
    format!("{}_{season}_{episode}", encode_title_key(title_id))
}

enum ParsedKey {
    Movie(String),
    Show(String),
    Season(String, i64),
    Episode(String, i64, i64),
}

fn decode_key(key: &str) -> Option<ParsedKey> {
    if let Some(n) = key.strip_prefix('m') {
        if n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() {
            return Some(ParsedKey::Movie(format!("tmdb:movie:{n}")));
        }
    }
    if let Some(n) = key.strip_prefix('s') {
        if n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() {
            return Some(ParsedKey::Show(format!("tmdb:tv:{n}")));
        }
    }
    if let Some(rest) = key.strip_prefix('n') {
        let (n, s) = rest.split_once('_')?;
        return Some(ParsedKey::Season(format!("tmdb:tv:{n}"), s.parse().ok()?));
    }
    if let Some(rest) = key.strip_prefix('e') {
        let mut parts = rest.split('_');
        let n = parts.next()?;
        let s: i64 = parts.next()?.parse().ok()?;
        let e: i64 = parts.next()?.parse().ok()?;
        return Some(ParsedKey::Episode(format!("tmdb:tv:{n}"), s, e));
    }
    let m = opaque_map().lock();
    m.1.get(key).map(|id| ParsedKey::Movie(id.clone()))
}

// ------------------------------------------------------------------ playback sessions

struct PlaybackEntry {
    torsher_session_id: String,
    stream_url: String,
    torrent_id: String,
    file_index: i64,
    title_id: String,
    season: Option<i64>,
    episode: Option<i64>,
    created: Instant,
}

static SESSIONS: OnceLock<Mutex<HashMap<String, PlaybackEntry>>> = OnceLock::new();

fn sessions() -> &'static Mutex<HashMap<String, PlaybackEntry>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn prune_sessions() {
    let mut s = sessions().lock();
    s.retain(|_, v| v.created.elapsed() < Duration::from_secs(6 * 3600));
}

fn start_playback_for_key(xreal_sid: &str, rating_key: &str) -> Result<String, String> {
    prune_sessions();
    let parsed = decode_key(rating_key).ok_or_else(|| format!("unknown ratingKey {rating_key}"))?;
    let (title_id, season, episode) = match parsed {
        ParsedKey::Movie(id) => (id, None, None),
        ParsedKey::Episode(id, s, e) => (id, Some(s), Some(e)),
        _ => return Err("not a playable movie or episode".into()),
    };

    // 1. Ask Torsher to auto-pick best torrent & file for this title/episode
    let mut watch_body = json!({});
    if let Some(s) = season {
        watch_body["season"] = json!(s);
    }
    if let Some(e) = episode {
        watch_body["episode"] = json!(e);
    }

    let watch_path = format!("/api/titles/{}/watch", enc(&title_id));
    let mut candidate_id: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(50);

    let (torrent_id, file_index) = loop {
        if let Some(ref cid) = candidate_id {
            watch_body["candidateId"] = json!(cid);
        }
        let (status, val) = api_call("POST", &watch_path, Some(&watch_body))?;
        if status == 422 {
            let msg = val["message"].as_str().unwrap_or("no sources found");
            return Err(format!("watch failed: {msg}"));
        }
        if status >= 400 {
            let msg = val["message"].as_str().unwrap_or("watch error");
            return Err(format!("watch HTTP {status}: {msg}"));
        }
        let st = val["status"].as_str().unwrap_or("");
        if let Some(cid) = val["candidateId"].as_str().filter(|s| !s.is_empty()) {
            candidate_id = Some(cid.to_string());
        }
        if st == "ready" {
            let tid = val["torrentId"]
                .as_str()
                .ok_or("missing torrentId")?
                .to_string();
            let fidx = val["fileIndex"].as_i64().ok_or("missing fileIndex")?;
            break (tid, fidx);
        }
        if Instant::now() >= deadline {
            return Err("timeout waiting for torrent metadata".into());
        }
        std::thread::sleep(Duration::from_millis(1500));
    };

    // 2. Start playback session requesting MPEG-TS HLS H.264 + AAC for the glasses
    let mut title_obj = json!({ "id": title_id });
    if let Some(s) = season {
        title_obj["season"] = json!(s);
    }
    if let Some(e) = episode {
        title_obj["episode"] = json!(e);
    }

    let pb_body = json!({
        "torrentId": torrent_id,
        "fileIndex": file_index,
        "title": title_obj,
        "language": short_lang(),
        "device": {
            "containers": ["ts"],
            "video": ["h264"],
            "audio": ["aac"],
            "audioTracks": false,
            "embeddedSubtitles": false,
            "hls": true
        }
    });

    let (status, mut pb) = api_call("POST", "/api/playback", Some(&pb_body))?;
    if status >= 400 {
        let msg = pb["message"].as_str().unwrap_or("playback failed");
        return Err(format!("playback HTTP {status}: {msg}"));
    }

    let torsher_sid = pb["sessionId"]
        .as_str()
        .ok_or("missing playback sessionId")?
        .to_string();

    // 3. Poll until probing completes and streamUrl is ready
    let probe_deadline = Instant::now() + Duration::from_secs(35);
    while pb["status"].as_str() != Some("ready") || pb["streamUrl"].as_str().is_none() {
        if Instant::now() >= probe_deadline {
            let _ = api_call("DELETE", &format!("/api/playback/{torsher_sid}"), None);
            return Err("timeout probing torrent media".into());
        }
        std::thread::sleep(Duration::from_millis(500));
        pb = api_get(&format!("/api/playback/{torsher_sid}"))?;
    }

    let stream_url = pb["streamUrl"]
        .as_str()
        .ok_or("missing streamUrl")?
        .to_string();

    eprintln!(
        "xreal-bridge/torsher: session {xreal_sid} -> {torsher_sid} ({title_id} mode={:?} url={stream_url})",
        pb["mode"].as_str()
    );

    sessions().lock().insert(
        xreal_sid.to_string(),
        PlaybackEntry {
            torsher_session_id: torsher_sid,
            stream_url: stream_url.clone(),
            torrent_id,
            file_index,
            title_id,
            season,
            episode,
            created: Instant::now(),
        },
    );

    Ok(stream_url)
}

// ------------------------------------------------------------------ XML helpers

fn card_rating(c: &Value) -> Option<f64> {
    if let Some(arr) = c["posterRatings"].as_array() {
        if let Some(v) = arr.first().and_then(|r| r["value"].as_f64()) {
            return Some(v);
        }
    }
    if let Some(arr) = c["ratings"].as_array() {
        if let Some(v) = arr.first().and_then(|r| r["value"].as_f64()) {
            return Some(v);
        }
    }
    None
}

fn card_xml(c: &Value) -> Option<String> {
    let id = c["id"].as_str()?;
    let kind = c["kind"].as_str().unwrap_or("movie");
    let title = c["title"].as_str().unwrap_or("");
    let year = c["year"].as_i64().unwrap_or(0);
    let poster = c["poster"].as_str().unwrap_or("");
    let rk = encode_title_key(id);
    let rating = card_rating(c)
        .map(|r| format!(" audienceRating=\"{r:.1}\""))
        .unwrap_or_default();
    let yr = if year > 0 {
        format!(" year=\"{year}\"")
    } else {
        String::new()
    };
    let th = if !poster.is_empty() {
        format!(" thumb=\"{}\"", esc(poster))
    } else {
        String::new()
    };

    if kind == "series" {
        Some(format!(
            "<Directory ratingKey=\"{rk}\" key=\"/library/metadata/{rk}/children\" type=\"show\" title=\"{}\"{yr}{rating}{th}/>\n",
            esc(title)
        ))
    } else {
        Some(format!(
            "<Video ratingKey=\"{rk}\" key=\"/library/metadata/{rk}\" type=\"movie\" title=\"{}\"{yr}{rating}{th}/>\n",
            esc(title)
        ))
    }
}

fn continue_item_xml(c: &Value) -> Option<String> {
    let id = c["id"].as_str()?;
    let kind = c["kind"].as_str().unwrap_or("movie");
    let title = c["title"].as_str().unwrap_or("");
    let year = c["year"].as_i64().unwrap_or(0);
    let poster = c["poster"].as_str().unwrap_or("");
    let pos_ms = (c["position"].as_f64().unwrap_or(0.0) * 1000.0) as i64;
    let dur_ms = (c["duration"].as_f64().unwrap_or(0.0) * 1000.0) as i64;
    let offset = if pos_ms > 0 {
        format!(" viewOffset=\"{pos_ms}\"")
    } else {
        String::new()
    };
    let dur = if dur_ms > 0 {
        format!(" duration=\"{dur_ms}\"")
    } else {
        String::new()
    };
    let yr = if year > 0 {
        format!(" year=\"{year}\"")
    } else {
        String::new()
    };
    let th = if !poster.is_empty() {
        format!(" thumb=\"{}\"", esc(poster))
    } else {
        String::new()
    };

    if kind == "series" {
        let s = c["season"].as_i64().unwrap_or(1);
        let e = c["episode"].as_i64().unwrap_or(1);
        let ep_title = c["episodeTitle"].as_str().unwrap_or("");
        let rk = encode_episode_key(id, s, e);
        let pk = encode_season_key(id, s);
        Some(format!(
            "<Video ratingKey=\"{rk}\" parentRatingKey=\"{pk}\" key=\"/library/metadata/{rk}\" type=\"episode\" title=\"{}\" grandparentTitle=\"{}\" parentIndex=\"{s}\" index=\"{e}\"{yr}{dur}{offset} grandparentThumb=\"{}\"{th}/>\n",
            esc(ep_title),
            esc(title),
            esc(poster),
        ))
    } else {
        let rk = encode_title_key(id);
        Some(format!(
            "<Video ratingKey=\"{rk}\" key=\"/library/metadata/{rk}\" type=\"movie\" title=\"{}\"{yr}{dur}{offset}{th}/>\n",
            esc(title)
        ))
    }
}

fn container_xml(items: &str, count: usize, total: usize) -> String {
    format!("<MediaContainer size=\"{count}\" totalSize=\"{total}\">\n{items}</MediaContainer>\n")
}

// ------------------------------------------------------------------ route handlers

fn handle_sections() -> Result<String, String> {
    Ok(concat!(
        "<MediaContainer size=\"4\">\n",
        "<Directory key=\"trending\" type=\"movie\" title=\"Популярное\"/>\n",
        "<Directory key=\"movies\" type=\"movie\" title=\"Фильмы\"/>\n",
        "<Directory key=\"series\" type=\"show\" title=\"Сериалы\"/>\n",
        "<Directory key=\"library\" type=\"movie\" title=\"Библиотека\"/>\n",
        "</MediaContainer>\n"
    )
    .to_string())
}

fn handle_continue() -> Result<String, String> {
    let val = api_get(&format!("/api/home/continue?mode=all&language={}", enc(&lang())))?;
    let mut out = String::new();
    let mut n = 0;
    if let Some(items) = val["items"].as_array() {
        for c in items {
            if let Some(x) = continue_item_xml(c) {
                out.push_str(&x);
                n += 1;
            }
        }
    }
    Ok(container_xml(&out, n, n))
}

fn handle_recently_added() -> Result<String, String> {
    let val = api_get(&format!("/api/home?mode=all&language={}", enc(&lang())))?;
    let mut seen = std::collections::HashSet::new();
    let mut out = String::new();
    let mut n = 0;
    if let Some(rows) = val["rows"].as_array() {
        for row in rows {
            let id = row["id"].as_str().unwrap_or("");
            if !matches!(
                id,
                "nowPlaying" | "onTheAir" | "trending" | "libraryRecent"
            ) {
                continue;
            }
            if let Some(items) = row["items"].as_array() {
                for c in items {
                    if let Some(cid) = c["id"].as_str() {
                        if seen.insert(cid.to_string()) {
                            if let Some(x) = card_xml(c) {
                                out.push_str(&x);
                                n += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(container_xml(&out, n, n))
}

fn handle_section_all(section: &str, q: &HashMap<String, String>) -> Result<String, String> {
    let start = q
        .get("X-Plex-Container-Start")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let size = q
        .get("X-Plex-Container-Size")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 60);

    match section {
        "movies" | "series" => {
            let page = (start / 20) + 1;
            let offset_in_page = start % 20;
            let val = api_get(&format!(
                "/api/catalog/discover?type={section}&sort=popularity&page={page}&language={}",
                enc(&lang())
            ))?;
            let items = val["items"].as_array().cloned().unwrap_or_default();
            let total = val["total"].as_u64().unwrap_or(items.len() as u64) as usize;
            let mut out = String::new();
            let mut n = 0;
            for c in items.iter().skip(offset_in_page).take(size) {
                if let Some(x) = card_xml(c) {
                    out.push_str(&x);
                    n += 1;
                }
            }
            Ok(container_xml(&out, n, total))
        }
        "trending" => {
            let val = api_get(&format!("/api/catalog/trending?language={}", enc(&lang())))?;
            let items = val["items"].as_array().cloned().unwrap_or_default();
            let total = items.len();
            let mut out = String::new();
            let mut n = 0;
            for c in items.iter().skip(start).take(size) {
                if let Some(x) = card_xml(c) {
                    out.push_str(&x);
                    n += 1;
                }
            }
            Ok(container_xml(&out, n, total))
        }
        "library" => {
            let val = api_get(&format!("/api/home?mode=library&language={}", enc(&lang())))?;
            let mut all = Vec::new();
            let mut seen = std::collections::HashSet::new();
            if let Some(rows) = val["rows"].as_array() {
                for row in rows {
                    if let Some(items) = row["items"].as_array() {
                        for c in items {
                            if let Some(cid) = c["id"].as_str() {
                                if seen.insert(cid.to_string()) {
                                    all.push(c.clone());
                                }
                            }
                        }
                    }
                }
            }
            let total = all.len();
            let mut out = String::new();
            let mut n = 0;
            for c in all.iter().skip(start).take(size) {
                if let Some(x) = card_xml(c) {
                    out.push_str(&x);
                    n += 1;
                }
            }
            Ok(container_xml(&out, n, total))
        }
        _ => Err("unknown section".into()),
    }
}

fn handle_metadata(rk: &str) -> Result<String, String> {
    let parsed = decode_key(rk).ok_or("not found")?;
    match parsed {
        ParsedKey::Movie(id) => {
            let d = api_get(&format!(
                "/api/catalog/titles/{}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let title = d["title"].as_str().unwrap_or("");
            let year = d["year"].as_i64().unwrap_or(0);
            let dur_ms = d["runtime"].as_i64().unwrap_or(0) * 60_000;
            let poster = d["poster"].as_str().unwrap_or("");
            let overview = d["overview"].as_str().unwrap_or("");
            let rating = card_rating(&d)
                .map(|r| format!(" audienceRating=\"{r:.1}\""))
                .unwrap_or_default();
            let mut genres = String::new();
            if let Some(arr) = d["genres"].as_array() {
                for g in arr.iter().take(3) {
                    if let Some(name) = g.as_str() {
                        genres.push_str(&format!("<Genre tag=\"{}\"/>\n", esc(name)));
                    }
                }
            }
            let body = format!(
                "<Video ratingKey=\"{rk}\" key=\"/library/metadata/{rk}\" type=\"movie\" title=\"{}\" year=\"{year}\" duration=\"{dur_ms}\"{rating} thumb=\"{}\" summary=\"{}\">\n{genres}</Video>\n",
                esc(title),
                esc(poster),
                esc(overview)
            );
            Ok(container_xml(&body, 1, 1))
        }
        ParsedKey::Show(id) => {
            let d = api_get(&format!(
                "/api/catalog/titles/{}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let title = d["title"].as_str().unwrap_or("");
            let year = d["year"].as_i64().unwrap_or(0);
            let poster = d["poster"].as_str().unwrap_or("");
            let overview = d["overview"].as_str().unwrap_or("");
            let leaves = d["episodeCount"].as_i64().unwrap_or(0);
            let rating = card_rating(&d)
                .map(|r| format!(" audienceRating=\"{r:.1}\""))
                .unwrap_or_default();
            let mut genres = String::new();
            if let Some(arr) = d["genres"].as_array() {
                for g in arr.iter().take(3) {
                    if let Some(name) = g.as_str() {
                        genres.push_str(&format!("<Genre tag=\"{}\"/>\n", esc(name)));
                    }
                }
            }
            let body = format!(
                "<Directory ratingKey=\"{rk}\" key=\"/library/metadata/{rk}/children\" type=\"show\" title=\"{}\" year=\"{year}\" leafCount=\"{leaves}\"{rating} thumb=\"{}\" summary=\"{}\">\n{genres}</Directory>\n",
                esc(title),
                esc(poster),
                esc(overview)
            );
            Ok(container_xml(&body, 1, 1))
        }
        ParsedKey::Season(id, s) => {
            let d = api_get(&format!(
                "/api/catalog/titles/{}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let show_title = d["title"].as_str().unwrap_or("");
            let poster = d["poster"].as_str().unwrap_or("");
            let body = format!(
                "<Directory ratingKey=\"{rk}\" key=\"/library/metadata/{rk}/children\" type=\"season\" title=\"Сезон {s}\" parentTitle=\"{}\" index=\"{s}\" thumb=\"{}\"/>\n",
                esc(show_title),
                esc(poster)
            );
            Ok(container_xml(&body, 1, 1))
        }
        ParsedKey::Episode(id, s, e) => {
            let show = api_get(&format!(
                "/api/catalog/titles/{}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let season = api_get(&format!(
                "/api/catalog/titles/{}/seasons/{s}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let show_title = show["title"].as_str().unwrap_or("");
            let show_poster = show["poster"].as_str().unwrap_or("");
            let ep = season["episodes"]
                .as_array()
                .and_then(|arr| arr.iter().find(|x| x["number"].as_i64() == Some(e)));
            let ep_title = ep.and_then(|x| x["title"].as_str()).unwrap_or("");
            let overview = ep.and_then(|x| x["overview"].as_str()).unwrap_or("");
            let runtime = ep
                .and_then(|x| x["runtime"].as_i64())
                .or_else(|| show["episodeRuntime"].as_i64())
                .unwrap_or(0);
            let still = ep
                .and_then(|x| x["still"].as_str())
                .unwrap_or(show_poster);
            let pk = encode_season_key(&id, s);
            let body = format!(
                "<Video ratingKey=\"{rk}\" parentRatingKey=\"{pk}\" key=\"/library/metadata/{rk}\" type=\"episode\" title=\"{}\" grandparentTitle=\"{}\" parentIndex=\"{s}\" index=\"{e}\" duration=\"{}\" thumb=\"{}\" grandparentThumb=\"{}\" summary=\"{}\"/>\n",
                esc(ep_title),
                esc(show_title),
                runtime * 60_000,
                esc(still),
                esc(show_poster),
                esc(overview)
            );
            Ok(container_xml(&body, 1, 1))
        }
    }
}

fn handle_children(rk: &str) -> Result<String, String> {
    let parsed = decode_key(rk).ok_or("not found")?;
    match parsed {
        ParsedKey::Show(id) => {
            let d = api_get(&format!(
                "/api/catalog/titles/{}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let show_title = d["title"].as_str().unwrap_or("");
            let poster = d["poster"].as_str().unwrap_or("");
            let mut out = String::new();
            let mut n = 0;
            if let Some(seasons) = d["seasons"].as_array() {
                for s in seasons {
                    let num = s["number"].as_i64().unwrap_or(0);
                    if num <= 0 {
                        continue;
                    }
                    let name = s["name"].as_str().unwrap_or("");
                    let title = if name.is_empty() {
                        format!("Сезон {num}")
                    } else {
                        name.to_string()
                    };
                    let eps = s["airedEpisodeCount"]
                        .as_i64()
                        .filter(|&v| v > 0)
                        .or_else(|| s["episodeCount"].as_i64())
                        .unwrap_or(0);
                    let sk = encode_season_key(&id, num);
                    out.push_str(&format!(
                        "<Directory ratingKey=\"{sk}\" key=\"/library/metadata/{sk}/children\" type=\"season\" title=\"{}\" parentTitle=\"{}\" index=\"{num}\" leafCount=\"{eps}\" thumb=\"{}\"/>\n",
                        esc(&title),
                        esc(show_title),
                        esc(poster)
                    ));
                    n += 1;
                }
            }
            Ok(container_xml(&out, n, n))
        }
        ParsedKey::Season(id, s) => {
            let show = api_get(&format!(
                "/api/catalog/titles/{}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let season = api_get(&format!(
                "/api/catalog/titles/{}/seasons/{s}?language={}",
                enc(&id),
                enc(&lang())
            ))?;
            let show_title = show["title"].as_str().unwrap_or("");
            let show_poster = show["poster"].as_str().unwrap_or("");
            let def_rt = show["episodeRuntime"].as_i64().unwrap_or(0);
            let mut out = String::new();
            let mut n = 0;
            if let Some(eps) = season["episodes"].as_array() {
                for ep in eps {
                    let num = ep["number"].as_i64().unwrap_or(0);
                    if num <= 0 {
                        continue;
                    }
                    let ep_title = ep["title"].as_str().unwrap_or("");
                    let rt = ep["runtime"].as_i64().unwrap_or(def_rt);
                    let still = ep["still"].as_str().unwrap_or(show_poster);
                    let ek = encode_episode_key(&id, s, num);
                    out.push_str(&format!(
                        "<Video ratingKey=\"{ek}\" parentRatingKey=\"{rk}\" key=\"/library/metadata/{ek}\" type=\"episode\" title=\"{}\" grandparentTitle=\"{}\" parentIndex=\"{s}\" index=\"{num}\" duration=\"{}\" thumb=\"{}\" grandparentThumb=\"{}\"/>\n",
                        esc(ep_title),
                        esc(show_title),
                        rt * 60_000,
                        esc(still),
                        esc(show_poster)
                    ));
                    n += 1;
                }
            }
            Ok(container_xml(&out, n, n))
        }
        _ => Err("no children".into()),
    }
}

fn handle_search(q: &HashMap<String, String>) -> Result<String, String> {
    let qs = q
        .get("query")
        .or_else(|| q.get("q"))
        .cloned()
        .unwrap_or_default();
    if qs.trim().is_empty() {
        return Ok(container_xml("", 0, 0));
    }
    let val = api_get(&format!(
        "/api/catalog/search?query={}&language={}",
        enc(&qs),
        enc(&lang())
    ))?;
    let mut out = String::new();
    let mut n = 0;
    if let Some(items) = val["items"].as_array() {
        for c in items {
            if let Some(x) = card_xml(c) {
                out.push_str(&x);
                n += 1;
            }
        }
    }
    Ok(container_xml(&out, n, n))
}

fn handle_thumb(poster_path: &str, w: u32, h: u32) -> Result<Vec<u8>, String> {
    if !poster_path.starts_with("/api/img/") {
        return Err("invalid poster path".into());
    }
    let cache_dir = config::data_dir().join("thumbs");
    let _ = std::fs::create_dir_all(&cache_dir);
    let key = format!("torsher:{poster_path}@{w}x{h}");
    let digest = Sha256::digest(key.as_bytes());
    let name: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
    let cache_path = cache_dir.join(format!("{name}.jpg"));
    if let Ok(bytes) = std::fs::read(&cache_path) {
        return Ok(bytes);
    }

    let url = format!("{}{poster_path}", base_url());
    let mut resp = agent()
        .get(&url)
        .call()
        .map_err(|e| format!("poster fetch: {e}"))?;
    if resp.status().as_u16() >= 400 {
        return Err(format!("poster HTTP {}", resp.status().as_u16()));
    }
    let mut raw = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(5 * 1024 * 1024)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;

    let img = image::load_from_memory(&raw).map_err(|e| format!("decode poster: {e}"))?;
    let resized = img.resize_to_fill(w, h, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    let mut cur = std::io::Cursor::new(&mut out);
    resized
        .write_to(&mut cur, image::ImageFormat::Jpeg)
        .map_err(|e| format!("encode poster: {e}"))?;
    let _ = std::fs::write(&cache_path, &out);
    Ok(out)
}

fn handle_hls_playlist(xreal_sid: &str, rating_key_fallback: Option<&str>) -> Result<String, String> {
    let stream_url = {
        let s = sessions().lock();
        s.get(xreal_sid).map(|e| e.stream_url.clone())
    };
    let stream_url = match stream_url {
        Some(u) => u,
        None => {
            let rk = rating_key_fallback.ok_or("unknown session")?;
            start_playback_for_key(xreal_sid, rk)?
        }
    };

    let cookie = ensure_cookie();
    let full = format!("{}{stream_url}", base_url());
    let mut req = agent().get(&full);
    if !cookie.is_empty() {
        req = req.header("Cookie", &cookie);
    }
    let mut resp = req.call().map_err(|e| format!("hls playlist: {e}"))?;
    if resp.status().as_u16() >= 400 {
        return Err(format!("hls playlist HTTP {}", resp.status().as_u16()));
    }
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;

    let base_prefix = format!("{}/torsher/hls/{xreal_sid}/", prefix());
    let mut rewritten = String::with_capacity(body.len() + 512);
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            rewritten.push_str(line);
            rewritten.push('\n');
        } else {
            let seg = trimmed.trim_start_matches('/');
            rewritten.push_str(&base_prefix);
            rewritten.push_str(seg);
            rewritten.push('\n');
        }
    }
    Ok(rewritten)
}

fn serve_hls_segment(req: Request, xreal_sid: &str, seg_and_query: &str) {
    let torsher_sid = {
        let s = sessions().lock();
        s.get(xreal_sid).map(|e| e.torsher_session_id.clone())
    };
    let Some(torsher_sid) = torsher_sid else {
        let _ = req.respond(error(404, "unknown session"));
        return;
    };
    let url = format!("{}/api/hls/{torsher_sid}/{seg_and_query}", base_url());
    let cookie = ensure_cookie();
    let mut upstream = agent().get(&url);
    if !cookie.is_empty() {
        upstream = upstream.header("Cookie", &cookie);
    }
    match upstream.call() {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if status >= 400 {
                let _ = req.respond(error(status, "segment failed"));
                return;
            }
            let len = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<usize>().ok());
            let reader = resp.into_body().into_reader();
            let _ = req.respond(
                Response::new(
                    StatusCode(200),
                    vec![
                        header("Content-Type", "video/mp2t"),
                        header("Cache-Control", "no-store"),
                    ],
                    reader,
                    len,
                    None,
                ),
            );
        }
        Err(e) => {
            eprintln!("xreal-bridge/torsher segment {seg_and_query}: {e}");
            let _ = req.respond(error(502, &e.to_string()));
        }
    }
}

fn handle_timeline(q: &HashMap<String, String>) -> String {
    let sid = q
        .get("X-Plex-Session-Identifier")
        .or_else(|| q.get("session"))
        .cloned()
        .unwrap_or_default();
    let time_ms = q.get("time").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    let dur_ms = q
        .get("duration")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);

    let info = {
        let s = sessions().lock();
        s.get(&sid).map(|e| {
            (
                e.torsher_session_id.clone(),
                e.torrent_id.clone(),
                e.file_index,
                e.title_id.clone(),
                e.season,
                e.episode,
            )
        })
    };
    if let Some((tsid, tid, fidx, title_id, season, episode)) = info {
        let mut title = json!({ "id": title_id });
        if let Some(s) = season {
            title["season"] = json!(s);
        }
        if let Some(e) = episode {
            title["episode"] = json!(e);
        }
        let mut body = json!({
            "sessionId": tsid,
            "torrentId": tid,
            "fileIndex": fidx,
            "position": time_ms / 1000.0,
            "title": title,
        });
        if dur_ms > 0.0 {
            body["duration"] = json!(dur_ms / 1000.0);
        }
        let _ = api_call("PUT", "/api/watch-state", Some(&body));
    }
    "<MediaContainer size=\"0\"/>\n".to_string()
}

fn handle_stop(q: &HashMap<String, String>) -> String {
    let sid = q
        .get("session")
        .or_else(|| q.get("X-Plex-Session-Identifier"))
        .cloned()
        .unwrap_or_default();
    if let Some(entry) = sessions().lock().remove(&sid) {
        let _ = api_call(
            "DELETE",
            &format!("/api/playback/{}", entry.torsher_session_id),
            None,
        );
        eprintln!(
            "xreal-bridge/torsher: stopped session {sid} -> {}",
            entry.torsher_session_id
        );
    }
    "<MediaContainer size=\"0\"/>\n".to_string()
}

fn handle_signin_start() -> Result<String, String> {
    let (status, val) = api_call("POST", "/api/devices/pairing", Some(&json!({ "type": "tv" })))?;
    if status >= 400 {
        return Err(format!("pairing HTTP {status}"));
    }
    let code = val["code"].as_str().ok_or("no pairing code")?.to_string();
    let secret = val["secret"]
        .as_str()
        .ok_or("no pairing secret")?
        .to_string();
    auth_state().lock().pairing_secret = Some(secret);
    Ok(format!("<Pin code=\"{}\"/>\n", esc(&code)))
}

fn handle_signin_poll() -> String {
    let secret = auth_state().lock().pairing_secret.clone();
    let Some(secret) = secret else {
        return "<Status signedIn=\"0\" state=\"expired\"/>\n".into();
    };
    match api_call("GET", &format!("/api/devices/pairing/{}", enc(&secret)), None) {
        Ok((200, val)) => match val["status"].as_str() {
            Some("approved") => {
                auth_state().lock().pairing_secret = None;
                "<Status signedIn=\"1\" state=\"done\"/>\n".into()
            }
            Some("expired") => {
                auth_state().lock().pairing_secret = None;
                "<Status signedIn=\"0\" state=\"expired\"/>\n".into()
            }
            _ => "<Status signedIn=\"0\" state=\"pending\"/>\n".into(),
        },
        _ => "<Status signedIn=\"0\" state=\"expired\"/>\n".into(),
    }
}

// ------------------------------------------------------------------ admin helpers

pub fn status_json() -> Value {
    let url = base_url();
    if url.is_empty() {
        return json!({
            "configured": false,
            "reachable": false,
            "needsSetup": false,
            "signedIn": false,
            "hasSources": false,
            "indexersCount": 0,
            "error": "TORSHER_URL не задан"
        });
    }
    let health_ok = agent()
        .get(&format!("{url}/api/health"))
        .call()
        .map(|r| r.status().as_u16() == 200)
        .unwrap_or(false);
    if !health_ok {
        return json!({
            "configured": true,
            "reachable": false,
            "needsSetup": false,
            "signedIn": false,
            "hasSources": false,
            "indexersCount": 0,
            "error": format!("Не удалось подключиться к {url}")
        });
    }
    let needs_setup = agent()
        .get(&format!("{url}/api/auth/setup"))
        .call()
        .ok()
        .and_then(|mut r| r.body_mut().read_to_string().ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["needsSetup"].as_bool())
        .unwrap_or(false);

    let (signed_in, has_sources) = match api_get(&format!("/api/home?mode=all&language={}", enc(&lang()))) {
        Ok(v) => (true, v["hasSources"].as_bool().unwrap_or(false)),
        Err(_) => (false, false),
    };

    let indexers_count = if signed_in {
        api_get("/api/indexers")
            .ok()
            .and_then(|v| {
                v.as_array()
                    .map(|a| a.len())
                    .or_else(|| v["items"].as_array().map(|a| a.len()))
            })
            .unwrap_or(0)
    } else {
        0
    };

    json!({
        "configured": true,
        "reachable": true,
        "needsSetup": needs_setup,
        "signedIn": signed_in,
        "hasSources": has_sources,
        "indexersCount": indexers_count,
        "error": Value::Null
    })
}

pub fn signup_owner(username: &str, password: &str) -> Result<(), String> {
    let url = base_url();
    if url.is_empty() {
        return Err("Сначала укажите URL сервера Torsher".into());
    }
    let resp = agent()
        .post(&format!("{url}/api/auth/signup"))
        .header("Content-Type", "application/json")
        .send_json(json!({ "username": username, "password": password }))
        .map_err(|e| format!("signup: {e}"))?;
    let status = resp.status().as_u16();
    if status != 201 && status != 200 {
        let mut resp = resp;
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        let msg = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["message"].as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(msg);
    }
    // Persist credentials in config and sign in immediately
    let mut c = config::get();
    c.torsher_user = username.to_string();
    c.torsher_password = password.to_string();
    config::update(c)?;
    signin_owner()
}

pub fn signin_now() -> Result<(), String> {
    if !enabled() {
        return Err("Сначала укажите URL сервера Torsher".into());
    }
    signin_owner()
}

pub fn logout() {
    let mut st = auth_state().lock();
    st.cookies.clear();
    st.pairing_secret = None;
    let _ = std::fs::remove_file(cookie_file());
}

pub fn pairing_start_json() -> Result<Value, String> {
    let (status, val) = api_call("POST", "/api/devices/pairing", Some(&json!({ "type": "tv" })))?;
    if status >= 400 {
        return Err(format!("pairing HTTP {status}"));
    }
    let code = val["code"].as_str().ok_or("no pairing code")?.to_string();
    let secret = val["secret"]
        .as_str()
        .ok_or("no pairing secret")?
        .to_string();
    let expires = val["expiresAt"].as_str().unwrap_or("").to_string();
    auth_state().lock().pairing_secret = Some(secret);
    Ok(json!({ "code": code, "expiresAt": expires }))
}

pub fn pairing_poll_json() -> Value {
    let secret = auth_state().lock().pairing_secret.clone();
    let Some(secret) = secret else {
        return json!({ "state": "none", "signedIn": false });
    };
    match api_call("GET", &format!("/api/devices/pairing/{}", enc(&secret)), None) {
        Ok((200, val)) => match val["status"].as_str() {
            Some("approved") => {
                auth_state().lock().pairing_secret = None;
                json!({ "state": "done", "signedIn": true })
            }
            Some("expired") => {
                auth_state().lock().pairing_secret = None;
                json!({ "state": "expired", "signedIn": false })
            }
            _ => json!({ "state": "pending", "signedIn": false }),
        },
        _ => json!({ "state": "expired", "signedIn": false }),
    }
}

pub fn start_playback_public(xreal_sid: &str, rating_key: &str) -> Result<String, String> {
    start_playback_for_key(xreal_sid, rating_key)
}

pub fn stop_session_public(xreal_sid: &str) {
    if let Some(entry) = sessions().lock().remove(xreal_sid) {
        let _ = api_call(
            "DELETE",
            &format!("/api/playback/{}", entry.torsher_session_id),
            None,
        );
    }
}

pub fn hls_playlist_with_base(xreal_sid: &str, seg_base: &str) -> Result<String, String> {
    let stream_url = {
        let s = sessions().lock();
        s.get(xreal_sid).map(|e| e.stream_url.clone())
    }
    .ok_or("unknown session")?;

    let cookie = ensure_cookie();
    let full = format!("{}{stream_url}", base_url());
    let mut req = agent().get(&full);
    if !cookie.is_empty() {
        req = req.header("Cookie", &cookie);
    }
    let mut resp = req.call().map_err(|e| format!("hls playlist: {e}"))?;
    if resp.status().as_u16() >= 400 {
        return Err(format!("hls playlist HTTP {}", resp.status().as_u16()));
    }
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;

    let mut rewritten = String::with_capacity(body.len() + 512);
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            rewritten.push_str(line);
            rewritten.push('\n');
        } else {
            let seg = trimmed.trim_start_matches('/');
            rewritten.push_str(seg_base);
            rewritten.push_str(seg);
            rewritten.push('\n');
        }
    }
    Ok(rewritten)
}

pub fn serve_hls_segment_public(req: Request, xreal_sid: &str, seg_and_query: &str) {
    serve_hls_segment(req, xreal_sid, seg_and_query);
}

pub fn search_json(q: &str) -> Result<Value, String> {
    let val = api_get(&format!(
        "/api/catalog/search?query={}&language={}",
        enc(q),
        enc(&lang())
    ))?;
    let mut out = Vec::new();
    if let Some(items) = val["items"].as_array() {
        for c in items.iter().take(24) {
            if let Some(id) = c["id"].as_str() {
                let kind = c["kind"].as_str().unwrap_or("movie");
                out.push(json!({
                    "id": id,
                    "ratingKey": encode_title_key(id),
                    "kind": kind,
                    "title": c["title"].as_str().unwrap_or(""),
                    "year": c["year"].as_i64(),
                    "rating": card_rating(c),
                    "poster": c["poster"].as_str().unwrap_or(""),
                }));
            }
        }
    }
    Ok(json!({ "items": out }))
}

pub fn trending_json() -> Result<Value, String> {
    let val = api_get(&format!("/api/catalog/trending?language={}", enc(&lang())))?;
    let mut out = Vec::new();
    if let Some(items) = val["items"].as_array() {
        for c in items.iter().take(24) {
            if let Some(id) = c["id"].as_str() {
                let kind = c["kind"].as_str().unwrap_or("movie");
                out.push(json!({
                    "id": id,
                    "ratingKey": encode_title_key(id),
                    "kind": kind,
                    "title": c["title"].as_str().unwrap_or(""),
                    "year": c["year"].as_i64(),
                    "rating": card_rating(c),
                    "poster": c["poster"].as_str().unwrap_or(""),
                }));
            }
        }
    }
    Ok(json!({ "items": out }))
}

pub fn title_episodes_json(title_id: &str, season: Option<i64>) -> Result<Value, String> {
    let d = api_get(&format!(
        "/api/catalog/titles/{}?language={}",
        enc(title_id),
        enc(&lang())
    ))?;
    let seasons: Vec<Value> = d["seasons"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|s| s["number"].as_i64().unwrap_or(0) > 0)
                .map(|s| {
                    json!({
                        "number": s["number"].as_i64().unwrap_or(1),
                        "name": s["name"].as_str().unwrap_or(""),
                        "episodeCount": s["airedEpisodeCount"].as_i64().or_else(|| s["episodeCount"].as_i64()).unwrap_or(0)
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let sel = season.unwrap_or_else(|| {
        seasons
            .first()
            .and_then(|s| s["number"].as_i64())
            .unwrap_or(1)
    });
    let ep_val = api_get(&format!(
        "/api/catalog/titles/{}/seasons/{sel}?language={}",
        enc(title_id),
        enc(&lang())
    ))?;
    let episodes: Vec<Value> = ep_val["episodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|e| e["number"].as_i64().unwrap_or(0) > 0)
                .map(|e| {
                    let num = e["number"].as_i64().unwrap_or(1);
                    json!({
                        "number": num,
                        "title": e["title"].as_str().unwrap_or(""),
                        "ratingKey": encode_episode_key(title_id, sel, num),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "title": d["title"].as_str().unwrap_or(""),
        "seasons": seasons,
        "season": sel,
        "episodes": episodes,
    }))
}

pub fn add_torznab_indexer(name: &str, url: &str, api_key: &str) -> Result<Value, String> {
    if !enabled() {
        return Err("Сначала укажите URL сервера Torsher".into());
    }
    let body = json!({
        "name": name,
        "url": url,
        "apiKey": api_key,
    });
    let (status, val) = api_call("POST", "/api/indexers", Some(&body))?;
    if status >= 400 {
        let msg = val["message"]
            .as_str()
            .unwrap_or("не удалось добавить индексатор");
        return Err(format!("HTTP {status}: {msg}"));
    }
    Ok(val)
}

// ------------------------------------------------------------------ main dispatcher

/// Handles all requests under `/torsher/...` (with `/torsher` already stripped from `sub_url`).
pub fn handle(req: Request, sub_url: &str) {
    if !enabled() {
        let _ = req.respond(error(503, "TORSHER_URL is not configured"));
        return;
    }

    let path = sub_url.split('?').next().unwrap_or("").to_string();
    let q = query(sub_url);

    // Binary / streaming routes first
    if let Some(rest) = sub_url.strip_prefix("/hls/") {
        if let Some((sid, seg_and_q)) = rest.split_once('/') {
            serve_hls_segment(req, sid, seg_and_q);
            return;
        }
    }

    if path == "/photo/:/transcode" {
        let u = q.get("url").cloned().unwrap_or_default();
        let w = q.get("width").and_then(|v| v.parse().ok()).unwrap_or(240).clamp(16, 1280);
        let h = q.get("height").and_then(|v| v.parse().ok()).unwrap_or(360).clamp(16, 1280);
        match handle_thumb(&u, w, h) {
            Ok(bytes) => {
                let _ = req.respond(
                    Response::from_data(bytes).with_header(header("Content-Type", "image/jpeg")),
                );
            }
            Err(e) => {
                eprintln!("xreal-bridge/torsher thumb: {e}");
                let _ = req.respond(error(502, &e));
            }
        }
        return;
    }

    if path == "/video/:/transcode/universal/start.m3u8" {
        let sid = q
            .get("session")
            .or_else(|| q.get("X-Plex-Session-Identifier"))
            .cloned()
            .unwrap_or_default();
        let rk = q
            .get("path")
            .and_then(|p| p.strip_prefix("/library/metadata/"));
        match handle_hls_playlist(&sid, rk) {
            Ok(body) => {
                let _ = req.respond(
                    Response::from_data(body.into_bytes())
                        .with_header(header("Content-Type", "application/vnd.apple.mpegurl"))
                        .with_header(header("Cache-Control", "no-store")),
                );
            }
            Err(e) => {
                eprintln!("xreal-bridge/torsher start.m3u8: {e}");
                let _ = req.respond(error(502, &e));
            }
        }
        return;
    }

    // XML routes
    let res: Result<String, String> = (|| match path.as_str() {
        "/" | "/status" | "/identity" => {
            let ok = api_get(&format!("/api/home/continue?mode=all&language={}", enc(&lang()))).is_ok();
            Ok(format!(
                "<MediaContainer machineIdentifier=\"xreal-torsher\" signedIn=\"{}\" configured=\"1\"/>\n",
                ok as u8
            ))
        }
        "/signin/start" => handle_signin_start(),
        "/signin/poll" => Ok(handle_signin_poll()),
        "/library/sections" => handle_sections(),
        "/hubs/continueWatching/items" => handle_continue(),
        "/library/recentlyAdded" => handle_recently_added(),
        "/hubs/search" | "/search" => handle_search(&q),
        "/:/timeline" => Ok(handle_timeline(&q)),
        "/:/scrobble" => Ok("<MediaContainer size=\"0\"/>\n".into()),
        "/video/:/transcode/universal/stop" => Ok(handle_stop(&q)),
        "/video/:/transcode/universal/decision" => {
            let sid = q
                .get("session")
                .or_else(|| q.get("X-Plex-Session-Identifier"))
                .ok_or("missing session")?;
            let rk = q
                .get("path")
                .and_then(|p| p.strip_prefix("/library/metadata/"))
                .ok_or("missing path")?;
            start_playback_for_key(sid, rk)?;
            Ok("<MediaContainer generalDecisionCode=\"1000\" size=\"0\"/>\n".into())
        }
        p if p.starts_with("/library/sections/") && p.ends_with("/all") => {
            let sec = &p["/library/sections/".len()..p.len() - "/all".len()];
            handle_section_all(sec, &q)
        }
        p if p.starts_with("/library/metadata/") && p.ends_with("/children") => {
            let rk = &p["/library/metadata/".len()..p.len() - "/children".len()];
            handle_children(rk)
        }
        p if p.starts_with("/library/metadata/") => {
            let rk = &p["/library/metadata/".len()..];
            handle_metadata(rk)
        }
        _ => Err("not found".into()),
    })();

    let _ = match res {
        Ok(body) => req.respond(xml(body)),
        Err(e) if e == "not found" => req.respond(error(404, &e)),
        Err(e) => {
            eprintln!("xreal-bridge/torsher {path}: {e}");
            req.respond(error(502, &e))
        }
    };
}
