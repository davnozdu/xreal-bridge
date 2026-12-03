//! Built-in Web Admin Panel (`/admin` and `/admin/api/...`) for configuring
//! XREAL Bridge, Torsher account/auth/pairing, and Plex proxy live without container restarts.

use crate::{config, glasses, header, jac, plex_proxy, query, torsher};
use serde_json::{Value, json};
use std::io::Read;
use tiny_http::{Method, Request, Response, StatusCode};

const HTML: &str = include_str!("admin.html");

fn json_resp(code: u16, val: Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
    Response::from_data(body)
        .with_status_code(StatusCode(code))
        .with_header(header("Content-Type", "application/json; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
}

fn check_admin_auth(req: &Request) -> bool {
    let expected = config::get().admin_password;
    if expected.is_empty() {
        return true;
    }
    for h in req.headers() {
        if h.field.as_str().as_str().eq_ignore_ascii_case("x-admin-password") {
            return h.value.as_str() == expected;
        }
    }
    false
}

fn yt_cookies_path() -> std::path::PathBuf {
    let dir = std::env::var("YT_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/ytdata".to_string());
    std::path::PathBuf::from(dir).join("cookies.txt")
}

fn yt_cookies_status() -> Value {
    let p = yt_cookies_path();
    let mounted = p.parent().map(|d| d.is_dir()).unwrap_or(false);
    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    json!({
        "mounted": mounted,
        "exists": size > 0,
        "bytes": size,
        "path": p.display().to_string(),
    })
}

fn read_json_body(req: &mut Request) -> Result<Value, String> {
    let mut raw = Vec::new();
    req.as_reader()
        .take(256 * 1024)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    serde_json::from_slice(&raw).map_err(|e| format!("invalid JSON: {e}"))
}

pub fn handle(mut req: Request, url: &str) {
    let path = url.split('?').next().unwrap_or("");

    // Serve the single-page admin HTML (authentication is enforced on /admin/api/*)
    if path == "/admin" || path == "/admin/" {
        let _ = req.respond(
            Response::from_data(HTML.as_bytes().to_vec())
                .with_header(header("Content-Type", "text/html; charset=utf-8"))
                .with_header(header("Cache-Control", "no-store")),
        );
        return;
    }

    if !path.starts_with("/admin/api/") {
        let _ = req.respond(json_resp(404, json!({ "error": "not found" })));
        return;
    }

    if !check_admin_auth(&req) {
        let _ = req.respond(json_resp(401, json!({ "error": "unauthorized" })));
        return;
    }

    let method = req.method().clone();
    let api_path = &path["/admin/api".len()..];

    let resp = match (method, api_path) {
        (Method::Get, "/state") => json_resp(
            200,
            json!({
                "config": config::get(),
                "status": {
                    "glasses": glasses::status_json(),
                    "torsher": torsher::status_json(),
                    "plex": plex_proxy::status_json(),
                    "youtubeCookies": yt_cookies_status(),
                    "jac": jac::list_json(),
                }
            }),
        ),
        (Method::Get, "/status") => json_resp(
            200,
            json!({
                "glasses": glasses::status_json(),
                "torsher": torsher::status_json(),
                "plex": plex_proxy::status_json(),
                "youtubeCookies": yt_cookies_status(),
                    "jac": jac::list_json(),
            }),
        ),
        (Method::Get, "/jac/list") => json_resp(200, jac::list_json()),
        (Method::Post, "/jac/refresh") => match jac::refresh_community_list() {
            Ok(v) => json_resp(200, v),
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/jac/probe") => json_resp(200, jac::probe_all()),
        (Method::Post, "/jac/toggle") => match read_json_body(&mut req) {
            Ok(v) => {
                let u = v["url"].as_str().unwrap_or("");
                let en = v["enabled"].as_bool().unwrap_or(true);
                json_resp(200, jac::toggle_source(u, en))
            }
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/jac/add") => match read_json_body(&mut req) {
            Ok(v) => {
                let name = v["name"].as_str().unwrap_or("").trim();
                let u = v["url"].as_str().unwrap_or("").trim();
                let key = v["apiKey"].as_str().unwrap_or("").trim();
                match jac::add_custom_source(if name.is_empty() { u } else { name }, u, key) {
                    Ok(res) => json_resp(200, res),
                    Err(e) => json_resp(400, json!({ "error": e })),
                }
            }
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/jac/connect-torsher") => {
            match torsher::add_torznab_indexer(
                "JacCollector (Public)",
                "http://xreal-bridge:27300/torznab",
                "xreal",
            ) {
                Ok(r) => json_resp(200, json!({ "ok": true, "indexer": r })),
                Err(e) => json_resp(400, json!({ "error": e })),
            }
        }
        (Method::Get, "/glasses") => json_resp(200, glasses::status_json()),
        (Method::Post, "/glasses/scan") => json_resp(200, glasses::scan_now()),
        (Method::Post, "/glasses/play") => match read_json_body(&mut req) {
            Ok(v) => {
                let rk = v["ratingKey"].as_str().unwrap_or("").trim();
                let title = v["title"].as_str().unwrap_or("Видео");
                if rk.is_empty() {
                    json_resp(400, json!({ "error": "ratingKey required" }))
                } else {
                    match glasses::cast_rating_key(rk, title) {
                        Ok(st) => json_resp(200, st),
                        Err(e) => json_resp(400, json!({ "error": e })),
                    }
                }
            }
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/glasses/control") => match read_json_body(&mut req) {
            Ok(v) => {
                let op = v["op"].as_str().unwrap_or("");
                if !matches!(op, "PAUSE" | "RESUME" | "STOP") {
                    json_resp(400, json!({ "error": "invalid op" }))
                } else {
                    match glasses::control(op) {
                        Ok(st) => json_resp(200, st),
                        Err(e) => json_resp(400, json!({ "error": e })),
                    }
                }
            }
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Get, "/torsher/search") => {
            let q = query(url);
            let qs = q.get("q").map(|s| s.as_str()).unwrap_or("");
            match torsher::search_json(qs) {
                Ok(v) => json_resp(200, v),
                Err(e) => json_resp(400, json!({ "error": e })),
            }
        }
        (Method::Get, "/torsher/trending") => match torsher::trending_json() {
            Ok(v) => json_resp(200, v),
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Get, "/torsher/episodes") => {
            let q = query(url);
            let id = q.get("id").map(|s| s.as_str()).unwrap_or("");
            let season = q.get("season").and_then(|s| s.parse::<i64>().ok());
            match torsher::title_episodes_json(id, season) {
                Ok(v) => json_resp(200, v),
                Err(e) => json_resp(400, json!({ "error": e })),
            }
        }
        (Method::Post, "/config") => match read_json_body(&mut req)
            .and_then(|v| serde_json::from_value::<config::Config>(v).map_err(|e| e.to_string()))
            .and_then(config::update)
        {
            Ok(()) => json_resp(200, json!({ "ok": true })),
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/torsher/signup") => match read_json_body(&mut req) {
            Ok(v) => {
                let u = v["username"].as_str().unwrap_or("").trim();
                let p = v["password"].as_str().unwrap_or("");
                match torsher::signup_owner(u, p) {
                    Ok(()) => json_resp(200, json!({ "ok": true })),
                    Err(e) => json_resp(400, json!({ "error": e })),
                }
            }
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/torsher/signin") => match torsher::signin_now() {
            Ok(()) => json_resp(200, json!({ "ok": true })),
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/torsher/logout") => {
            torsher::logout();
            json_resp(200, json!({ "ok": true }))
        }
        (Method::Post, "/torsher/pairing/start") => match torsher::pairing_start_json() {
            Ok(v) => json_resp(200, v),
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Get, "/torsher/pairing/poll") => json_resp(200, torsher::pairing_poll_json()),
        (Method::Post, "/torsher/indexer") => match read_json_body(&mut req) {
            Ok(v) => {
                let name = v["name"].as_str().unwrap_or("").trim();
                let url = v["url"].as_str().unwrap_or("").trim();
                let key = v["apiKey"].as_str().unwrap_or("").trim();
                if name.is_empty() || url.is_empty() {
                    json_resp(400, json!({ "error": "Укажите название и URL индексатора" }))
                } else {
                    match torsher::add_torznab_indexer(name, url, key) {
                        Ok(r) => json_resp(200, json!({ "ok": true, "indexer": r })),
                        Err(e) => json_resp(400, json!({ "error": e })),
                    }
                }
            }
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/youtube/cookies") => match read_json_body(&mut req) {
            Ok(v) => {
                let text = v["content"].as_str().unwrap_or("");
                let p = yt_cookies_path();
                if text.trim().is_empty() {
                    let _ = std::fs::remove_file(&p);
                    json_resp(200, json!({ "ok": true, "deleted": true }))
                } else {
                    match std::fs::write(&p, text) {
                        Ok(()) => json_resp(200, json!({ "ok": true, "bytes": text.len() })),
                        Err(e) => json_resp(500, json!({ "error": format!("Не удалось записать {}: {e}", p.display()) })),
                    }
                }
            }
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Post, "/plex/pin/start") => match plex_proxy::pin_start_json() {
            Ok(v) => json_resp(200, v),
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Get, "/plex/pin/poll") => json_resp(200, plex_proxy::pin_poll_json()),
        _ => json_resp(404, json!({ "error": "unknown endpoint" })),
    };

    let _ = req.respond(resp);
}
