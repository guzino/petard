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
    "PIP_INDEX_URL",
    "VIRTUAL_ENV",
    "JAVA_HOME",
    // Network: proxies and CA bundles.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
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
/// `RUSTC_WRAPPER`, ...), cgo, and npm's config.
const ALLOWED_PREFIXES: &[&str] = &["LC_", "CARGO_", "RUST", "CGO_", "NPM_CONFIG_"];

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
];

/// True for a variable that carries a credential: a known secret, or a name ending in
/// `_TOKEN`, `_KEY`, `_SECRET`, `_PASSWORD`, `_PASSWD`, `_PASS`, `_CREDENTIALS` or
/// `_AUTHTOKEN` (case-insensitive). `PETARD_WORKER_MAX_CONTEXT_TOKENS` is not one.
pub fn is_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    KNOWN_SECRETS.contains(&upper.as_str())
        || SECRET_SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

/// True for a variable a sandbox command may see, before the secret check.
pub fn is_allowed(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ALLOWED.contains(&upper.as_str())
        || ALLOWED_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

/// `vars` cut down to what a sandbox command gets: allowed and not secret. A name that is
/// not UTF-8 is dropped. Use it with `env_clear()`, so the child sees these and nothing
/// else.
pub fn for_agent_command(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter(|(name, _)| {
            name.to_str()
                .is_some_and(|name| is_allowed(name) && !is_secret(name))
        })
        .collect()
}

/// Remove every secret-named variable from this process's environment and return them,
/// so the process keeps the values but no child it starts inherits one. Call it first
/// thing in `main`, before any other thread reads the environment.
pub fn take_secrets_from_own_env() -> Vec<(String, String)> {
    let secrets: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(name, _)| name.to_str().is_some_and(is_secret))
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
            ("PETARD_HOST_TOKEN", "host-secret"),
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
                "RUST_LOG",
            ]
        );
        assert!(kept
            .iter()
            .all(|(_, v)| !v.to_str().unwrap().contains("secret")));
    }
}
