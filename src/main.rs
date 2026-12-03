//! xreal-bridge: lightweight media bridge + Web Admin UI for XREAL One Pro glasses.
//!
//! Connects to official untouched Docker containers (Torsher, Plex) so they can be
//! updated normally, while exposing a single password-protected entry point to the glasses.

mod admin;
mod config;
mod glasses;
mod jac;
mod plex_proxy;
mod torsher;

use std::collections::HashMap;
use std::sync::Arc;
use tiny_http::{Header, Request, Response, Server, StatusCode};

thread_local! {
    static PREFIX: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

pub(crate) fn prefix() -> String {
    PREFIX.with(|p| p.borrow().clone())
}

pub(crate) fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\n' | '\r' | '\t' => o.push(' '),
            _ => o.push(c),
        }
    }
    o
}

pub(crate) fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

pub(crate) fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
}

pub(crate) fn xml(body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{body}").into_bytes())
        .with_header(header("Content-Type", "application/xml; charset=utf-8"))
}

pub(crate) fn error(code: u16, msg: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    xml(format!("<Error message=\"{}\"/>", esc(msg))).with_status_code(StatusCode(code))
}

pub(crate) fn query(url: &str) -> HashMap<String, String> {
    url.split_once('?')
        .map(|(_, q)| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default()
}

fn handle(req: Request) {
    let mut url = req.url().to_string();
    PREFIX.with(|p| p.borrow_mut().clear());

    let path_raw = url.split('?').next().unwrap_or("");

    // Healthcheck & Web Admin Panel (always reachable without /p/<PASSWORD>)
    if path_raw == "/health" {
        let _ = req.respond(
            Response::from_data(b"{\"status\":\"ok\"}\n".to_vec())
                .with_header(header("Content-Type", "application/json")),
        );
        return;
    }
    if path_raw == "/" {
        let _ = req.respond(
            Response::empty(StatusCode(302)).with_header(header("Location", "/admin")),
        );
        return;
    }
    if path_raw == "/admin" || path_raw.starts_with("/admin/") {
        admin::handle(req, &url);
        return;
    }
    if path_raw == "/torznab"
        || path_raw.starts_with("/torznab/")
        || path_raw == "/jac"
        || path_raw.starts_with("/jac/")
    {
        jac::handle(req, &url);
        return;
    }

    // Optional password prefix for glasses endpoints: /p/<PASSWORD>/...
    let pw = config::get().password;
    if !pw.is_empty() {
        let p = format!("/p/{pw}");
        let ok = url
            .strip_prefix(&p)
            .filter(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'));
        match ok {
            Some(rest) => {
                url = if rest.is_empty() {
                    "/".into()
                } else {
                    rest.to_string()
                };
                PREFIX.with(|x| *x.borrow_mut() = p);
            }
            None => {
                let _ = req.respond(error(403, "password"));
                return;
            }
        }
    }

    let path = url.split('?').next().unwrap_or("");
    if path == "/torsher" || path.starts_with("/torsher/") {
        if let Some(addr) = req.remote_addr() {
            glasses::note_http_client(addr.ip());
        }
        let rest = url.strip_prefix("/torsher").unwrap_or("");
        let sub = if rest.is_empty() || rest.starts_with('?') {
            format!("/{rest}")
        } else {
            rest.to_string()
        };
        torsher::handle(req, &sub);
        return;
    }
    if path == "/plex" || path.starts_with("/plex/") {
        if let Some(addr) = req.remote_addr() {
            glasses::note_http_client(addr.ip());
        }
        let rest = url.strip_prefix("/plex").unwrap_or("");
        let sub = if rest.is_empty() || rest.starts_with('?') {
            format!("/{rest}")
        } else {
            rest.to_string()
        };
        plex_proxy::handle(req, &sub);
        return;
    }

    let _ = req.respond(error(404, "not found"));
}

fn main() {
    config::init();
    jac::init();
    glasses::init();
    torsher::init();
    plex_proxy::init();

    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(27300u16);
    let server = Arc::new(Server::http(("0.0.0.0", port)).expect("listen"));
    eprintln!(
        "xreal-bridge on :{port}, admin http://0.0.0.0:{port}/admin, data {}",
        config::data_dir().display()
    );
    for req in server.incoming_requests() {
        std::thread::spawn(move || handle(req));
    }
}
