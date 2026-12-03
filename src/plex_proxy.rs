//! Plex reverse proxy: forwards `/plex/...` from the glasses to the official Plex Media Server
//! container (`PLEX_URL`), so Plex, YouTube, and Torsher all share one port and one password.

use crate::{config, error, header, prefix};
use serde_json::{Value, json};
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;
use tiny_http::{Method, Request, Response, StatusCode};

pub fn base_url() -> String {
    config::get().plex_url
}

fn default_token() -> String {
    config::get().plex_token
}

pub fn enabled() -> bool {
    !base_url().is_empty()
}

pub fn init() {
    if enabled() {
        eprintln!("xreal-bridge/plex: proxy enabled -> {}", base_url());
    }
}

pub fn status_json() -> Value {
    let url = base_url();
    if url.is_empty() {
        return json!({ "configured": false, "reachable": false, "error": "PLEX_URL не задан" });
    }
    let mut target = format!("{url}/identity");
    let tok = default_token();
    if !tok.is_empty() {
        target.push_str(&format!("?X-Plex-Token={tok}"));
    }
    match agent().get(&target).call() {
        Ok(resp) => {
            let st = resp.status().as_u16();
            json!({
                "configured": true,
                "reachable": st == 200,
                "status": st,
                "error": if st == 200 { Value::Null } else { json!(format!("HTTP {st}")) }
            })
        }
        Err(e) => json!({
            "configured": true,
            "reachable": false,
            "error": e.to_string()
        }),
    }
}

fn agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| {
        let cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(45)))
            .build();
        ureq::Agent::new_with_config(cfg)
    })
}

/// Handles all requests under `/plex/...` (with `/plex` already stripped from `sub_url`).
pub fn handle(mut req: Request, sub_url: &str) {
    if !enabled() {
        let _ = req.respond(error(503, "PLEX_URL is not configured"));
        return;
    }

    let mut target = format!("{}{sub_url}", base_url());
    let tok = default_token();
    if !tok.is_empty() && !target.contains("X-Plex-Token=") {
        let sep = if target.contains('?') { '&' } else { '?' };
        target.push(sep);
        target.push_str("X-Plex-Token=");
        target.push_str(&tok);
    }

    let mut fwd_headers: Vec<(String, String)> = Vec::new();
    for h in req.headers() {
        let k = h.field.as_str().as_str();
        if k.eq_ignore_ascii_case("range")
            || k.eq_ignore_ascii_case("accept")
            || k.eq_ignore_ascii_case("content-type")
            || k.to_ascii_lowercase().starts_with("x-plex-")
        {
            fwd_headers.push((k.to_string(), h.value.as_str().to_string()));
        }
    }

    let method = req.method().clone();
    let mut body_bytes = Vec::new();
    if matches!(method, Method::Post | Method::Put) {
        let _ = req.as_reader().take(2 * 1024 * 1024).read_to_end(&mut body_bytes);
    }

    let upstream_res = match method {
        Method::Get => {
            let mut r = agent().get(&target);
            for (k, v) in &fwd_headers {
                r = r.header(k, v);
            }
            r.call()
        }
        Method::Head => {
            let mut r = agent().head(&target);
            for (k, v) in &fwd_headers {
                r = r.header(k, v);
            }
            r.call()
        }
        Method::Delete => {
            let mut r = agent().delete(&target);
            for (k, v) in &fwd_headers {
                r = r.header(k, v);
            }
            r.call()
        }
        Method::Put => {
            let mut r = agent().put(&target);
            for (k, v) in &fwd_headers {
                r = r.header(k, v);
            }
            if body_bytes.is_empty() {
                r.send_empty()
            } else {
                r.send(&body_bytes[..])
            }
        }
        Method::Post => {
            let mut r = agent().post(&target);
            for (k, v) in &fwd_headers {
                r = r.header(k, v);
            }
            if body_bytes.is_empty() {
                r.send_empty()
            } else {
                r.send(&body_bytes[..])
            }
        }
        _ => {
            let _ = req.respond(error(405, "method not allowed"));
            return;
        }
    };

    let resp = match upstream_res {
        Ok(r) => r,
        Err(e) => {
            eprintln!("xreal-bridge/plex {sub_url}: {e}");
            let _ = req.respond(error(502, &e.to_string()));
            return;
        }
    };

    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();

    let path_only = sub_url.split('?').next().unwrap_or("");
    let is_m3u8 = path_only.ends_with(".m3u8")
        || ct.contains("mpegurl")
        || ct.contains("x-mpegURL");

    if is_m3u8 && status == 200 {
        let mut resp = resp;
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        let plex_base = format!("{}/plex", prefix());
        let mut out = String::with_capacity(text.len() + 256);
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed.starts_with('/') {
                out.push_str(&plex_base);
                out.push_str(trimmed);
                out.push('\n');
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }
        let _ = req.respond(
            Response::from_data(out.into_bytes())
                .with_header(header("Content-Type", &ct))
                .with_header(header("Cache-Control", "no-store")),
        );
        return;
    }

    let mut out_headers = vec![header("Content-Type", &ct)];
    for name in ["content-range", "accept-ranges", "cache-control"] {
        if let Some(val) = resp.headers().get(name).and_then(|v| v.to_str().ok()) {
            out_headers.push(header(name, val));
        }
    }
    let len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok());

    let reader = resp.into_body().into_reader();
    let _ = req.respond(Response::new(StatusCode(status), out_headers, reader, len, None));
}
