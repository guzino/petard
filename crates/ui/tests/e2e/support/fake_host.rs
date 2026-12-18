// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! An in-process fake of petard-control's HTTP and WebSocket surface (#980).
//!
//! It listens on an ephemeral `127.0.0.1` port and answers from a fixed route table, so a
//! scenario sees the same responses on every run and needs no docker. `/ws` completes the
//! WebSocket handshake and then stays quiet. Anything without a route gets `404 {}`, and
//! every request is recorded so a scenario can show what the app asked for. A POST route
//! answers from a script of `(status, body)` replies, the last one repeating, and keeps each
//! POST's headers and exact body so a scenario can check what was signed (#986).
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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Routes are matched on the path without its query string.
type Routes = HashMap<String, Value>;

/// POST replies per path, in order; the last one repeats.
type Posts = HashMap<String, Vec<(u16, Value)>>;

/// A POST the fake host received.
#[derive(Debug, Clone)]
pub struct Posted {
    /// The path and query, as sent.
    pub target: String,
    /// Headers by lowercase name.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Posted {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("a JSON body")
    }

    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.get(&name.to_ascii_lowercase()).cloned()
    }
}

#[derive(Default)]
struct State {
    routes: Routes,
    posts: Posts,
    posted: Vec<Posted>,
}

pub struct FakeHost {
    addr: SocketAddr,
    routes: Arc<Mutex<State>>,
    log: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl FakeHost {
    /// Starts serving `/health` and an empty chat in the e2e project (`/api/chat`, which
    /// a real host always answers; the app reports a refused chat poll); add the rest with
    /// [`FakeHost::route`], which also replaces these.
    pub fn start() -> Self {
        let socket = reserve_port();
        socket.listen(128).expect("listen fake host");
        let listener: TcpListener = socket.into();
        let addr = listener.local_addr().expect("fake host addr");
        petard_ui::e2e_support::register_fake_host(&format!("http://{addr}"));
        let routes = Arc::new(Mutex::new(State::default()));
        let log = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let (routes, log, stop) = (routes.clone(), log.clone(), stop.clone());
            std::thread::Builder::new()
                .name("e2e-fake-host".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::Acquire) {
                            if let Ok(s) = &stream {
                                close_without_time_wait(s);
                            }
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
        host.route("/api/chat", crate::support::fixtures::empty_chat());
        host
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn route(&self, path: &str, body: Value) {
        self.routes
            .lock()
            .unwrap()
            .routes
            .insert(path.to_string(), body);
    }

    /// Answers POSTs to `path` with `replies` in order, the last one repeating.
    pub fn script_post(&self, path: &str, replies: Vec<(u16, Value)>) {
        assert!(!replies.is_empty());
        self.routes
            .lock()
            .unwrap()
            .posts
            .insert(path.to_string(), replies);
    }

    /// Every POST so far, in arrival order.
    pub fn posted(&self) -> Vec<Posted> {
        self.routes.lock().unwrap().posted.clone()
    }

    /// Drops the route for `path`: requests for it get 404 again.
    pub fn unroute(&self, path: &str) {
        self.routes.lock().unwrap().routes.remove(path);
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

/// A fresh `127.0.0.1` port, bound and not yet listening. No other socket can bind the same
/// address while this one lives: none of ours sets `SO_REUSEADDR`, and on Windows
/// `SO_EXCLUSIVEADDRUSE` also refuses a second socket that does.
fn reserve_port() -> socket2::Socket {
    use socket2::{Domain, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            setsockopt, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
        };
        let on: i32 = 1;
        // SAFETY: a live socket handle, and a pointer to an i32 of the length passed.
        let rc = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&on as *const i32).cast(),
                std::mem::size_of::<i32>() as i32,
            )
        };
        assert_eq!(
            rc,
            0,
            "SO_EXCLUSIVEADDRUSE: {}",
            std::io::Error::last_os_error()
        );
    }
    let any: SocketAddr = "127.0.0.1:0".parse().expect("addr");
    socket.bind(&any.into()).expect("bind");
    socket
}

/// A `127.0.0.1` port that accepts every connection and resets it unanswered, until dropped.
///
/// It listens rather than only holding the port: with nothing listening, Windows retries a
/// loopback connect for about two seconds, and a listener someone else opened on the port
/// meanwhile (a wildcard bind, which Windows allows next to ours) would take it. A listener
/// of ours on `127.0.0.1` is the more specific bind, so loopback connections always reach it.
struct Sink {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Sink {
    fn start() -> Self {
        let socket = reserve_port();
        socket.listen(128).expect("listen");
        let listener: TcpListener = socket.into();
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("e2e-dead-host".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        if let Ok(s) = &stream {
                            close_without_time_wait(s);
                        }
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                    }
                })
                .expect("spawn dead host")
        };
        Self {
            addr,
            stop,
            accept: Some(accept),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// The surface the app's pollers move to when a scenario's app or host goes away
/// (`e2e_support::set_parking_surface`): a [`Sink`] kept for the life of the test process, so
/// a poller that outlives its scenario only ever meets a closed connection.
pub fn park_pollers() {
    static PARKING: OnceLock<Sink> = OnceLock::new();
    let sink = PARKING.get_or_init(Sink::start);
    petard_ui::e2e_support::set_parking_surface(&sink.url());
}

/// A surface that never answers, for as long as the handle lives: every connection is
/// closed unanswered, so the app sees the sandbox offline at once. It is registered like a
/// fake host, since it is an address this test process picked, never a real stack's.
/// Dropping it unregisters the URL and moves the app's pollers off it before the port is
/// released.
pub struct DeadHost {
    url: String,
    _sink: Sink,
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
    let sink = Sink::start();
    let url = sink.url();
    petard_ui::e2e_support::register_fake_host(&url);
    DeadHost { url, _sink: sink }
}

/// Closes `stream` with a reset, so no `TIME_WAIT` stays on our port after it is released.
///
/// The side that closes a TCP connection first keeps `TIME_WAIT` on its address for a minute,
/// and on Linux that blocks a later bind of the port. The scenario's sockets must leave the port
/// free, so a scenario's port can be bound again to check that nothing still connects to it.
fn close_without_time_wait(stream: &TcpStream) {
    let _ = socket2::SockRef::from(stream).set_linger(Some(Duration::ZERO));
}

fn serve(stream: TcpStream, routes: &Mutex<State>, log: &Mutex<Vec<String>>, stop: &AtomicBool) {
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
            close_without_time_wait(ws.get_ref());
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
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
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
    let found = {
        let mut state = routes.lock().unwrap();
        match method.as_str() {
            "GET" => state.routes.get(path).cloned().map(|v| (200, v)),
            "POST" => {
                state.posted.push(Posted {
                    target: target.clone(),
                    headers,
                    body: body.clone(),
                });
                state.posts.get_mut(path).map(|script| {
                    if script.len() > 1 {
                        script.remove(0)
                    } else {
                        script[0].clone()
                    }
                })
            }
            _ => None,
        }
    };
    let (status, payload) = match found {
        Some((code, v)) => (status_line(code), v.to_string()),
        None => ("404 Not Found".to_string(), "{}".to_string()),
    };
    let mut stream = reader.into_inner();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.flush();
    // `Connection: close`: let the client close first, so its end keeps the `TIME_WAIT`.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut rest = [0u8; 64];
    while matches!(stream.read(&mut rest), Ok(n) if n > 0) {}
    close_without_time_wait(&stream);
}

fn status_line(code: u16) -> String {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        409 => "Conflict",
        _ => "Status",
    };
    format!("{code} {reason}")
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

    /// Someone else's socket on `at`, with or without `SO_REUSEADDR`, that listens.
    fn foreign_socket(at: SocketAddr, reuse: bool) -> std::io::Result<TcpListener> {
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
        if reuse {
            s.set_reuse_address(true)?;
        }
        s.bind(&at.into())?;
        s.listen(16)?;
        Ok(s.into())
    }

    /// Connects to `addr` a few times; then the number of connections `foreign` accepted.
    fn stolen_by(foreign: &TcpListener, addr: SocketAddr) -> usize {
        for _ in 0..5 {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(500));
        }
        foreign.set_nonblocking(true).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        std::iter::from_fn(|| foreign.accept().ok()).count()
    }

    /// No foreign socket on `addr`'s port, loopback or wildcard, plain or `SO_REUSEADDR`,
    /// gets a connection meant for `addr`. Windows lets a wildcard bind share the port; it
    /// must still never take a `127.0.0.1` connection.
    fn assert_port_not_shared(addr: SocketAddr, what: &str) {
        let any = SocketAddr::new("0.0.0.0".parse().unwrap(), addr.port());
        for (at, reuse) in [(addr, false), (addr, true), (any, false), (any, true)] {
            match foreign_socket(at, reuse) {
                Err(_) => {}
                Ok(_) if at == addr => {
                    panic!("{at} (SO_REUSEADDR {reuse}) could be bound while {what} runs")
                }
                Ok(foreign) => assert_eq!(
                    stolen_by(&foreign, addr),
                    0,
                    "{at} (SO_REUSEADDR {reuse}) took connections meant for {what}"
                ),
            }
        }
    }

    #[test]
    fn a_dead_urls_port_is_held_and_answers_nothing_while_in_use() {
        let dead = dead_url();
        let addr: SocketAddr = dead.url().trim_start_matches("http://").parse().unwrap();
        assert_port_not_shared(addr, "the dead host");
        // The sink resets each connection as soon as it accepts it, so on Linux the reset can
        // surface at any step: at connect (it can land before `connect_timeout` reads the
        // socket's error after its poll), at `set_read_timeout`, at the write or at the read.
        // A reset at any of them still proves the port is held: the handshake completed and
        // the connection was then reset unanswered. A port with no listener refuses the SYN
        // instead (`ConnectionRefused`), which stays a failure, as does any other error.
        let reset = |e: &std::io::Error| e.kind() == std::io::ErrorKind::ConnectionReset;
        let mut c = match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            Ok(c) => c,
            Err(e) if reset(&e) => return,
            Err(e) => panic!("connect to the dead host failed: {e}"),
        };
        match c.set_read_timeout(Some(Duration::from_secs(2))) {
            Ok(()) => {}
            Err(e) if reset(&e) => return,
            Err(e) => panic!("set_read_timeout on the dead host's connection failed: {e}"),
        }
        // A write after the reset may also fail with a broken pipe; either way nothing came
        // back, which the read below checks.
        let _ = c.write_all(b"GET /health HTTP/1.1\r\n\r\n");
        let mut buf = [0u8; 16];
        assert!(
            matches!(c.read(&mut buf), Ok(0) | Err(_)),
            "the dead host answered"
        );
    }

    #[test]
    fn a_fake_hosts_port_cannot_be_shared_while_it_runs() {
        let host = FakeHost::start();
        assert_port_not_shared(host.addr, "the fake host");
    }

    /// Counts the connections a foreign listener on `at` accepts in `window`; `None` if the port
    /// can't be bound again within about 3 s.
    ///
    /// On Linux the listener sets `SO_REUSEADDR`, so a stray `TIME_WAIT` on the released port
    /// doesn't block the rebind (the fake hosts reset their connections so they leave none).
    /// That proves no less: Linux still refuses the bind while any other socket listens on or is
    /// bound to the port. Windows keeps a plain bind, because there `SO_REUSEADDR` could share a
    /// port that is still in use.
    fn connections_to(at: SocketAddr, window: Duration) -> Option<usize> {
        let listener = (0..60).find_map(|_| {
            foreign_socket(at, cfg!(not(windows)))
                .map_err(|_| std::thread::sleep(Duration::from_millis(50)))
                .ok()
        })?;
        listener.set_nonblocking(true).unwrap();
        let (mut n, mut keep) = (0, Vec::new());
        let start = std::time::Instant::now();
        while start.elapsed() < window {
            if let Ok((c, _)) = listener.accept() {
                n += 1;

                keep.push(c);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(n)
    }

    /// Runs a scenario against a live fake host or a dead URL, ends it, then listens on the
    /// port it used: `None` if that port couldn't be bound again, else the connections it got.
    fn connections_after_scenario(live: bool) -> (String, Option<usize>) {
        let (url, holder): (String, Box<dyn std::any::Any>) = if live {
            let host = FakeHost::start();
            host.route("/api/host/status", crate::support::fixtures::host_status(0));
            (host.url(), Box::new(host))
        } else {
            let dead = dead_url();
            (dead.url(), Box::new(dead))
        };
        let mut h = support::app_at(MEDIUM, &url);
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            h.step();
            std::thread::sleep(Duration::from_millis(15));
        }
        // The order a scenario's locals drop in: the harness, then the host.
        drop(h);
        drop(holder);
        let addr: SocketAddr = url.trim_start_matches("http://").parse().unwrap();
        (url, connections_to(addr, Duration::from_secs(4)))
    }

    /// Both the live and the dead case must be checked. A port taken by some other socket in
    /// the meantime can't be checked, so that case runs again on a new port, up to 4 times.
    #[test]
    fn pollers_never_reach_a_released_port_after_the_scenario_ends() {
        let _serial = support::serial();
        for live in [true, false] {
            let checked = (0..4).find_map(|_| {
                let (url, n) = connections_after_scenario(live);
                let n = n?;
                assert_eq!(
                    n, 0,
                    "{url} (live host {live}): pollers reached the released port"
                );
                Some(url)
            });
            assert!(
                checked.is_some(),
                "live host {live}: no released port could be bound again in 4 scenarios"
            );
        }
    }
}
