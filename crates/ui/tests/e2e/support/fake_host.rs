// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! An in-process fake of petard-control's HTTP and WebSocket surface (#980).
//!
//! It listens on an ephemeral `127.0.0.1` port and answers from a fixed route table, so a
//! scenario sees the same responses on every run and needs no docker. `/ws` completes the
//! WebSocket handshake and then stays quiet. Anything without a route gets `404 {}`, and
//! every request is recorded so a scenario can show what the app asked for.
//!
//! The app reaches it through `petard_ui::e2e_support::E2eApp::new`, which puts the URL in the
//! in-memory Connection settings, the same place Settings > Connection writes it. `start`
//! registers the bound address with `e2e_support::register_fake_host`; `E2eApp::new` refuses
//! any other surface.

use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Routes are matched on the path without its query string.
type Routes = HashMap<String, Value>;

pub struct FakeHost {
    addr: SocketAddr,
    routes: Arc<Mutex<Routes>>,
    log: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl FakeHost {
    /// Starts serving `/health`; add the rest with [`FakeHost::route`].
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake host");
        let addr = listener.local_addr().expect("fake host addr");
        petard_ui::e2e_support::register_fake_host(&format!("http://{addr}"));
        let routes = Arc::new(Mutex::new(Routes::new()));
        let log = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (routes, log, stop) = (routes.clone(), log.clone(), stop.clone());
            std::thread::Builder::new()
                .name("e2e-fake-host".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(stream) = stream else { continue };
                        let (routes, log, stop) = (routes.clone(), log.clone(), stop.clone());
                        let _ = std::thread::Builder::new()
                            .name("e2e-fake-conn".into())
                            .spawn(move || serve(stream, &routes, &log, &stop));
                    }
                })
                .expect("spawn fake host");
        }
        let host = Self {
            addr,
            routes,
            log,
            stop,
        };
        host.route(
            "/health",
            serde_json::json!({ "status": "ok", "version": "e2e", "sandbox_backend": "fake" }),
        );
        host
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn route(&self, path: &str, body: Value) {
        self.routes.lock().unwrap().insert(path.to_string(), body);
    }

    /// `METHOD /path?query` of every request so far.
    pub fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl Drop for FakeHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wake the accept loop so it sees `stop`.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

/// A port nothing listens on: bound, then released. Registered like a fake host, since it is
/// an address this test process picked, never a real stack's.
pub fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let url = format!("http://{addr}");
    petard_ui::e2e_support::register_fake_host(&url);
    url
}

fn serve(stream: TcpStream, routes: &Mutex<Routes>, log: &Mutex<Vec<String>>, stop: &AtomicBool) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut peek = [0u8; 8];
    if matches!(stream.peek(&mut peek), Ok(n) if n >= 7 && &peek[..7] == b"GET /ws") {
        log.lock().unwrap().push("WS /ws".into());
        if let Ok(mut ws) = tungstenite::accept(stream) {
            let _ = ws
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(250)));
            // Quiet bus: no events. Hold the socket until the app or the scenario ends.
            while !stop.load(Ordering::Acquire) {
                match ws.read() {
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        }
        return;
    }
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
        }
    }
    let mut body = vec![0u8; content_length.min(1 << 20)];
    let _ = reader.read_exact(&mut body);
    log.lock().unwrap().push(format!("{method} {target}"));
    let path = target.split('?').next().unwrap_or("");
    let found = if method == "GET" {
        routes.lock().unwrap().get(path).cloned()
    } else {
        None
    };
    let (status, payload) = match found {
        Some(v) => ("200 OK", v.to_string()),
        None => ("404 Not Found", "{}".to_string()),
    };
    let mut stream = reader.into_inner();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.flush();
}
