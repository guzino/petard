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
//! registers the bound address with `e2e_support::register_fake_host` and dropping the host
//! unregisters it; `E2eApp::new` refuses any other surface, so a URL kept past its host's
//! life cannot reach whatever binds the port next.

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
    accept: Option<std::thread::JoinHandle<()>>,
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
        let accept = {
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
                .expect("spawn fake host")
        };
        let host = Self {
            addr,
            routes,
            log,
            stop,
            accept: Some(accept),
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
        petard_ui::e2e_support::unregister_fake_host(&self.url());
        self.stop.store(true, Ordering::Release);
        // Wake the accept loop so it sees `stop`, then wait for it to close the listener.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// A surface nothing answers on, for as long as the handle lives: its port stays bound (but
/// never listening, so a connection is refused at once) and registered like a fake host, since
/// it is an address this test process picked, never a real stack's. Dropping it unregisters
/// the URL before the port is released, so no one else's listener can be reached through it.
pub struct DeadHost {
    url: String,
    _socket: socket2::Socket,
}

impl DeadHost {
    pub fn url(&self) -> String {
        self.url.clone()
    }
}

impl Drop for DeadHost {
    fn drop(&mut self) {
        petard_ui::e2e_support::unregister_fake_host(&self.url);
    }
}

pub fn dead_url() -> DeadHost {
    use socket2::{Domain, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
    let any: SocketAddr = "127.0.0.1:0".parse().expect("addr");
    socket.bind(&any.into()).expect("bind");
    let addr = socket
        .local_addr()
        .ok()
        .and_then(|a| a.as_socket())
        .expect("bound addr");
    let url = format!("http://{addr}");
    petard_ui::e2e_support::register_fake_host(&url);
    DeadHost {
        url,
        _socket: socket,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::{self, MEDIUM};

    /// Binds `addr` for someone else, retrying while the old socket finishes closing.
    fn rebind(addr: SocketAddr) -> Option<TcpListener> {
        for _ in 0..50 {
            if let Ok(l) = TcpListener::bind(addr) {
                return Some(l);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    #[test]
    fn a_dropped_fake_hosts_url_is_refused_even_when_its_port_is_reused() {
        let _serial = support::serial();
        let host = FakeHost::start();
        let (url, addr) = (host.url(), host.addr);
        drop(host);
        // Someone else's listener on the old port, when the OS lets one bind it.
        let _foreign = rebind(addr);
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let opened = std::panic::catch_unwind(|| support::app_at(MEDIUM, &url));
        std::panic::set_hook(prev);
        let why = match opened {
            Ok(_) => panic!("E2eApp::new accepted {url} after its fake host was dropped"),
            Err(e) => e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default(),
        };
        assert!(
            why.contains("not a fake host this test started"),
            "refused for another reason: {why}"
        );
    }

    #[test]
    fn a_dead_urls_port_stays_reserved_and_refuses_connections_while_in_use() {
        let dead = dead_url();
        let addr: SocketAddr = dead.url().trim_start_matches("http://").parse().unwrap();
        assert!(
            TcpListener::bind(addr).is_err(),
            "{addr} could be bound by another listener while the dead URL is in use"
        );
        assert!(
            TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err(),
            "{addr} accepted a connection"
        );
    }
}
