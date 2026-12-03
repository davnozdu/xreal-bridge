//! Real-time XREAL One Pro glasses discovery (UDP 8766 beacon + passive HTTP tracking)
//! and direct cast-to-glasses playback via launcher control port (TCP 8764) + media port (TCP 8765).

use crate::{config, error, header, torsher};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Response, Server, StatusCode};

pub const CONTROL_PORT: u16 = 8764;
pub const MEDIA_PORT: u16 = 8765;
pub const BEACON_PORT: u16 = 8766;

#[derive(Default)]
struct GlassesState {
    ip: String,
    mode: String,        // "beacon", "direct", "http", "manual"
    last_seen: Option<Instant>,
    beacon_listening: bool,
    media_listening: bool,
    // Active cast session
    session_id: Option<String>,
    playing_title: String,
    phase: i32,
    position_ms: i64,
    duration_ms: i64,
    last_error: String,
}

static STATE: OnceLock<Mutex<GlassesState>> = OnceLock::new();

fn state() -> &'static Mutex<GlassesState> {
    STATE.get_or_init(|| Mutex::new(GlassesState::default()))
}

pub fn init() {
    let saved_ip = config::get().glasses_ip;
    if !saved_ip.is_empty() {
        let mut st = state().lock();
        st.ip = saved_ip;
        st.mode = "manual".into();
    }

    // 1. Background UDP 8766 beacon listener ("XREAL-STREAM/1" / "XREAL-STREAM/1 direct")
    std::thread::spawn(move || {
        match UdpSocket::bind(("0.0.0.0", BEACON_PORT)) {
            Ok(sock) => {
                state().lock().beacon_listening = true;
                eprintln!("xreal-bridge/glasses: listening for UDP beacons on :{BEACON_PORT}");
                let mut buf = [0u8; 256];
                loop {
                    if let Ok((n, src)) = sock.recv_from(&mut buf) {
                        let msg = std::str::from_utf8(&buf[..n]).unwrap_or("").trim();
                        if msg.starts_with("XREAL-STREAM/1") {
                            let ip = src.ip().to_string();
                            let mode = if msg.contains("direct") { "direct" } else { "beacon" };
                            let mut st = state().lock();
                            let changed = st.ip != ip;
                            st.ip = ip.clone();
                            st.mode = mode.to_string();
                            st.last_seen = Some(Instant::now());
                            drop(st);
                            if changed {
                                eprintln!("xreal-bridge/glasses: discovered glasses at {ip} ({mode})");
                                let mut c = config::get();
                                if c.glasses_ip != ip {
                                    c.glasses_ip = ip;
                                    let _ = config::update(c);
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("xreal-bridge/glasses: UDP :{BEACON_PORT} unavailable ({e})");
            }
        }
    });

    // 2. Background HTTP media server on TCP 8765 for `xreal_miniplay`
    std::thread::spawn(move || {
        match Server::http(("0.0.0.0", MEDIA_PORT)) {
            Ok(srv) => {
                state().lock().media_listening = true;
                eprintln!("xreal-bridge/glasses: media server listening on :{MEDIA_PORT}");
                for req in srv.incoming_requests() {
                    std::thread::spawn(move || handle_media_req(req));
                }
            }
            Err(e) => {
                eprintln!("xreal-bridge/glasses: media server :{MEDIA_PORT} unavailable ({e})");
            }
        }
    });
}

fn handle_media_req(req: tiny_http::Request) {
    let url = req.url().to_string();
    if let Some(sid) = url.strip_prefix("/media/") {
        let sid = sid.split('?').next().unwrap_or("");
        match torsher::hls_playlist_with_base(sid, &format!("/hls/{sid}/")) {
            Ok(m3u8) => {
                let _ = req.respond(
                    Response::from_data(m3u8.into_bytes())
                        .with_header(header("Content-Type", "application/vnd.apple.mpegurl"))
                        .with_header(header("Cache-Control", "no-store")),
                );
            }
            Err(e) => {
                let _ = req.respond(error(502, &e));
            }
        }
        return;
    }
    if let Some(rest) = url.strip_prefix("/hls/") {
        if let Some((sid, seg_and_q)) = rest.split_once('/') {
            torsher::serve_hls_segment_public(req, sid, seg_and_q);
            return;
        }
    }
    let _ = req.respond(Response::empty(StatusCode(404)));
}

/// Called passively when glasses hit `/torsher/...` or `/plex/...` over HTTP.
pub fn note_http_client(ip: IpAddr) {
    let ip_s = ip.to_string();
    let mut st = state().lock();
    // Don't overwrite an active UDP beacon IP with a different proxy/NAT IP unless stale
    let beacon_fresh = matches!(st.mode.as_str(), "beacon" | "direct")
        && st.last_seen.map(|t| t.elapsed() < Duration::from_secs(10)).unwrap_or(false);
    if !beacon_fresh {
        st.ip = ip_s;
        st.mode = "http".into();
        st.last_seen = Some(Instant::now());
    }
}

fn probe_control_port(ip: &str) -> bool {
    let Ok(addr) = format!("{ip}:{CONTROL_PORT}").parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(600)).is_ok()
}

/// Active "Find Glasses" button: waits up to 1.2s for a UDP beacon or probes TCP 8764.
pub fn scan_now() -> Value {
    let fresh = {
        let st = state().lock();
        matches!(st.mode.as_str(), "beacon" | "direct")
            && st.last_seen.map(|t| t.elapsed() < Duration::from_secs(3)).unwrap_or(false)
    };
    if !fresh {
        std::thread::sleep(Duration::from_millis(1200));
    }

    let cfg_ip = config::get().glasses_ip;
    let mut candidates = Vec::new();
    if !cfg_ip.is_empty() {
        candidates.push(cfg_ip);
    }
    let cur_ip = state().lock().ip.clone();
    if !cur_ip.is_empty() && !candidates.contains(&cur_ip) {
        candidates.push(cur_ip);
    }
    candidates.push("169.254.1.1".to_string());

    for ip in candidates {
        if probe_control_port(&ip) {
            let mut st = state().lock();
            st.ip = ip.clone();
            if st.mode.is_empty() || st.mode == "manual" {
                st.mode = "tcp".into();
            }
            st.last_seen = Some(Instant::now());
            drop(st);
            let mut c = config::get();
            if c.glasses_ip != ip {
                c.glasses_ip = ip;
                let _ = config::update(c);
            }
            break;
        }
    }

    status_json()
}

pub fn status_json() -> Value {
    let st = state().lock();
    let age_s = st.last_seen.map(|t| t.elapsed().as_secs());
    let online = age_s.map(|s| s <= 15).unwrap_or(false);
    json!({
        "ip": st.ip,
        "online": online,
        "mode": st.mode,
        "lastSeenSec": age_s,
        "controlPort": CONTROL_PORT,
        "mediaPort": MEDIA_PORT,
        "beaconPort": BEACON_PORT,
        "beaconListening": st.beacon_listening,
        "mediaListening": st.media_listening,
        "sessionId": st.session_id,
        "playingTitle": st.playing_title,
        "phase": st.phase,
        "positionMs": st.position_ms,
        "durationMs": st.duration_ms,
        "lastError": st.last_error,
    })
}

fn send_tcp_cmd(ip: &str, cmd: &str) -> Result<String, String> {
    let addr: SocketAddr = format!("{ip}:{CONTROL_PORT}")
        .parse()
        .map_err(|_| format!("Некорректный IP очков: {ip}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| format!("Очки ({ip}:{CONTROL_PORT}) недоступны: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(cmd.as_bytes())
        .map_err(|e| format!("Ошибка отправки команды: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
    Ok(line.trim().to_string())
}

fn make_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let digest = Sha256::digest(format!("xreal-cast-{nanos}").as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_ok_status(reply: &str) -> Option<(i32, i64, i64)> {
    let mut parts = reply.split_whitespace();
    if parts.next()? != "OK" {
        return None;
    }
    let phase = parts.next()?.parse().ok()?;
    let pos = parts.next()?.parse().ok()?;
    let dur = parts.next()?.parse().ok()?;
    Some((phase, pos, dur))
}

/// Starts Torsher torrent playback and immediately casts it to the discovered glasses.
pub fn cast_rating_key(rating_key: &str, title: &str) -> Result<Value, String> {
    let ip = {
        let st = state().lock();
        if !st.ip.is_empty() {
            st.ip.clone()
        } else {
            config::get().glasses_ip
        }
    };
    if ip.is_empty() {
        return Err("Очки не найдены. Нажмите «Найти очки» или укажите их IP.".into());
    }

    // Stop any previous cast session cleanly
    let _ = control("STOP");

    let sid = make_session_id();
    torsher::start_playback_public(&sid, rating_key)?;

    let reply = send_tcp_cmd(&ip, &format!("START {sid} 0 0 0\n"))?;
    if !reply.starts_with("OK") {
        torsher::stop_session_public(&sid);
        return Err(format!("Очки отклонили запуск: {reply}"));
    }

    {
        let mut st = state().lock();
        st.session_id = Some(sid.clone());
        st.playing_title = title.to_string();
        st.phase = 1;
        st.position_ms = 0;
        st.duration_ms = 0;
        st.last_error.clear();
        st.last_seen = Some(Instant::now());
    }

    // Background heartbeat thread (launcher stops playback if no STATUS for 12s)
    let hb_ip = ip.clone();
    let hb_sid = sid.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(4));
        let active = state().lock().session_id.as_deref() == Some(hb_sid.as_str());
        if !active {
            break;
        }
        match send_tcp_cmd(&hb_ip, &format!("STATUS {hb_sid}\n")) {
            Ok(rep) => {
                if let Some((phase, pos, dur)) = parse_ok_status(&rep) {
                    let mut st = state().lock();
                    if st.session_id.as_deref() != Some(hb_sid.as_str()) {
                        break;
                    }
                    st.phase = phase;
                    st.position_ms = pos;
                    st.duration_ms = dur;
                    st.last_seen = Some(Instant::now());
                    // phase >= 4 means ended / stopped / error
                    if phase >= 4 {
                        st.session_id = None;
                        st.playing_title.clear();
                        drop(st);
                        torsher::stop_session_public(&hb_sid);
                        break;
                    }
                } else if rep.starts_with("ERR") {
                    let mut st = state().lock();
                    if st.session_id.as_deref() == Some(hb_sid.as_str()) {
                        st.session_id = None;
                        st.playing_title.clear();
                    }
                    drop(st);
                    torsher::stop_session_public(&hb_sid);
                    break;
                }
            }
            Err(_) => {
                // Keep retrying until user stops or glasses reconnect
            }
        }
    });

    Ok(status_json())
}

pub fn control(op: &str) -> Result<Value, String> {
    let (ip, sid) = {
        let st = state().lock();
        (st.ip.clone(), st.session_id.clone())
    };
    let Some(sid) = sid else {
        return Ok(status_json());
    };
    if !ip.is_empty() {
        let _ = send_tcp_cmd(&ip, &format!("{op} {sid}\n"));
    }
    if op == "STOP" {
        {
            let mut st = state().lock();
            st.session_id = None;
            st.playing_title.clear();
            st.phase = 0;
        }
        torsher::stop_session_public(&sid);
    }
    Ok(status_json())
}
