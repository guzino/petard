// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Where host code reads environment variables that carry credentials or select tools.
//!
//! Production always uses `EnvSource::process()`, which reads the real process
//! environment. Tests build an overlay instead, so they never call `std::env::set_var`
//! or `remove_var`: cargo runs tests on parallel threads that share one environment,
//! and a test that mutates it races every other test that reads it (#536).

#[cfg(test)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::OnceLock;
#[cfg(test)]
use std::sync::{Arc, Mutex, PoisonError};

/// The secrets [`seal_process_secrets`] took out of the process environment (#772).
static SEALED: OnceLock<Vec<(String, String)>> = OnceLock::new();

/// Take every secret-named variable out of petard-host's environment, keeping the values
/// for [`EnvSource::var`], so no child (terminal, build, test, run_binary, git) inherits
/// one. Call it first thing in `main`. Returns how many it took.
pub(crate) fn seal_process_secrets() -> usize {
    let taken = crate::sandbox_env::take_secrets_from_own_env();
    let count = taken.len();
    let _ = SEALED.set(taken);
    count
}

/// The proxy variables petard-host's own outbound traffic honours, in lookup order for
/// each kind (the lowercase spelling first, as curl does).
const PROXY_VARS: [(&str, [&str; 2]); 4] = [
    ("https", ["https_proxy", "HTTPS_PROXY"]),
    ("http", ["http_proxy", "HTTP_PROXY"]),
    ("all", ["all_proxy", "ALL_PROXY"]),
    ("no", ["no_proxy", "NO_PROXY"]),
];

/// `(name, value)` for every proxy variable set in `env`, sealed ones included. A proxy
/// URL with a password is sealed out of the process environment (#772), so a child that
/// needs the proxy (a project clone's git) gets these set on its own `Command`.
pub(crate) fn proxy_env(env: &EnvSource) -> Vec<(&'static str, String)> {
    PROXY_VARS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .filter_map(|name| Some((*name, env.var(name).filter(|v| !v.trim().is_empty())?)))
        .collect()
}

/// A `reqwest` client builder for petard-host's own outbound HTTP (model provider,
/// GitHub, web_fetch). reqwest reads proxies from the process environment by itself, but
/// a proxy URL with a password is sealed out of it (#772), so the proxies are set here
/// from `EnvSource`, which still holds them.
pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    with_proxies(reqwest::Client::builder(), &EnvSource::process())
}

/// `builder` with the proxies `env` names. Without any, reqwest keeps its own lookup of
/// the (unsealed) process environment.
pub(crate) fn with_proxies(
    mut builder: reqwest::ClientBuilder,
    env: &EnvSource,
) -> reqwest::ClientBuilder {
    let first = |names: &[&str; 2]| {
        names
            .iter()
            .find_map(|name| env.var(name))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let no_proxy = first(&PROXY_VARS[3].1).and_then(|v| reqwest::NoProxy::from_string(&v));
    for (kind, names) in &PROXY_VARS[..3] {
        let Some(url) = first(names) else { continue };
        let proxy = match *kind {
            "https" => reqwest::Proxy::https(&url),
            "http" => reqwest::Proxy::http(&url),
            _ => reqwest::Proxy::all(&url),
        };
        match proxy {
            Ok(proxy) => builder = builder.proxy(proxy.no_proxy(no_proxy.clone())),
            Err(_) => tracing::warn!("ignoring an unparsable {kind} proxy setting"),
        }
    }
    builder
}

fn sealed(key: &str) -> Option<String> {
    SEALED
        .get()?
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

#[cfg(test)]
type Overlay = Arc<Mutex<BTreeMap<String, Option<String>>>>;

#[derive(Clone, Default)]
pub(crate) struct EnvSource {
    /// Test-only values layered over the process environment. `None` hides a variable.
    #[cfg(test)]
    overlay: Option<Overlay>,
}

impl EnvSource {
    /// The real process environment.
    pub(crate) fn process() -> Self {
        Self::default()
    }

    /// Like `std::env::var(key).ok()`, and also sees the secrets
    /// [`seal_process_secrets`] took out of the process environment.
    pub(crate) fn var(&self, key: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(overlay) = &self.overlay {
            let map = overlay.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(value) = map.get(key) {
                return value.clone();
            }
        }
        std::env::var(key).ok().or_else(|| sealed(key))
    }

    /// Every variable a child would inherit from this environment: the process
    /// environment, with a test overlay applied. Sealed secrets are not in it.
    pub(crate) fn vars(&self) -> Vec<(OsString, OsString)> {
        #[allow(unused_mut)]
        let mut vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        #[cfg(test)]
        if let Some(overlay) = &self.overlay {
            let map = overlay.lock().unwrap_or_else(PoisonError::into_inner);
            vars.retain(|(name, _)| {
                name.to_str()
                    .is_none_or(|name| !map.keys().any(|key| key.eq_ignore_ascii_case(name)))
            });
            vars.extend(
                map.iter()
                    .filter_map(|(k, v)| v.as_ref().map(|v| (k.into(), v.into()))),
            );
        }
        vars
    }
}

#[cfg(test)]
impl EnvSource {
    /// The process environment with `vars` layered over it. Clones share the overlay,
    /// so a later `set` or `remove` is seen by every holder.
    pub(crate) fn overlay(vars: &[(&str, Option<&str>)]) -> Self {
        let map = vars
            .iter()
            .map(|(key, value)| (key.to_string(), value.map(str::to_string)))
            .collect();
        Self {
            overlay: Some(Arc::new(Mutex::new(map))),
        }
    }

    pub(crate) fn set(&self, key: &str, value: &str) {
        self.put(key, Some(value.to_string()));
    }

    pub(crate) fn remove(&self, key: &str) {
        self.put(key, None);
    }

    fn put(&self, key: &str, value: Option<String>) {
        let overlay = self
            .overlay
            .as_ref()
            .expect("set/remove need an overlay EnvSource");
        overlay
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-shot HTTP proxy on loopback: answers 200 and hands back the request head.
    fn fake_proxy() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let _ = conn
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            String::from_utf8_lossy(&head).to_lowercase()
        });
        (addr, handle)
    }

    fn proxy_overlay(set: &[(&str, String)]) -> EnvSource {
        let names = [
            "http_proxy",
            "HTTP_PROXY",
            "https_proxy",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "no_proxy",
            "NO_PROXY",
        ];
        let vars: Vec<(&str, Option<&str>)> = names
            .iter()
            .map(|name| {
                let value = set.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
                (*name, value)
            })
            .collect();
        EnvSource::overlay(&vars)
    }

    /// #772: a proxy URL with a password is sealed out of petard-host's environment, so
    /// reqwest no longer finds it there; the client builder sets it from EnvSource, and the
    /// request goes through the proxy with its credentials. A scheme-less ALL_PROXY works.
    #[tokio::test]
    async fn outbound_http_uses_the_sealed_proxy_and_its_credentials() {
        for (name, userinfo, basic) in [
            ("HTTP_PROXY", "http://user:pw-772@", "dxnlcjpwdy03nzi="),
            (
                "ALL_PROXY",
                "user:allproxy-772@",
                "dxnlcjphbgxwcm94es03nzi=",
            ),
        ] {
            let (addr, proxy) = fake_proxy();
            let env = proxy_overlay(&[(name, format!("{userinfo}{addr}"))]);
            let client = with_proxies(reqwest::Client::builder(), &env)
                .build()
                .unwrap();
            let response = client
                .get("http://petard-proxy-probe.invalid/path")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{name}");
            let head = proxy.join().unwrap();
            assert!(
                head.starts_with("get http://petard-proxy-probe.invalid/path http/1.1"),
                "{name}: {head}"
            );
            assert!(
                head.contains(&format!("proxy-authorization: basic {basic}")),
                "{name}: {head}"
            );
            let git = proxy_env(&env);
            assert!(
                git.iter().any(|(n, v)| *n == name && v.contains(&addr)),
                "{git:?}"
            );
        }
    }

    #[test]
    fn overlay_hides_and_sets_without_touching_the_process_env() {
        let before = std::env::var("PATH").ok();
        let env = EnvSource::overlay(&[("PETARD_ENV_SOURCE_PROBE", Some("x"))]);
        assert_eq!(env.var("PETARD_ENV_SOURCE_PROBE").as_deref(), Some("x"));
        assert!(std::env::var("PETARD_ENV_SOURCE_PROBE").is_err());
        let shared = env.clone();
        shared.remove("PATH");
        assert!(env.var("PATH").is_none());
        assert_eq!(std::env::var("PATH").ok(), before);
        env.set("PATH", "/nowhere");
        assert_eq!(shared.var("PATH").as_deref(), Some("/nowhere"));
        assert_eq!(EnvSource::process().var("PATH"), before);
    }
}
