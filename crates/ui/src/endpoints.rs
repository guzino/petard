// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The one place the shell learns where the control surface (and the optional direct-host
//! fallback) live. Pollers build URLs from `current()` on every request, so `configure` takes
//! effect on their next call; the WS bus and status poller also watch `generation()` and
//! reconnect at once when it moves.

use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::{Duration, Instant};

pub const DEFAULT_SURFACE: &str = "http://127.0.0.1:7410";
pub const DEFAULT_HOST: &str = "http://127.0.0.1:7420";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// Normalized `scheme://host:port`, no trailing slash.
    surface: String,
    /// Direct `petard-host` base, only when the fallback is enabled.
    host_fallback: Option<String>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            surface: DEFAULT_SURFACE.into(),
            host_fallback: None,
        }
    }
}

impl Endpoints {
    /// Invalid URLs fall back to the defaults so a bad value can never point the shell nowhere.
    pub fn new(surface: &str, host_fallback: Option<&str>) -> Self {
        let surface = validate(surface)
            .map(|v| v.base)
            .unwrap_or_else(|_| DEFAULT_SURFACE.into());
        let host_fallback = host_fallback.map(|h| {
            validate(h)
                .map(|v| v.base)
                .unwrap_or_else(|_| DEFAULT_HOST.into())
        });
        Self {
            surface,
            host_fallback,
        }
    }

    pub fn surface_base(&self) -> &str {
        &self.surface
    }

    pub fn surface(&self, path: &str) -> String {
        format!("{}{path}", self.surface)
    }

    pub fn ws(&self, path: &str) -> String {
        let base = if let Some(rest) = self.surface.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.surface.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            self.surface.clone()
        };
        format!("{base}{path}")
    }

    pub fn host(&self, path: &str) -> Option<String> {
        self.host_fallback.as_ref().map(|h| format!("{h}{path}"))
    }

    /// `host:port` of the surface, for labels such as `surface 127.0.0.1:7410`.
    pub fn surface_authority(&self) -> &str {
        authority(&self.surface)
    }

    pub fn host_authority(&self) -> Option<&str> {
        self.host_fallback.as_deref().map(authority)
    }

    /// `(source label, url)` pairs to try in order: the surface, then the host when enabled.
    pub fn candidates(&self, surface_path: &str, host_path: &str) -> Vec<(String, String)> {
        let mut out = vec![(
            format!("surface {}", self.surface_authority()),
            self.surface(surface_path),
        )];
        if let (Some(url), Some(auth)) = (self.host(host_path), self.host_authority()) {
            out.push((format!("host {auth}"), url));
        }
        out
    }

    pub fn unreachable_label(&self) -> String {
        match self.host_authority() {
            Some(h) => format!("unreachable ({} / {h})", self.surface_authority()),
            None => format!("unreachable ({})", self.surface_authority()),
        }
    }
}

fn authority(base: &str) -> &str {
    base.split_once("://").map(|(_, a)| a).unwrap_or(base)
}

/// Where the lib tests' pollers and workers point until a test configures something else: a
/// port nothing listens on, so `cargo test -p petard-ui` never reaches a real stack running
/// on the developer's machine (#980).
#[cfg(test)]
pub(crate) const TEST_DEAD_SURFACE: &str = "http://127.0.0.1:9";

static ENDPOINTS: LazyLock<RwLock<Endpoints>> = LazyLock::new(|| {
    #[cfg(test)]
    let initial = Endpoints::new(TEST_DEAD_SURFACE, None);
    #[cfg(not(test))]
    let initial = Endpoints::default();
    RwLock::new(initial)
});
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn current() -> Endpoints {
    ENDPOINTS.read().map(|g| g.clone()).unwrap_or_default()
}

pub fn surface(path: &str) -> String {
    current().surface(path)
}

/// Replaces the endpoints; bumps the generation only when something actually changed.
pub fn configure(next: Endpoints) -> bool {
    let changed = match ENDPOINTS.write() {
        Ok(mut g) if *g != next => {
            *g = next;
            true
        }
        _ => false,
    };
    if changed {
        bump();
    }
    changed
}

/// "Reconnect now": the bus drops its socket and the status poller re-polls immediately.
pub fn bump() -> u64 {
    GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub fn should_reconnect(seen: u64, now: u64) -> bool {
    seen != now
}

/// Sleeps up to `total`, waking early when the generation moves past `seen`.
/// Returns `true` when it woke because of a generation change.
pub fn sleep_unless_changed(total: Duration, seen: u64) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if should_reconnect(seen, generation()) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validated {
    pub base: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    /// False for anything that is not `localhost` or a loopback IP; the UI shows a trust warning.
    pub loopback: bool,
}

/// Accepts `http(s)://host:port` with an optional trailing slash. Paths, queries, credentials
/// and implicit ports are rejected so the value always names exactly one listener.
pub fn validate(raw: &str) -> Result<Validated, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("enter a URL such as http://127.0.0.1:7410".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    let (tls, rest) = if lower.starts_with("http://") {
        (false, &trimmed["http://".len()..])
    } else if lower.starts_with("https://") {
        (true, &trimmed["https://".len()..])
    } else {
        return Err("use http:// or https://".into());
    };
    let rest = rest.trim_end_matches('/');
    if rest.contains(['/', '?', '#']) {
        return Err("give only scheme, host and port (no path)".into());
    }
    if rest.contains('@') {
        return Err("credentials in the URL are not supported".into());
    }

    let (host, port_str) = if let Some(after_bracket) = rest.strip_prefix('[') {
        let (h, tail) = after_bracket
            .split_once(']')
            .ok_or("unclosed [ in IPv6 address")?;
        h.parse::<Ipv6Addr>()
            .map_err(|_| format!("invalid IPv6 address: {h}"))?;
        let port = tail.strip_prefix(':').ok_or("add a port, e.g. :7410")?;
        (h.to_string(), port)
    } else {
        match rest.rsplit_once(':') {
            Some((h, _)) if h.contains(':') => {
                return Err("wrap IPv6 addresses in brackets, e.g. http://[::1]:7410".into());
            }
            Some((h, p)) => (h.to_string(), p),
            None => return Err("add a port, e.g. :7410".into()),
        }
    };
    if host.is_empty() {
        return Err("host is empty".into());
    }
    if !host.contains(':')
        && !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Err(format!("invalid host: {host}"));
    }
    let port: u16 = port_str
        .parse()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("invalid port: {port_str}"))?;

    let host = host.to_ascii_lowercase();
    let loopback = host == "localhost"
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
    let shown_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let scheme = if tls { "https" } else { "http" };
    Ok(Validated {
        base: format!("{scheme}://{shown_host}:{port}"),
        host,
        port,
        tls,
        loopback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_loopback_ipv4_and_ipv6() {
        let v4 = validate("http://127.0.0.1:7410").unwrap();
        assert_eq!(v4.base, "http://127.0.0.1:7410");
        assert!(v4.loopback && !v4.tls);
        let v6 = validate("http://[::1]:7410/").unwrap();
        assert_eq!(v6.base, "http://[::1]:7410");
        assert!(v6.loopback);
        let named = validate(" HTTPS://LocalHost:8443 ").unwrap();
        assert_eq!(named.base, "https://localhost:8443");
        assert!(named.loopback && named.tls);
    }

    #[test]
    fn validate_flags_non_loopback_hosts() {
        let lan = validate("http://10.0.0.5:7410").unwrap();
        assert!(!lan.loopback);
        assert!(!validate("http://petard.lan:7410").unwrap().loopback);
        assert!(!validate("http://[fe80::1]:7410").unwrap().loopback);
    }

    #[test]
    fn validate_rejects_bad_scheme_host_port_and_paths() {
        for bad in [
            "",
            "ftp://127.0.0.1:7410",
            "127.0.0.1:7410",
            "http://:7410",
            "http://127.0.0.1",
            "http://127.0.0.1:",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:7410/api",
            "http://user@127.0.0.1:7410",
            "http://::1:7410",
            "http://[::1]",
            "http://[nope]:7410",
            "http://bad host:7410",
        ] {
            assert!(validate(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn urls_follow_the_configured_surface_and_ws_scheme() {
        let e = Endpoints::new("https://10.0.0.5:9000/", None);
        assert_eq!(e.surface("/health"), "https://10.0.0.5:9000/health");
        assert_eq!(e.ws("/ws"), "wss://10.0.0.5:9000/ws");
        assert_eq!(Endpoints::default().ws("/ws"), "ws://127.0.0.1:7410/ws");
        assert_eq!(
            Endpoints::new("not a url", Some("ftp://x")),
            Endpoints::new(DEFAULT_SURFACE, Some(DEFAULT_HOST))
        );
    }

    #[test]
    fn host_fallback_is_off_by_default_and_never_yields_7420() {
        let e = Endpoints::default();
        assert_eq!(e.host("/status"), None);
        let c = e.candidates("/api/host/status", "/status");
        assert_eq!(c.len(), 1);
        assert!(c.iter().all(|(_, url)| !url.contains(":7420")));
        assert_eq!(e.unreachable_label(), "unreachable (127.0.0.1:7410)");

        let on = Endpoints::new(DEFAULT_SURFACE, Some(DEFAULT_HOST));
        let c = on.candidates("/api/host/status", "/status");
        assert_eq!(
            c[1],
            (
                "host 127.0.0.1:7420".into(),
                "http://127.0.0.1:7420/status".into()
            )
        );
    }

    #[test]
    fn generation_change_requests_reconnect() {
        assert!(!should_reconnect(4, 4));
        assert!(should_reconnect(4, 5));
        let seen = generation();
        let after = bump();
        assert!(after > seen);
        assert!(sleep_unless_changed(Duration::from_secs(5), seen));
    }
}
