// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The container's seccomp profile as data (#492): `seccomp/ptrace.json`, embedded at
//! build time, compiled into an allow check so a traced target's syscall can be told
//! "denied by the sandbox" at its syscall-entry stop. The kernel runs ptrace before
//! seccomp at syscall entry, so the entry stop comes for a call the profile then
//! refuses; the program sees the profile's errno (`defaultErrnoRet`, EPERM, or a
//! rule's own `errnoRet`, ENOSYS for `clone3`).
//!
//! The embedded profile can drift from the one Docker loaded: `hash` (sha256 of the
//! parsed profile, re-serialised with sorted keys and no whitespace, so line endings and
//! formatting do not change it) is reported with every audit so a reviewer can compare
//! it with the profile file. It cannot be checked against the filter the kernel loaded:
//! that is compiled BPF, which the target cannot read back.
//!
//! Rules hold for every ABI: the profile lists names and no `arches`, and libseccomp
//! resolves each name in each architecture of its `archMap` (x86_64, x86, x32), as the
//! audit names each call in the ABI it was made in.

use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// The profile the container is started with (`docker run --security-opt seccomp=...`).
/// `seccomp/ptrace.json` at the repository root is the file Docker loads; this crate keeps
/// a byte-for-byte copy so the published crate builds on its own, and
/// `embedded_profile_is_the_repository_profile` fails when the two differ.
const PROFILE_JSON: &str = include_str!("../seccomp/ptrace.json");

/// One argument comparison of a rule (`SCMP_CMP_*`), on the full 64-bit register.
#[derive(Debug, Clone, PartialEq)]
enum Cmp {
    Eq(u64),
    Ne(u64),
    Lt(u64),
    Le(u64),
    Gt(u64),
    Ge(u64),
    /// `(arg & mask) == value` (Docker's `value` is the mask, `valueTwo` the datum).
    MaskedEq {
        mask: u64,
        value: u64,
    },
}

impl Cmp {
    fn holds(&self, arg: u64) -> bool {
        match *self {
            Cmp::Eq(v) => arg == v,
            Cmp::Ne(v) => arg != v,
            Cmp::Lt(v) => arg < v,
            Cmp::Le(v) => arg <= v,
            Cmp::Gt(v) => arg > v,
            Cmp::Ge(v) => arg >= v,
            Cmp::MaskedEq { mask, value } => arg & mask == value,
        }
    }
}

/// A rule's comparisons: all must hold (seccomp ANDs a rule's arguments).
type ArgRule = Vec<(usize, Cmp)>;

/// The allow check compiled from the profile.
#[derive(Debug)]
pub struct Profile {
    /// Allowed whatever the arguments.
    allowed: HashSet<String>,
    /// Allowed when one of these rules holds.
    conditional: HashMap<String, Vec<ArgRule>>,
    /// A rule's own errno for a name it denies (`clone3`: ENOSYS).
    errno: HashMap<String, i64>,
    /// `defaultErrnoRet`: what every other call returns (EPERM).
    default_errno: i64,
    /// sha256 of the embedded profile text.
    hash: String,
}

impl Profile {
    pub fn parse(text: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(text)?;
        if v["defaultAction"] != "SCMP_ACT_ERRNO" {
            bail!(
                "the profile's defaultAction is {}, not SCMP_ACT_ERRNO",
                v["defaultAction"]
            );
        }
        let default_errno = v["defaultErrnoRet"].as_i64().unwrap_or(1);
        let mut p = Profile {
            allowed: HashSet::new(),
            conditional: HashMap::new(),
            errno: HashMap::new(),
            default_errno,
            // serde_json's maps are sorted, so this is canonical.
            hash: crate::human_sig::sha256_hex(v.to_string().as_bytes()),
        };
        let rules = v["syscalls"]
            .as_array()
            .ok_or_else(|| anyhow!("the profile has no syscalls array"))?;
        for r in rules {
            let names: Vec<String> = r["names"]
                .as_array()
                .ok_or_else(|| anyhow!("a profile rule has no names"))?
                .iter()
                .filter_map(|n| n.as_str().map(str::to_string))
                .collect();
            let action = r["action"].as_str().unwrap_or("");
            match action {
                "SCMP_ACT_ALLOW" => {
                    let args = r["args"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    if args.is_empty() {
                        p.allowed.extend(names);
                        continue;
                    }
                    let rule = args.iter().map(parse_arg).collect::<Result<ArgRule>>()?;
                    for n in names {
                        p.conditional.entry(n).or_default().push(rule.clone());
                    }
                }
                "SCMP_ACT_ERRNO" => {
                    let e = r["errnoRet"].as_i64().unwrap_or(default_errno);
                    for n in names {
                        p.errno.insert(n, e);
                    }
                }
                other => bail!("profile action {other} is not understood"),
            }
        }
        Ok(p)
    }

    /// Whether the profile lets syscall `name` through with `args`. A name the
    /// profile does not list (or a number with no name) is denied.
    pub fn allows(&self, name: &str, args: &[u64; 6]) -> bool {
        if self.allowed.contains(name) {
            return true;
        }
        self.conditional.get(name).is_some_and(|rules| {
            rules.iter().any(|rule| {
                rule.iter()
                    .all(|(i, c)| args.get(*i).is_some_and(|a| c.holds(*a)))
            })
        })
    }

    /// The errno a denied `name` returns to the program.
    pub fn denial_errno(&self, name: &str) -> i64 {
        self.errno.get(name).copied().unwrap_or(self.default_errno)
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }
}

fn parse_arg(a: &Value) -> Result<(usize, Cmp)> {
    let index = a["index"]
        .as_u64()
        .filter(|i| *i < 6)
        .ok_or_else(|| anyhow!("a profile argument has no index 0..5: {a}"))?
        as usize;
    let value = a["value"].as_u64().unwrap_or(0);
    let two = a["valueTwo"].as_u64().unwrap_or(0);
    let cmp = match a["op"].as_str().unwrap_or("") {
        "SCMP_CMP_EQ" => Cmp::Eq(value),
        "SCMP_CMP_NE" => Cmp::Ne(value),
        "SCMP_CMP_LT" => Cmp::Lt(value),
        "SCMP_CMP_LE" => Cmp::Le(value),
        "SCMP_CMP_GT" => Cmp::Gt(value),
        "SCMP_CMP_GE" => Cmp::Ge(value),
        "SCMP_CMP_MASKED_EQ" => Cmp::MaskedEq {
            mask: value,
            value: two,
        },
        other => bail!("profile comparison {other} is not understood"),
    };
    Ok((index, cmp))
}

/// The embedded container profile, compiled once.
pub fn container() -> Result<&'static Profile> {
    static PROFILE: OnceLock<std::result::Result<Profile, String>> = OnceLock::new();
    PROFILE
        .get_or_init(|| Profile::parse(PROFILE_JSON).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("the embedded seccomp profile does not parse: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args0(a: u64) -> [u64; 6] {
        [a, 0, 0, 0, 0, 0]
    }

    /// The embedded copy is the profile Docker loads. Skipped when the crate is built
    /// outside the repository (from its package), where the root file does not exist.
    #[test]
    fn embedded_profile_is_the_repository_profile() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../seccomp/ptrace.json");
        let Ok(docker) = std::fs::read_to_string(&root) else {
            return;
        };
        assert!(
            docker == PROFILE_JSON,
            "crates/control/seccomp/ptrace.json differs from seccomp/ptrace.json: copy the root file over it"
        );
    }

    // #492: the allow check agrees with seccomp/ptrace.json: every name it allows
    // outright is allowed with any arguments, a sample of what it leaves out is denied,
    // and the personality and clone argument rules hold as written.
    #[test]
    fn container_allows_agrees_with_the_profile() {
        let p = container().unwrap();
        let v: Value = serde_json::from_str(PROFILE_JSON).unwrap();
        let mut plain = 0;
        for r in v["syscalls"].as_array().unwrap() {
            if r["action"] == "SCMP_ACT_ALLOW" && r.get("args").is_none_or(Value::is_null) {
                for n in r["names"].as_array().unwrap() {
                    let n = n.as_str().unwrap();
                    assert!(p.allows(n, &args0(0)), "{n}");
                    assert!(p.allows(n, &[u64::MAX; 6]), "{n}");
                    plain += 1;
                }
            }
        }
        assert!(plain > 200, "{plain} plain names");
        for denied in [
            "mount",
            "bpf",
            "unshare",
            "setns",
            "kexec_load",
            "init_module",
        ] {
            assert!(!p.allows(denied, &args0(0)), "{denied}");
            assert_eq!(p.denial_errno(denied), 1, "{denied}: EPERM");
        }
        // clone3 is refused with ENOSYS (glibc falls back to clone).
        assert!(!p.allows("clone3", &args0(0)));
        assert_eq!(p.denial_errno("clone3"), 38);
        // personality: the listed values only.
        for ok in [0, 8, 0x20000, 0x20008, 0x40000, 0xffff_ffff] {
            assert!(p.allows("personality", &args0(ok)), "personality {ok:#x}");
        }
        assert!(!p.allows("personality", &args0(0x0040_0000)));
        // clone: no namespace flags (mask 0x7E020000).
        let thread_flags = 0x003d_0f00; // pthread_create's
        assert!(p.allows("clone", &args0(thread_flags)));
        assert!(p.allows("clone", &args0(libc::SIGCHLD as u64)));
        assert!(!p.allows("clone", &args0(libc::CLONE_NEWUSER as u64)));
        assert!(!p.allows("clone", &args0(libc::CLONE_NEWNET as u64 | 17)));
        assert_eq!(p.hash().len(), 64);
        // Line endings, whitespace and key order do not change it.
        let crlf = PROFILE_JSON.replace("\r\n", "\n").replace('\n', "\r\n");
        assert_eq!(Profile::parse(&crlf).unwrap().hash(), p.hash());
        let v: Value = serde_json::from_str(PROFILE_JSON).unwrap();
        let compact = serde_json::to_string(&v).unwrap();
        assert_eq!(Profile::parse(&compact).unwrap().hash(), p.hash());
        // A changed rule does.
        let changed = compact.replacen("\"accept\",", "", 1);
        assert_ne!(changed, compact);
        assert_ne!(Profile::parse(&changed).unwrap().hash(), p.hash());
    }

    #[test]
    fn a_profile_with_another_default_is_refused() {
        let err = Profile::parse(r#"{"defaultAction":"SCMP_ACT_ALLOW","syscalls":[]}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not SCMP_ACT_ERRNO"), "{err}");
    }
}
