// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Which environment variables reach a command the agent runs in the sandbox (#772).
//!
//! One policy for petard-control (`continue {trigger}`) and petard-host (`terminal`):
//! petard-host includes this file with `#[path]`, so both build the same environment.
//!
//! - [`for_agent_command`]: a `terminal` command or a trigger gets only the variables a
//!   build, test or debugging shell needs ([`is_allowed`]: `PATH`, `HOME`, locale,
//!   terminal, temp dirs, the C/C++, Rust, Go, Node and Python toolchain variables,
//!   proxies, sanitizer options), and never a secret-named one ([`is_secret`]), even an
//!   allowed one such as `CARGO_REGISTRY_TOKEN`. Everything else, the Petard
//!   configuration included, is left out.
//! - [`take_secrets_from_own_env`]: both daemons remove every secret-named variable from
//!   their own environment at startup, after reading what they need, so no other child
//!   (`run_binary`, the build and test tools, a debugger `launch`, git) inherits one.
//! - [`deny_same_uid_inspection`]: the agent's shell runs as the daemons' own uid, so it
//!   could read `/proc/<pid>/environ` (the environment the daemon started with, which
//!   removing a variable does not change) and `/proc/<pid>/mem`. A non-dumpable process
//!   makes those files root-owned and refuses `ptrace` from the same uid.

use std::ffi::OsString;

/// Variables a sandbox command keeps, matched case-insensitively (Windows names are).
const ALLOWED: &[&str] = &[
    // Shell, user and terminal.
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "HOSTNAME",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "FORCE_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "EDITOR",
    "PAGER",
    // C and C++ toolchains, make, pkg-config, the dynamic linker.
    "CC",
    "CXX",
    "CPP",
    "AR",
    "AS",
    "LD",
    "NM",
    "RANLIB",
    "STRIP",
    "OBJCOPY",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "LDLIBS",
    "MAKE",
    "MAKEFLAGS",
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "LIBRARY_PATH",
    "LD_LIBRARY_PATH",
    "PKG_CONFIG_PATH",
    "PKG_CONFIG_LIBDIR",
    "PKG_CONFIG_SYSROOT_DIR",
    "CMAKE_GENERATOR",
    "SOURCE_DATE_EPOCH",
    "DEBUGINFOD_URLS",
    // Sanitizer runtime options.
    "ASAN_OPTIONS",
    "UBSAN_OPTIONS",
    "LSAN_OPTIONS",
    "TSAN_OPTIONS",
    "MSAN_OPTIONS",
    // Go (the image sets GOCACHE, GOPATH, GOTOOLCHAIN; the strong overlay GOPROXY).
    "GOROOT",
    "GOPATH",
    "GOCACHE",
    "GOMODCACHE",
    "GOTOOLCHAIN",
    "GOPROXY",
    "GOFLAGS",
    "GOOS",
    "GOARCH",
    "GOAMD64",
    "GOPRIVATE",
    "GONOPROXY",
    "GONOSUMDB",
    "GOSUMDB",
    "GOINSECURE",
    "GOWORK",
    "GOENV",
    "GOTMPDIR",
    "GODEBUG",
    "GOEXPERIMENT",
    "GOMAXPROCS",
    "GOGC",
    "GOTRACEBACK",
    "GO111MODULE",
    // Node, Python, Java.
    "NODE_PATH",
    "NODE_OPTIONS",
    "PIP_CACHE_DIR",
    "PIP_FIND_LINKS",
    "PYTHONPATH",
    "VIRTUAL_ENV",
    "JAVA_HOME",
    "CMAKE_PREFIX_PATH",
    // git identity and transport. GIT_SSH_COMMAND and GIT_CONFIG_* are credential
    // carriers (see CREDENTIAL_CARRIERS), not allowed.
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "GIT_SSL_CAINFO",
    "SSH_AUTH_SOCK",
    // Compiler caches: only the local settings. Remote backends (SCCACHE_REDIS,
    // SCCACHE_AZURE_CONNECTION_STRING, CCACHE_REMOTE_STORAGE, ...) carry credentials.
    "SCCACHE_DIR",
    "SCCACHE_CACHE_SIZE",
    "SCCACHE_IDLE_TIMEOUT",
    "SCCACHE_LOG",
    "SCCACHE_ERROR_LOG",
    "SCCACHE_DIRECT",
    "SCCACHE_NO_DAEMON",
    "SCCACHE_SERVER_PORT",
    "SCCACHE_START_SERVER",
    "SCCACHE_CONF",
    "SCCACHE_RECACHE",
    "SCCACHE_CACHE_MULTIARCH",
    "SCCACHE_IGNORE_SERVER_IO_ERROR",
    "CCACHE_DIR",
    "CCACHE_MAXSIZE",
    "CCACHE_BASEDIR",
    "CCACHE_COMPILERCHECK",
    "CCACHE_SLOPPINESS",
    "CCACHE_NOHASHDIR",
    "CCACHE_TEMPDIR",
    "CCACHE_LOGFILE",
    "CCACHE_DISABLE",
    "CCACHE_CONFIGPATH",
    "CCACHE_UMASK",
    // XDG base directories (paths only).
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
    // Network: proxies and CA bundles.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    // Windows, where petard-host also runs: what `cmd` and toolchains expect.
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "SYSTEMDRIVE",
    "USERPROFILE",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "OS",
];

/// Prefixes a sandbox command keeps: locale categories, cargo and rustup (`CARGO_HOME`,
/// `RUSTUP_HOME`, `CARGO_TERM_COLOR`, ...), rustc (`RUSTFLAGS`, `RUST_BACKTRACE`,
/// `RUSTC_WRAPPER`, ...), cgo and npm's config. A credential among them is caught by
/// [`is_secret`] or by its URL userinfo ([`has_url_userinfo`]).
const ALLOWED_PREFIXES: &[&str] = &["LC_", "CARGO_", "RUST", "CGO_", "NPM_CONFIG_"];

/// Suffixes a sandbox command keeps (`ASAN_SYMBOLIZER_PATH`, `LLVM_SYMBOLIZER_PATH`).
const ALLOWED_SUFFIXES: &[&str] = &["_SYMBOLIZER_PATH"];

/// Secrets the daemons are given by name (compose files, docs).
const KNOWN_SECRETS: &[&str] = &[
    "PETARD_HOST_TOKEN",
    "PETARD_MODEL_API_KEY",
    "OPENAI_API_KEY",
    "XAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "ANTHROPIC_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "PETARD_GITHUB_TOKEN",
    "PETARD_GITHUB_APP_PRIVATE_KEY",
    "PETARD_GIT_PASS",
    "NPM_CONFIG__AUTH",
    "NPM_CONFIG__AUTHTOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
];

/// Variables whose names look harmless but whose values commonly carry a credential: a
/// password in an index or cache URL, an `http.extraHeader` in git config from the
/// environment, `sshpass -p` in an ssh command, an Azure connection string. Treated as
/// secrets everywhere: kept out of agent commands, removed from the daemons' own
/// environment (so targets do not inherit them) and from the entrypoint's.
const CREDENTIAL_CARRIERS: &[&str] = &[
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SCCACHE_REDIS",
    "SCCACHE_REDIS_ENDPOINT",
    "SCCACHE_REDIS_CLUSTER_ENDPOINTS",
    "SCCACHE_MEMCACHED",
    "SCCACHE_MEMCACHED_ENDPOINT",
    "SCCACHE_AZURE_CONNECTION_STRING",
    "SCCACHE_WEBDAV_ENDPOINT",
    "SCCACHE_GCS_CREDENTIALS_URL",
    "CCACHE_REMOTE_STORAGE",
    "CCACHE_SECONDARY_STORAGE",
];

/// Prefixes of credential carriers: `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` /
/// `GIT_CONFIG_VALUE_n` / `GIT_CONFIG_PARAMETERS` can set `http.extraHeader`.
const CREDENTIAL_CARRIER_PREFIXES: &[&str] = &["GIT_CONFIG_"];

/// Any variable whose name ends in one of these is treated as a secret.
const SECRET_SUFFIXES: &[&str] = &[
    "_TOKEN",
    "_KEY",
    "_SECRET",
    "_PASSWORD",
    "_PASSWD",
    "_PASS",
    "_CREDENTIALS",
    "_AUTHTOKEN",
    // npm per-registry auth from the environment: `NPM_CONFIG_//registry/:_auth`
    // (`:_password` and `:_authToken` end in `_PASSWORD` / `_AUTHTOKEN` already).
    ":_AUTH",
];

/// True for a variable that carries a credential: a known secret, a known credential
/// carrier (`PIP_INDEX_URL`, `GIT_CONFIG_*`, `GIT_SSH_COMMAND`, `SCCACHE_REDIS`, ...), or a
/// name ending in `_TOKEN`, `_KEY`, `_SECRET`, `_PASSWORD`, `_PASSWD`, `_PASS`,
/// `_CREDENTIALS` or `_AUTHTOKEN` (case-insensitive). `PETARD_WORKER_MAX_CONTEXT_TOKENS`
/// is not one. `scripts/entrypoint.sh` applies the same rule.
pub fn is_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    KNOWN_SECRETS.contains(&upper.as_str())
        || CREDENTIAL_CARRIERS.contains(&upper.as_str())
        || CREDENTIAL_CARRIER_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        || SECRET_SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

/// The separators the userinfo rules split on: space, `\t`, `\n`, `\r`, `\v` and `\f`
/// only. `scripts/entrypoint.sh` uses this exact set (not `[[:space:]]` or
/// `char::is_whitespace`, which depend on the locale or count Unicode spaces), so the two
/// sides agree byte for byte; a no-break or ideographic space is not a separator.
fn is_ascii_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0B' | '\x0C')
}

/// True when `value` holds a URL with userinfo (`scheme://user:password@host`), the way a
/// proxy or index URL carries a password. An agent command never gets such a value.
///
/// An authority starts after a `//` that begins the value, follows a scheme's `:`, or
/// follows a separator (space, `\t`, `\n`, `\r`, `\v`, `\f`, `,`, `;`, `|`, `=`), so the
/// scheme-relative `//user:pw@host` counts too; a `//` inside a path, or after a quote or
/// bracket (`"//u:p@h"`, `[//u:p@h]`), does not. The authority ends at `/`, `?`, `#` or a
/// separator space.
pub fn has_url_userinfo(value: &str) -> bool {
    value.match_indices("//").any(|(at, _)| {
        let starts_authority = value[..at]
            .chars()
            .next_back()
            .is_none_or(|c| is_ascii_space(c) || matches!(c, ':' | ',' | ';' | '|' | '='));
        starts_authority
            && value[at + 2..]
                .split(|c: char| c == '/' || c == '?' || c == '#' || is_ascii_space(c))
                .next()
                .unwrap_or("")
                .contains('@')
    })
}

/// Variables that name a proxy or module mirror without a scheme being required: every
/// `*_PROXY` (any case), and Go's module settings, where `GOPROXY=user:pw@host` is sent
/// as `https://user:pw@host`.
fn is_proxy_like(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_PROXY")
        || matches!(
            upper.as_str(),
            "GOPROXY" | "GONOPROXY" | "GOPRIVATE" | "GONOSUMDB" | "GOSUMDB"
        )
}

/// True when the value of variable `name` carries userinfo: a URL with userinfo where
/// [`has_url_userinfo`] finds an authority (it counts `ssh://git@host` and
/// `//user:pw@host` too), or, for a `*_PROXY` variable (any case; `ALL_PROXY`, `NO_PROXY`
/// lists included) or Go's `GOPROXY` / `GONOPROXY` / `GOPRIVATE` / `GONOSUMDB` /
/// `GOSUMDB`, an `@` in the authority of any entry separated by `,`, `|` or a separator
/// space (space, `\t`, `\n`, `\r`, `\v`, `\f`) even without a scheme, as curl accepts
/// `user:pw@proxy:3128`. `scripts/entrypoint.sh` applies the same rule.
pub fn carries_userinfo(name: &str, value: &str) -> bool {
    if has_url_userinfo(value) {
        return true;
    }
    if !is_proxy_like(name) {
        return false;
    }
    value
        .split(|c: char| c == ',' || c == '|' || is_ascii_space(c))
        .any(|item| {
            let item = item.find("://").map_or(item, |at| &item[at + 3..]);
            let item = item.strip_prefix("//").unwrap_or(item);
            item.split(['/', '?', '#'])
                .next()
                .unwrap_or("")
                .contains('@')
        })
}

/// True for a variable a sandbox command may see, before the secret check.
pub fn is_allowed(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ALLOWED.contains(&upper.as_str())
        || ALLOWED_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        || ALLOWED_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
}

/// `vars` cut down to what a sandbox command gets: allowed, not secret, and no URL with
/// userinfo in the value (an `HTTPS_PROXY=http://user:pw@proxy` is dropped). A name that
/// is not UTF-8 is dropped. Use it with `env_clear()`, so the child sees these and
/// nothing else.
pub fn for_agent_command(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter(|(name, value)| {
            name.to_str()
                .is_some_and(|name| is_allowed(name) && !is_secret(name))
                && !carries_userinfo(&name.to_string_lossy(), &value.to_string_lossy())
        })
        .collect()
}

/// Remove every secret-named variable, credential carrier and value carrying userinfo
/// ([`carries_userinfo`]: a proxy, registry, index or database URL with a password) from
/// this process's environment and return them, so the process keeps the values but no
/// child it starts inherits one. A daemon that needs one of them (petard-host's proxy
/// settings) reads it from what this returns and hands it to that one client or command.
/// Call it first thing in `main`, before any other thread reads the environment.
pub fn take_secrets_from_own_env() -> Vec<(String, String)> {
    let secrets: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(name, value)| {
            name.to_str().is_some_and(|name| {
                is_secret(name) || carries_userinfo(name, &value.to_string_lossy())
            })
        })
        .collect();
    let mut taken = Vec::with_capacity(secrets.len());
    for (name, value) in secrets {
        std::env::remove_var(&name);
        if let (Ok(name), Ok(value)) = (name.into_string(), value.into_string()) {
            taken.push((name, value));
        }
    }
    taken
}

/// Mark this process non-dumpable, so a process of the same uid (the agent's shell) can
/// read neither `/proc/<pid>/environ` nor `/proc/<pid>/mem` and cannot `ptrace` it. The
/// process itself still reads its own `/proc/self`, and still traces its children: a
/// program it starts is dumpable again after `execve`. A no-op off Linux.
pub fn deny_same_uid_inspection() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        const PR_SET_DUMPABLE: i32 = 4;
        extern "C" {
            fn prctl(option: i32, ...) -> i32;
        }
        // SAFETY: PR_SET_DUMPABLE takes one integer argument and changes only this
        // process's dumpable flag.
        if unsafe { prctl(PR_SET_DUMPABLE, 0u64) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    #[test]
    fn secrets_are_named_by_list_and_by_suffix() {
        for name in [
            "PETARD_HOST_TOKEN",
            "PETARD_MODEL_API_KEY",
            "OPENAI_API_KEY",
            "XAI_API_KEY",
            "OPENROUTER_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "PETARD_GITHUB_TOKEN",
            "PETARD_GITHUB_APP_PRIVATE_KEY",
            "CARGO_REGISTRY_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "SOME_SECRET",
            "DB_PASSWORD",
            "PETARD_GIT_PASS",
            "aws_session_token",
            "NPM_CONFIG__AUTHTOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "PIP_INDEX_URL",
            "PIP_EXTRA_INDEX_URL",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_PARAMETERS",
            "GIT_SSH_COMMAND",
            "SCCACHE_REDIS",
            "SCCACHE_AZURE_CONNECTION_STRING",
            "CCACHE_REMOTE_STORAGE",
        ] {
            assert!(is_secret(name), "{name} is a secret");
        }
        for name in [
            "PATH",
            "PETARD_WORKER_MAX_CONTEXT_TOKENS",
            "PETARD_HOST_URL",
            "KEYBOARD",
            "CARGO_HOME",
        ] {
            assert!(!is_secret(name), "{name} is not a secret");
        }
    }

    #[test]
    fn an_agent_command_keeps_the_toolchain_and_loses_secrets_and_petard_config() {
        let kept = for_agent_command(os(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/home/petard"),
            ("LANG", "C.UTF-8"),
            ("LC_ALL", "C"),
            ("TERM", "xterm"),
            ("TMPDIR", "/workspace/.petard/tmp"),
            ("CARGO_HOME", "/workspace/.cargo"),
            ("RUSTUP_HOME", "/usr/local/rustup"),
            ("RUSTFLAGS", "-g"),
            ("CARGO_BUILD_JOBS", "4"),
            ("GOCACHE", "/workspace/.gocache"),
            ("NPM_CONFIG_CACHE", "/workspace/.npm"),
            ("PIP_CACHE_DIR", "/workspace/.pip"),
            ("CC", "gcc"),
            ("GIT_AUTHOR_NAME", "A"),
            ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
            ("ASAN_SYMBOLIZER_PATH", "/usr/bin/llvm-symbolizer"),
            ("XDG_CACHE_HOME", "/workspace/.cache"),
            ("SCCACHE_DIR", "/workspace/.sccache"),
            ("PETARD_HOST_TOKEN", "host-secret"),
            ("SCCACHE_REDIS_PASSWORD", "redis-secret"),
            ("PIP_INDEX_URL", "https://u:p@example/simple"),
            ("GIT_CONFIG_VALUE_0", "Authorization: bearer x"),
            ("SCCACHE_REDIS", "redis://:pw@cache:6379"),
            ("GIT_SSH_COMMAND", "sshpass -p pw ssh"),
            ("HTTPS_PROXY", "http://user:pw@proxy:3128"),
            ("HTTP_PROXY", "http://proxy:3128"),
            ("PETARD_MODEL_API_KEY", "model-secret"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("GOOGLE_API_KEY", "g-secret"),
            ("GITHUB_TOKEN", "ghp_secret"),
            ("CARGO_REGISTRY_TOKEN", "crates-secret"),
            ("RUST_SECRET", "rust-secret"),
            ("PETARD_HOST_URL", "http://127.0.0.1:7420"),
            ("PETARD_SANDBOX", "docker"),
            ("RUST_LOG", "petard_control=info"),
            ("UNRELATED", "x"),
        ]));
        let names: Vec<&str> = kept.iter().map(|(k, _)| k.to_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "PATH",
                "HOME",
                "LANG",
                "LC_ALL",
                "TERM",
                "TMPDIR",
                "CARGO_HOME",
                "RUSTUP_HOME",
                "RUSTFLAGS",
                "CARGO_BUILD_JOBS",
                "GOCACHE",
                "NPM_CONFIG_CACHE",
                "PIP_CACHE_DIR",
                "CC",
                "GIT_AUTHOR_NAME",
                "SSH_AUTH_SOCK",
                "ASAN_SYMBOLIZER_PATH",
                "XDG_CACHE_HOME",
                "SCCACHE_DIR",
                "HTTP_PROXY",
                "RUST_LOG",
            ]
        );
        assert!(kept
            .iter()
            .all(|(_, v)| !v.to_str().unwrap().contains("secret")));
    }

    #[test]
    fn url_userinfo_is_found_in_any_url_of_a_value() {
        for value in [
            "http://user:pw@proxy:3128",
            "redis://:pw@cache",
            "https://u@idx/simple",
            "--index-url https://u:p@idx/simple",
        ] {
            assert!(has_url_userinfo(value), "{value}");
        }
        for value in [
            "http://proxy:3128",
            "https://idx/simple?user=a@b",
            "user@example.com",
            "/usr/bin",
        ] {
            assert!(!has_url_userinfo(value), "{value}");
        }
    }

    #[test]
    fn proxy_values_carry_userinfo_without_a_scheme() {
        for (name, value) in [
            ("ALL_PROXY", "user:pw@proxy:3128"),
            ("https_proxy", "user@proxy"),
            ("NO_PROXY", "localhost, user:pw@proxy:3128"),
            ("HTTP_PROXY", "http://user:pw@proxy:3128"),
            ("REPO_URL", "ssh://git@github.com/o/r"),
        ] {
            assert!(carries_userinfo(name, value), "{name}={value}");
        }
        for (name, value) in [
            ("ALL_PROXY", "proxy:3128"),
            ("NO_PROXY", "localhost,.internal,10.0.0.0/8"),
            ("GIT_REMOTE", "git@github.com:o/r.git"),
            ("GIT_AUTHOR_EMAIL", "a@example.com"),
        ] {
            assert!(!carries_userinfo(name, value), "{name}={value}");
        }
        assert!(is_secret("NPM_CONFIG_//registry.npmjs.org/:_auth"));
        assert!(is_secret("npm_config_//registry.npmjs.org/:_authToken"));
    }

    /// #772: the entrypoint's bash `is_secret` and the Rust rules agree on one matrix of
    /// names and values, and both catch scheme-less and scheme-relative userinfo.
    #[cfg(unix)]
    #[cfg_attr(
        target_os = "macos",
        ignore = "entrypoint.sh runs in the sandbox's bash 5; macOS ships bash 3.2 (no ${x^^})"
    )]
    #[test]
    fn bash_and_rust_agree_on_secrets_and_userinfo() {
        use std::path::Path;
        let script = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/entrypoint.sh"),
        )
        .unwrap();
        let start = script
            .find("is_secret() {")
            .expect("is_secret in entrypoint.sh");
        let end = start + script[start..].find("\n}\n").expect("end of is_secret") + 3;
        let function = &script[start..end];
        let cases: &[(&str, &str, bool)] = &[
            ("GOPROXY", "gu:pw@proxy.example", true),
            ("GOPROXY", "https://proxy.golang.org,direct", false),
            (
                "GOPROXY",
                "https://proxy.example|gu:pw@mirror.example",
                true,
            ),
            ("GONOSUMDB", "gu:pw@corp.example", true),
            ("GOPRIVATE", "*.corp.example,corp.example/x", false),
            ("ALL_PROXY", "user:pw@proxy:3128", true),
            ("npm_config_https_proxy", "user:pw@proxy:3128", true),
            ("NO_PROXY", "localhost,.internal", false),
            ("HTTPS_PROXY", "//user:pw@proxy:3128", true),
            ("MY_URL", "//user:pw@host/x", true),
            ("MY_URL", "--index=//user:pw@host/simple", true),
            ("MY_URL", "https://host//path@x", false),
            ("MY_URL", "https://host/path", false),
            ("REPO", "ssh://git@github.com/o/r", true),
            ("REPO", "git@github.com:o/r.git", false),
            ("GIT_AUTHOR_EMAIL", "a@example.com", false),
            ("PATH", "/usr/local/bin:/usr/bin", false),
            ("DATABASE_URL", "postgres://u:pw@db/app", true),
            ("PETARD_HOST_TOKEN", "x", true),
            ("PIP_INDEX_URL", "https://idx/simple", true),
            // The separator spaces are exactly ASCII space, \t, \n, \r, \v and \f on
            // both sides, whatever the locale: \r, \v and \f split entries ...
            ("HTTPS_PROXY", "http://h/x\ru:p@h", true),
            ("GOPROXY", "https://h/x\x0Bgu:pw@h", true),
            ("NO_PROXY", "localhost\x0Cu:p@h", true),
            ("X", "a\x0C//u:p@h", true),
            ("X", "a\t//u:p@h", true),
            // ... while Unicode spaces (no-break, ideographic, NEL, em) do not.
            ("X", "a\u{00a0}//u:p@h", false),
            ("X", "a\u{3000}//u:p@h", false),
            ("X", "a\u{2003}//u:p@h", false),
            ("HTTP_PROXY", "http://h/x\u{85}u:p@h", false),
            ("GOPROXY", "https://h/x\u{a0}gu:pw@h", false),
        ];
        for (name, value, expected) in cases {
            let rust = is_secret(name) || carries_userinfo(name, value);
            assert_eq!(rust, *expected, "rust: {name}={value:?}");
            for locale in ["C", "C.UTF-8"] {
                let out = std::process::Command::new("bash")
                    .arg("-c")
                    .arg(format!("{function}\nis_secret \"$1\" && echo 1 || echo 0"))
                    .arg("matrix")
                    .arg(name)
                    .env(name, value)
                    .env("LC_ALL", locale)
                    .env("LANG", locale)
                    .output()
                    .unwrap();
                let bash = String::from_utf8_lossy(&out.stdout).trim() == "1";
                assert_eq!(
                    bash, *expected,
                    "bash ({locale}): {name}={value:?} ({:?})",
                    out.stderr
                );
            }
        }
    }

    /// #772: a process that sealed its environment (as both daemons do at startup) starts
    /// children, `launch`ed targets among them, without secrets or credential carriers.
    /// Runs in a child test process so the test's own environment is never changed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sealed_process_starts_children_without_credentials() {
        const CHILD: &str = "PETARD_SEAL_CHILD_772";
        if std::env::var_os(CHILD).is_some() {
            take_secrets_from_own_env();
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", r"tr '\0' '\n' </proc/self/environ"])
                .output()
                .unwrap();
            println!(
                "CHILD-ENV-BEGIN\n{}CHILD-ENV-END",
                String::from_utf8_lossy(&out.stdout)
            );
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sandbox_env::tests::a_sealed_process_starts_children_without_credentials",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env("PETARD_HOST_TOKEN", "host-token-772")
            .env("PIP_INDEX_URL", "https://u:pip-772@idx/simple")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", "Authorization: bearer git-772")
            .env("SCCACHE_REDIS", "redis://:redis-772@cache")
            .env("GOPROXY", "https://u:goproxy-772@proxy.golang.example")
            .env(
                "CARGO_REGISTRIES_X_INDEX",
                "https://u:cargo-772@reg.example/index",
            )
            .env("NPM_CONFIG_REGISTRY", "https://u:npm-772@npm.example/")
            .env("DATABASE_URL", "postgres://u:db-772@db.example/app")
            .env("HTTPS_PROXY", "http://u:proxy-772@proxy.example:3128")
            .env("ALL_PROXY", "user:allproxy-772@proxy.example:3128")
            .env("GONOSUMDB", "gu:gonosumdb-772@corp.example")
            .env("MY_MIRROR_URL", "//user:mirror-772@mirror.example/x")
            .env("PETARD_SANDBOX_PROBE", "kept")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let env = stdout
            .split_once("CHILD-ENV-BEGIN\n")
            .and_then(|(_, rest)| rest.split_once("CHILD-ENV-END"))
            .map(|(env, _)| env.to_string())
            .unwrap_or_else(|| panic!("no child output: {stdout}"));
        assert!(env.contains("PETARD_SANDBOX_PROBE=kept"), "{env}");
        assert!(
            !env.contains("-772"),
            "a child inherited a credential:\n{env}"
        );
        assert!(!env.contains("GIT_CONFIG_"), "{env}");
    }

    /// A well-formed Ed25519 public key for the entrypoint test (any 32 bytes pass through).
    #[cfg(target_os = "linux")]
    const HUMAN_PUBKEY: &str = "7e1c0d5a42f4a1d2e0e3b33c3a1f50b6a3f0b1d2c3e4f5a6b7c8d9e0f1a2b3c4";

    /// #772 with #778: sealing a daemon's secrets leaves `PETARD_HUMAN_PUBKEY` in place, so
    /// the verifier both daemons build from it after the seal is configured and still
    /// accepts the desktop app's signature, while the host token is gone. Runs in a child
    /// test process so the test's own environment is never changed.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_human_key_survives_the_seal_and_still_verifies() {
        use crate::human_sig;
        const CHILD: &str = "PETARD_SEAL_HUMAN_CHILD_772";
        if std::env::var_os(CHILD).is_some() {
            let sealed = take_secrets_from_own_env();
            assert!(sealed.iter().any(|(n, _)| n == "PETARD_HOST_TOKEN"));
            assert!(std::env::var_os("PETARD_HOST_TOKEN").is_none());
            let verifier = human_sig::Verifier::from_env();
            assert_eq!(verifier.unconfigured_reason(), None);
            let key = human_sig::test_keys::human();
            let now = human_sig::now_secs();
            let body = br#"{"revision":1}"#;
            let target = "/api/review/approve".to_string();
            let signed = human_sig::sign(&key, "POST", &target, body, now);
            let header = |name: &str| {
                signed
                    .pairs()
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            };
            assert!(verifier
                .verify("POST", std::slice::from_ref(&target), body, header, now)
                .is_ok());
            let unsigned = verifier.verify("POST", &[target], body, |_| None, now);
            assert_eq!(
                unsigned.unwrap_err().json()["error"],
                "human_signature_required"
            );
            println!("SEALED-HUMAN-KEY-VERIFIES");
            return;
        }
        let pubkey = human_sig::public_key_hex(&human_sig::test_keys::human());
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sandbox_env::tests::the_human_key_survives_the_seal_and_still_verifies",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env("PETARD_HOST_TOKEN", "host-token-772")
            .env(human_sig::PUBKEY_ENV, &pubkey)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("SEALED-HUMAN-KEY-VERIFIES"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// #772: `scripts/entrypoint.sh` is PID 1 for the container's life, as the agent's
    /// uid, and its `/proc/<pid>/environ` is readable by every agent command. Once it has
    /// started the daemons (which get the secrets), it must hold none.
    #[cfg(target_os = "linux")]
    #[test]
    fn entrypoint_hands_secrets_to_the_daemons_and_keeps_none() {
        let (own, daemon_env, status) = run_entrypoint(Some("host-token-772"), "keep");
        assert!(
            !own.contains("-772"),
            "the entrypoint keeps secrets:\n{own}"
        );
        assert!(own.lines().any(|l| l == "PETARD_SANDBOX=docker"), "{own}");
        // The desktop app's public key (#778) is not a secret: the supervisor keeps it.
        let pubkey = format!("PETARD_HUMAN_PUBKEY={HUMAN_PUBKEY}");
        assert!(own.lines().any(|l| l == pubkey), "{own}");
        assert_eq!(daemon_env.len(), 2, "both daemons start");
        for env in &daemon_env {
            assert!(
                env.contains("PETARD_HOST_TOKEN=host-token-772")
                    && env.contains("OPENAI_API_KEY=openai-key-772")
                    && env.lines().any(|l| l == pubkey),
                "a daemon did not get the secrets and the human key:\n{env}"
            );
        }
        let status = status.expect("the entrypoint stops on SIGTERM");
        assert!(status.success(), "{status:?}");
    }

    /// #1015: with no `PETARD_HOST_TOKEN` set (the compose default), the entrypoint makes
    /// one: both daemons get the same random 64-hex token, the supervisor keeps none, and
    /// control's host routes, `/api/review/session` among them, refuse a caller without
    /// it, as an agent command is (it runs under the sealed daemons and never sees it).
    #[cfg(target_os = "linux")]
    #[test]
    fn entrypoint_makes_a_host_token_when_none_is_set() {
        let token_of = |env: &str| {
            env.lines()
                .find_map(|l| l.strip_prefix("PETARD_HOST_TOKEN="))
                .map(str::to_string)
        };
        let mut seen = Vec::new();
        for given in [None, Some("")] {
            let (own, daemon_env, status) = run_entrypoint(given, "drop");
            assert_eq!(daemon_env.len(), 2, "both daemons start");
            let tokens: Vec<Option<String>> = daemon_env.iter().map(|e| token_of(e)).collect();
            let token = tokens[0].clone().expect("control gets a host token");
            assert_eq!(
                tokens[1].as_deref(),
                Some(token.as_str()),
                "host gets the same"
            );
            assert_eq!(token.len(), 64, "{token}");
            assert!(token.bytes().all(|b| b.is_ascii_hexdigit()), "{token}");
            assert!(
                !own.contains(&token),
                "the supervisor keeps the token:\n{own}"
            );
            assert!(!own.contains("PETARD_HOST_TOKEN"), "{own}");
            assert!(status.expect("stops on SIGTERM").success());
            // control builds its guard from the token it got (main.rs reads the env).
            let routes = crate::host_routes::HostRoutes::new(
                std::sync::Arc::new(crate::debug::InterruptGate::default()),
                Some(token.clone()),
            );
            assert_eq!(routes.guard_label(), "on");
            let base = crate::review::test_support::scratch("entrypoint-token");
            let state = std::sync::Arc::new(tokio::sync::Mutex::new(crate::mcp::AppState::new(
                base.join("workspace"),
                base.join("review"),
            )));
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let bus = state.lock().await.events.clone();
                let body = br#"{"project_id":"p1","root":"/workspace/p1"}"#;
                for presented in [None, Some("")] {
                    let reply = routes
                        .handle("/api/review/session", presented, body, &bus, &state)
                        .await;
                    assert_eq!(reply.status, 401, "{presented:?}");
                }
            });
            seen.push(token);
        }
        assert_ne!(seen[0], seen[1], "a token is made per start, not fixed");
    }

    /// Starts `scripts/entrypoint.sh` with fake daemons and the test secrets (the host
    /// token only if `token` is `Some`; `""` is set but empty), waits until the
    /// supervisor runs, stops it and returns the supervisor's environment, each daemon's,
    /// and the exit status.
    #[cfg(target_os = "linux")]
    fn run_entrypoint(
        token: Option<&str>,
        tag: &str,
    ) -> (String, Vec<String>, Option<std::process::ExitStatus>) {
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;
        use std::time::{Duration, Instant};

        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/entrypoint.sh");
        let dir = std::env::temp_dir().join(format!(
            "petard-entrypoint-{}-{}-{tag}-{}",
            env!("CARGO_PKG_NAME"),
            std::process::id(),
            token.map_or(0, |t| t.len() + 1)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["petard-control", "petard-host"] {
            let fake = dir.join(name);
            std::fs::write(&fake, "#!/bin/sh\nexec sleep 61\n").unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut entry = std::process::Command::new("/bin/bash");
        entry
            .arg(&script)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("PETARD_BIN_DIR", &dir)
            .env("PETARD_SANDBOX", "docker")
            .env("PETARD_MODEL_API_KEY", "model-key-772")
            .env("OPENAI_API_KEY", "openai-key-772")
            .env("GITHUB_TOKEN", "github-token-772")
            .env("PIP_INDEX_URL", "https://u:pip-772@idx/simple")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", "Authorization: bearer git-772")
            .env("HTTPS_PROXY", "http://user:proxy-772@proxy:3128")
            .env("ALL_PROXY", "user:allproxy-772@proxy:3128")
            .env("GOPROXY", "gu:goproxy-772@proxy.example")
            .env("MY_MIRROR_URL", "//user:mirror-772@mirror.example/x")
            .env("PETARD_HUMAN_PUBKEY", HUMAN_PUBKEY)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(token) = token {
            entry.env("PETARD_HOST_TOKEN", token);
        }
        let mut entry = entry.spawn().unwrap();
        let pid = entry.id();
        let environ = |pid: u32| {
            std::fs::read(format!("/proc/{pid}/environ"))
                .map(|b| String::from_utf8_lossy(&b).replace('\0', "\n"))
                .unwrap_or_default()
        };
        let children = |cmdline: &[u8]| -> Vec<u32> {
            std::fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                // The fakes run `sleep 61`; the supervisor's own poll is `sleep 1`.
                .filter(|child| {
                    std::fs::read(format!("/proc/{child}/cmdline"))
                        .ok()
                        .as_deref()
                        == Some(cmdline)
                })
                .filter(|child| {
                    std::fs::read_to_string(format!("/proc/{child}/stat"))
                        .ok()
                        .and_then(|stat| {
                            let after = stat.rsplit_once(") ")?.1.to_string();
                            after.split(' ').nth(1)?.parse::<u32>().ok()
                        })
                        == Some(pid)
                })
                .collect()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let (own, daemons) = loop {
            let daemons = children(b"sleep\x0061\x00");
            // A poll under way means the supervisor's SIGTERM trap is set.
            let polling = !children(b"sleep\x001\x00").is_empty();
            let own = environ(pid);
            let settled = daemons.len() == 2
                && polling
                && own.contains("PETARD_SANDBOX=docker")
                && !own.contains("-772");
            if settled || Instant::now() > deadline {
                break (own, daemons);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let daemon_env: Vec<String> = daemons.iter().map(|&d| environ(d)).collect();
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let stop_deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = entry.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() > stop_deadline {
                let _ = entry.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        for d in &daemons {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &d.to_string()])
                .status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        (own, daemon_env, status)
    }
}
