//! Built-in Web Admin Panel (`/admin` and `/admin/api/...`) for configuring
//! XREAL Bridge, Torsher account/auth/pairing, and Plex proxy live without container restarts.

use crate::{config, header, plex_proxy, torsher};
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
                    "torsher": torsher::status_json(),
                    "plex": plex_proxy::status_json(),
                }
            }),
        ),
        (Method::Get, "/status") => json_resp(
            200,
            json!({
                "torsher": torsher::status_json(),
                "plex": plex_proxy::status_json(),
            }),
        ),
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
        (Method::Post, "/plex/pin/start") => match plex_proxy::pin_start_json() {
            Ok(v) => json_resp(200, v),
            Err(e) => json_resp(400, json!({ "error": e })),
        },
        (Method::Get, "/plex/pin/poll") => json_resp(200, plex_proxy::pin_poll_json()),
        _ => json_resp(404, json!({ "error": "unknown endpoint" })),
    };

    let _ = req.respond(resp);
}
