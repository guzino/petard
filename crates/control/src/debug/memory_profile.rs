// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `launch {memory_profile}` (#506): relaunch under a known allocator and environment
//! profile without the agent knowing glibc's tunables. `strict` makes glibc's malloc
//! fill freed memory with 0xa5, turn the tcache off and check the heap; `deterministic`
//! fixes the locale and time zone and keeps ASLR off. The profile is echoed in the
//! launch result and kept on the IR process node, so evidence says what it was gathered
//! under. `asan` applies the `ASAN_OPTIONS` of #473 and #499 (`detect_leaks=0`,
//! `abort_on_error=1`, `halt_on_error=1`, the caller's keys winning) and is refused for a
//! binary without ASan; `launch` sets those itself (`asan_stop_defaults`). jemalloc and
//! mimalloc profiles would add their own variables in `MemoryProfile::env`.

use super::*;

/// What `strict` asks of glibc's malloc: freed memory filled with 0xa5 (allocated with
/// its complement), no tcache (so a freed chunk is not reused at once and keeps the
/// fill), and heap consistency checks that abort on corruption.
const STRICT_TUNABLES: [(&str, &str); 3] = [
    ("glibc.malloc.perturb", "165"),
    ("glibc.malloc.tcache_count", "0"),
    ("glibc.malloc.check", "3"),
];

/// glibc 2.34 moved `glibc.malloc.check` into this preload library.
const MALLOC_DEBUG_LIB: &str = "libc_malloc_debug.so.0";
const LIB_DIRS: [&str; 6] = [
    "/lib/x86_64-linux-gnu",
    "/usr/lib/x86_64-linux-gnu",
    "/lib/aarch64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/lib64",
    "/usr/lib64",
];

/// `libc_malloc_debug.so.0` in the image, when there is one.
pub(super) fn malloc_debug_lib() -> Option<String> {
    LIB_DIRS
        .iter()
        .map(|dir| format!("{dir}/{MALLOC_DEBUG_LIB}"))
        .find(|path| Path::new(path).exists())
}

/// The profiles one `launch` combines (`default`: none).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryProfile {
    pub strict: bool,
    pub deterministic: bool,
    /// The AddressSanitizer options of #473 and #499, for an ASan build (#506).
    pub asan: bool,
}

impl MemoryProfile {
    /// `memory_profile`: absent, a name, or an array of names to combine.
    pub fn parse(value: Option<&Value>) -> Result<Self> {
        let names: Vec<&Value> = match value {
            None | Some(Value::Null) => return Ok(Self::default()),
            Some(Value::Array(items)) => items.iter().collect(),
            Some(one) => vec![one],
        };
        let mut profile = Self::default();
        for name in names {
            match name.as_str() {
                Some("default") => {}
                Some("strict") => profile.strict = true,
                Some("deterministic") => profile.deterministic = true,
                Some("asan") => profile.asan = true,
                _ => bail!(
                    "memory_profile must be default, strict, deterministic or asan (or an \
                     array of them), got {name}"
                ),
            }
        }
        Ok(profile)
    }

    /// `strict+deterministic`, `strict`, ..., `default`.
    pub fn name(&self) -> String {
        let mut names = Vec::new();
        if self.strict {
            names.push("strict");
        }
        if self.deterministic {
            names.push("deterministic");
        }
        if self.asan {
            names.push("asan");
        }
        if names.is_empty() {
            "default".into()
        } else {
            names.join("+")
        }
    }

    /// The variables the profile sets, with their full values. One rule for every
    /// variable: a value the target would get anyway, from the caller's `env` or else
    /// inherited from Petard's environment (`inherited`), wins, and an empty one counts
    /// as set. `GLIBC_TUNABLES` keeps the caller's tunables and adds only the profile's
    /// others; `LD_PRELOAD` keeps the caller's libraries first and adds the malloc debug
    /// library (`debug_lib`) unless one with that file name is listed; an empty
    /// `GLIBC_TUNABLES` or `LD_PRELOAD` gets nothing added. A set `MALLOC_PERTURB_`
    /// keeps `glibc.malloc.perturb` out of the tunables (the tunable would beat it in
    /// glibc 2.36), and a perturb tunable keeps `MALLOC_PERTURB_` unset. `LC_ALL` and
    /// `TZ` are set only when neither gives them a value.
    pub fn env(
        &self,
        env: &HashMap<String, String>,
        inherited: impl Fn(&str) -> Option<String>,
        debug_lib: Option<&str>,
    ) -> BTreeMap<String, String> {
        let current = |key: &str| env.get(key).cloned().or_else(|| inherited(key));
        let mut out = BTreeMap::new();
        if self.strict {
            let theirs = current("GLIBC_TUNABLES");
            let set: Vec<&str> = theirs
                .iter()
                .flat_map(|t| t.split(':'))
                .filter_map(|t| t.split_once('=').map(|(k, _)| k))
                .collect();
            let perturb_env = current("MALLOC_PERTURB_").is_some();
            if theirs.as_deref() != Some("") {
                let mut tunables: Vec<String> = STRICT_TUNABLES
                    .iter()
                    .filter(|(k, _)| !set.contains(k))
                    .filter(|(k, _)| !(perturb_env && *k == "glibc.malloc.perturb"))
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                if !tunables.is_empty() {
                    tunables.extend(theirs.clone());
                    out.insert("GLIBC_TUNABLES".into(), tunables.join(":"));
                }
            }
            if let Some(lib) = debug_lib {
                let preload = current("LD_PRELOAD");
                let listed = preload
                    .iter()
                    .flat_map(|p| p.split([':', ' ']))
                    .any(|l| l.rsplit('/').next() == Some(MALLOC_DEBUG_LIB));
                match preload {
                    _ if listed => {}
                    Some(p) if p.is_empty() => {}
                    Some(p) => {
                        out.insert("LD_PRELOAD".into(), format!("{p}:{lib}"));
                    }
                    None => {
                        out.insert("LD_PRELOAD".into(), lib.to_string());
                    }
                }
            }
            if !perturb_env && !set.contains(&"glibc.malloc.perturb") {
                out.insert("MALLOC_PERTURB_".into(), "165".into());
            }
        }
        if self.deterministic {
            for (key, value) in [("LC_ALL", "C"), ("TZ", "UTC")] {
                if current(key).is_none() {
                    out.insert(key.into(), value.into());
                }
            }
        }
        out
    }

    /// What `launch` echoes as `profile` and keeps on the IR process node.
    pub fn report(&self, env_applied: &BTreeMap<String, String>, aslr_off: bool) -> Value {
        serde_json::json!({
            "name": self.name(),
            "env_applied": env_applied,
            "aslr": if aslr_off { "off" } else { "on" },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const LIB: &str = "/lib/x86_64-linux-gnu/libc_malloc_debug.so.0";

    #[test]
    fn profiles_parse_alone_and_combined() {
        use serde_json::json;
        let p = |v: Value| MemoryProfile::parse(Some(&v));
        assert_eq!(MemoryProfile::parse(None).unwrap().name(), "default");
        assert_eq!(p(json!("default")).unwrap().name(), "default");
        assert_eq!(p(json!("strict")).unwrap().name(), "strict");
        assert_eq!(
            p(json!(["deterministic", "strict"])).unwrap().name(),
            "strict+deterministic"
        );
        assert_eq!(p(json!("asan")).unwrap().name(), "asan");
        assert_eq!(p(json!(["asan", "strict"])).unwrap().name(), "strict+asan");
        let bad = p(json!("fast")).unwrap_err().to_string();
        assert!(
            bad.contains("default, strict, deterministic or asan"),
            "{bad}"
        );
        assert!(p(json!(7)).is_err());
    }

    #[test]
    fn strict_sets_the_tunables_and_keeps_the_callers() {
        let strict = MemoryProfile {
            strict: true,
            ..MemoryProfile::default()
        };
        let none = |_: &str| None;
        let set = strict.env(&env(&[]), none, Some(LIB));
        assert_eq!(
            set["GLIBC_TUNABLES"],
            "glibc.malloc.perturb=165:glibc.malloc.tcache_count=0:glibc.malloc.check=3"
        );
        assert_eq!(set["LD_PRELOAD"], LIB);
        assert_eq!(set["MALLOC_PERTURB_"], "165");
        assert!(!set.contains_key("LC_ALL"), "{set:?}");

        // The caller's tunable wins; the profile adds only the others, before it.
        let caller = env(&[
            ("GLIBC_TUNABLES", "glibc.malloc.perturb=1:glibc.rtld.x=2"),
            ("LD_PRELOAD", "/opt/libmine.so"),
        ]);
        let set = strict.env(&caller, none, Some(LIB));
        assert_eq!(
            set["GLIBC_TUNABLES"],
            "glibc.malloc.tcache_count=0:glibc.malloc.check=3:glibc.malloc.perturb=1:glibc.rtld.x=2"
        );
        assert_eq!(set["LD_PRELOAD"], format!("/opt/libmine.so:{LIB}"));
        assert!(
            !set.contains_key("MALLOC_PERTURB_"),
            "perturb tunable set: {set:?}"
        );

        // The caller's MALLOC_PERTURB_ keeps the perturb tunable out (it would win).
        let set = strict.env(&env(&[("MALLOC_PERTURB_", "7")]), none, Some(LIB));
        assert_eq!(
            set["GLIBC_TUNABLES"],
            "glibc.malloc.tcache_count=0:glibc.malloc.check=3"
        );
        assert!(!set.contains_key("MALLOC_PERTURB_"), "{set:?}");

        // Empty explicit values win: nothing is added to them.
        let caller = env(&[
            ("GLIBC_TUNABLES", ""),
            ("LD_PRELOAD", ""),
            ("MALLOC_PERTURB_", ""),
        ]);
        let set = strict.env(&caller, none, Some(LIB));
        assert!(set.is_empty(), "{set:?}");

        // A bare library name counts as listed.
        let caller = env(&[("LD_PRELOAD", "libc_malloc_debug.so.0")]);
        let set = strict.env(&caller, none, Some(LIB));
        assert!(!set.contains_key("LD_PRELOAD"), "{set:?}");

        // Inherited values win as the caller's do; no debug library, no preload.
        let inherited = |k: &str| match k {
            "LD_PRELOAD" => Some(LIB.to_string()),
            "MALLOC_PERTURB_" => Some("9".to_string()),
            _ => None,
        };
        let set = strict.env(&env(&[]), inherited, Some(LIB));
        assert!(!set.contains_key("LD_PRELOAD"), "already listed: {set:?}");
        assert!(!set.contains_key("MALLOC_PERTURB_"), "inherited: {set:?}");
        assert!(!set["GLIBC_TUNABLES"].contains("perturb"), "{set:?}");
        let set = strict.env(&env(&[]), none, None);
        assert!(!set.contains_key("LD_PRELOAD"), "{set:?}");
    }

    #[test]
    fn deterministic_sets_locale_and_zone_unless_the_caller_did() {
        let det = MemoryProfile {
            deterministic: true,
            ..MemoryProfile::default()
        };
        let none = |_: &str| None;
        let set = det.env(&env(&[]), none, Some(LIB));
        assert_eq!(set["LC_ALL"], "C");
        assert_eq!(set["TZ"], "UTC");
        assert!(!set.contains_key("GLIBC_TUNABLES"), "{set:?}");
        let set = det.env(&env(&[("TZ", "Europe/Paris")]), none, None);
        assert!(!set.contains_key("TZ"), "{set:?}");
        assert_eq!(set["LC_ALL"], "C");
        // Inherited and empty values win too.
        let inherited = |k: &str| (k == "LC_ALL").then(|| "de_DE.UTF-8".to_string());
        let set = det.env(&env(&[("TZ", "")]), inherited, None);
        assert!(set.is_empty(), "{set:?}");
    }
}
