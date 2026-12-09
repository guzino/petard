// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `maps` filters and paging (#670): `perms`, `path`, `addr`, `from` and `limit`.

use super::*;
use serde_json::json;

/// Most rows one `maps` page may ask for: above the kernel's default
/// `vm.max_map_count` (65530), so one page can hold a whole map.
pub(crate) const MAPS_LIMIT_MAX: u64 = 65_536;

/// Arguments of `maps`. Every filter is optional; with none, every row is returned.
#[derive(Debug, Default)]
pub(crate) struct MapsQuery {
    /// Substring of the 4-character perms column (`r-xp`).
    perms: Option<String>,
    path: Option<PathFilter>,
    /// Only the region holding this address.
    addr: Option<u64>,
    /// Only rows that end past this address: the page start.
    from: Option<u64>,
    limit: Option<usize>,
}

#[derive(Debug)]
enum PathFilter {
    /// `""` or `"[anon]"`: anonymous rows, with no path or a `PR_SET_VMA_ANON_NAME`
    /// name (`[anon:name]`, `[anon_shmem:name]`).
    Anonymous,
    Substring(String),
}

impl PathFilter {
    fn matches(&self, path: &str) -> bool {
        match self {
            Self::Anonymous => {
                path.is_empty() || path.starts_with("[anon:") || path.starts_with("[anon_shmem:")
            }
            Self::Substring(s) => path.contains(s.as_str()),
        }
    }
}

/// Every perms column the kernel writes: `r`/`-`, `w`/`-`, `x`/`-`, then `p` or `s`.
fn all_perms() -> impl Iterator<Item = String> {
    (0..16u8).map(|bits| {
        let flag = |bit: u8, c: char| if bits & bit != 0 { c } else { '-' };
        let share = if bits & 8 != 0 { 's' } else { 'p' };
        [flag(1, 'r'), flag(2, 'w'), flag(4, 'x'), share]
            .into_iter()
            .collect()
    })
}

fn parse_perms(v: &Value) -> Result<String> {
    let p = v
        .as_str()
        .ok_or_else(|| anyhow!("perms must be a string such as \"r-x\" or \"w\", got {v}"))?;
    if p.is_empty() || p.len() > 4 || !p.chars().all(|c| "rwxps-".contains(c)) {
        bail!(
            "perms {p:?} must be 1 to 4 of the characters r w x p s - \
             (a substring of a perms column such as r-xp)"
        );
    }
    if !all_perms().any(|col| col.contains(p)) {
        bail!("perms {p:?} can never match: {}", never_matches_hint(p));
    }
    Ok(p.to_string())
}

/// Why `p` (1 to 4 valid characters) is in no perms column, with the fix when there
/// is one. A fix is always a pattern some column holds, made of `p`'s letters, each
/// once, in `p`'s order.
fn never_matches_hint(p: &str) -> String {
    const COLUMN: &str = "the perms column is r, w, x (each - when missing), then p or s";
    let slot = |c: char| match c {
        'r' => Some(0),
        'w' => Some(1),
        'x' => Some(2),
        'p' | 's' => Some(3),
        _ => None,
    };
    // The letters of `letters` in column order with every gap filled with `-`
    // ("rx" -> "r-x"), when they are in column order: always a pattern some column
    // holds.
    let gap_filled = |letters: &str| -> Option<String> {
        let slots: Vec<usize> = letters.chars().map(slot).collect::<Option<_>>()?;
        if slots.is_empty() || slots.windows(2).any(|w| w[0] >= w[1]) {
            return None;
        }
        Some(
            (slots[0]..=slots[slots.len() - 1])
                .map(|i| letters.chars().find(|&c| slot(c) == Some(i)).unwrap_or('-'))
                .collect(),
        )
    };
    // Letters in column order but with a gap: fill it with `-` ("rx" -> "r-x").
    if let Some(fixed) = gap_filled(p) {
        return format!("{COLUMN}, so a missing permission needs its -: use {fixed:?}");
    }
    let share = p.find(['p', 's']);
    if p.contains('p') && p.contains('s') || share.is_some_and(|i| i + 1 < p.len()) {
        return "p (private) or s (shared) is the last character of the perms column, \
                and a column has only one of them: use \"p\" or \"s\" alone, or end the \
                pattern with it (\"r-xp\")"
            .to_string();
    }
    // Each letter once, first occurrences kept in order ("rr" -> "r", "rwr" -> "rw").
    let mut letters = String::new();
    for c in p.chars().filter(|&c| c != '-') {
        if !letters.contains(c) {
            letters.push(c);
        }
    }
    let repeated = letters.chars().find(|&c| p.matches(c).count() > 1);
    let rx_hint = if p.contains('r') && p.contains('x') {
        ": read+execute is \"r-x\", any executable region is \"x\""
    } else {
        ""
    };
    match (repeated, gap_filled(&letters)) {
        (Some(c), Some(fixed)) => format!(
            "\"{c}\" is repeated, and a column has each of r, w and x at most once \
             ({COLUMN}): use {fixed:?}"
        ),
        (Some(c), None) => {
            format!("\"{c}\" is repeated and its letters are out of order ({COLUMN}){rx_hint}")
        }
        (None, None) if !letters.is_empty() => {
            format!("its letters are out of order ({COLUMN}){rx_hint}")
        }
        // The letters are in order, so a - is misplaced or extra ("rx-", "-rx",
        // "r-wx"): the letters alone with their gaps filled, when there are any.
        (None, fixed) => {
            let fix = fixed.map_or(String::new(), |f| format!(": use {f:?}"));
            format!(
                "each - stands for one missing r, w or x ({COLUMN}), so no column has \
                 {p:?}{fix}"
            )
        }
    }
}

fn parse_path(v: &Value) -> Result<PathFilter> {
    let p = v.as_str().ok_or_else(|| {
        anyhow!("path must be a string (a substring, or \"[anon]\" for anonymous regions), got {v}")
    })?;
    Ok(match p {
        "" | "[anon]" => PathFilter::Anonymous,
        _ => PathFilter::Substring(p.to_string()),
    })
}

impl MapsQuery {
    /// The query from `maps` arguments. `resolve` turns an address argument (integer,
    /// `0x..`, symbol, register expression) into an address.
    pub(crate) fn parse(
        args: &Value,
        mut resolve: impl FnMut(&Value) -> Result<u64>,
    ) -> Result<Self> {
        let arg = |key: &str| args.get(key).filter(|v| !v.is_null());
        let mut addr_arg = |key: &str| -> Result<Option<u64>> {
            arg(key)
                .map(|v| resolve(v).with_context(|| format!("maps {key}")))
                .transpose()
        };
        let addr = addr_arg("addr")?;
        let from = addr_arg("from")?;
        let limit = match arg("limit") {
            None => None,
            Some(v) => match v.as_u64() {
                Some(n) if (1..=MAPS_LIMIT_MAX).contains(&n) => Some(n as usize),
                _ => bail!("limit must be an integer 1..={MAPS_LIMIT_MAX}, got {v}"),
            },
        };
        Ok(Self {
            perms: arg("perms").map(parse_perms).transpose()?,
            path: arg("path").map(parse_path).transpose()?,
            addr,
            from,
            limit,
        })
    }

    fn matches(&self, m: &MapEntry) -> bool {
        self.perms.as_deref().is_none_or(|p| m.perms.contains(p))
            && self.path.as_ref().is_none_or(|f| f.matches(&m.path))
            && self.addr.is_none_or(|a| m.start <= a && a < m.end)
    }

    /// The `maps` result for `maps` (in address order): the matching rows that end past
    /// `from`, at most `limit` of them, `total` matching rows in the whole map, and
    /// `next_addr_hex` (the first row not returned) when `limit` cut the page short.
    pub(crate) fn select(&self, maps: &[MapEntry]) -> Value {
        let matching: Vec<&MapEntry> = maps.iter().filter(|m| self.matches(m)).collect();
        let from = self.from.unwrap_or(0);
        let mut page = matching.iter().filter(|m| m.end > from);
        let rows: Vec<Value> = page
            .by_ref()
            .take(self.limit.unwrap_or(usize::MAX))
            .map(|m| m.to_json())
            .collect();
        let mut out = json!({ "maps": rows, "total": matching.len() });
        if let Some(next) = page.next() {
            out["next_addr_hex"] = Value::from(format!("0x{:x}", next.start));
        }
        match (self.addr, matching.first()) {
            (Some(addr), None) => out["note"] = Value::from(addr_note(maps, addr)),
            // The region holding `addr` passes the filters but ends at or before `from`.
            (Some(addr), Some(m)) if m.end <= from => {
                out["note"] = Value::from(format!(
                    "the region holding 0x{addr:x} (0x{:x}-0x{:x}) ends at or before \
                     from 0x{from:x}",
                    m.start, m.end
                ))
            }
            _ => {}
        }
        out
    }
}

/// Why `addr` matched no row: no region holds it (naming the unmapped gap around it),
/// or the region holding it does not pass the `perms` / `path` filters.
fn addr_note(maps: &[MapEntry], addr: u64) -> String {
    if let Some(m) = maps.iter().find(|m| m.start <= addr && addr < m.end) {
        let path = if m.path.is_empty() {
            "anonymous"
        } else {
            &m.path
        };
        return format!(
            "the region holding 0x{addr:x} (0x{:x}-0x{:x} {} {path}) does not match perms/path",
            m.start, m.end, m.perms
        );
    }
    let below = maps.iter().rev().find(|m| m.end <= addr).map(|m| m.end);
    let above = maps.iter().find(|m| m.start > addr).map(|m| m.start);
    let gap = match (below, above) {
        (Some(lo), Some(hi)) => format!("in the unmapped gap 0x{lo:x}-0x{hi:x}"),
        (None, Some(hi)) => format!("below the first region, which starts at 0x{hi:x}"),
        (Some(lo), None) => format!("above the last region, which ends at 0x{lo:x}"),
        (None, None) => "and nothing is mapped".to_string(),
    };
    format!("0x{addr:x} is in no mapped region: {gap}")
}

impl DebugSession {
    /// `maps` (#670): `/proc/<pid>/maps` rows filtered by `perms`, `path` and `addr`, and
    /// paged with `from` / `limit`.
    pub fn maps_query(&mut self, args: &Value) -> Result<Value> {
        let q = MapsQuery::parse(args, |v| self.resolve_addr(v))?;
        Ok(q.select(&self.maps()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(start: u64, end: u64, perms: &str, path: &str) -> MapEntry {
        MapEntry {
            start,
            end,
            perms: perms.into(),
            path: path.into(),
        }
    }

    fn sample() -> Vec<MapEntry> {
        vec![
            row(0x400000, 0x401000, "r--p", "/bin/app"),
            row(0x401000, 0x402000, "r-xp", "/bin/app"),
            row(0x402000, 0x403000, "rw-p", "/bin/app"),
            row(0x500000, 0x521000, "rw-p", "[heap]"),
            row(0x7f0000000000, 0x7f0000001000, "rwxp", ""),
            row(0x7f0000001000, 0x7f0000002000, "r-xp", "/lib/libc.so.6"),
            row(
                0x7f0000002000,
                0x7f0000003000,
                "rw-s",
                "/dev/zero (deleted)",
            ),
            row(0x7ffffffde000, 0x7ffffffff000, "rw-p", "[stack]"),
        ]
    }

    /// Integers and `0x..` strings only; anything else is an error, as from the session.
    fn resolve(v: &Value) -> Result<u64> {
        if let Some(n) = v.as_u64() {
            return Ok(n);
        }
        let s = v.as_str().ok_or_else(|| anyhow!("bad address {v}"))?;
        let hex = s
            .strip_prefix("0x")
            .ok_or_else(|| anyhow!("unknown symbol `{s}`"))?;
        Ok(u64::from_str_radix(hex, 16)?)
    }

    fn query(args: Value) -> Value {
        MapsQuery::parse(&args, resolve)
            .unwrap_or_else(|e| panic!("{args}: {e:#}"))
            .select(&sample())
    }

    fn starts(out: &Value) -> Vec<String> {
        out["maps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["start_hex"].as_str().unwrap().to_string())
            .collect()
    }

    fn refused(args: Value) -> String {
        let err = MapsQuery::parse(&args, resolve).expect_err(&args.to_string());
        format!("{err:#}")
    }

    #[test]
    fn no_arguments_returns_every_row_with_total() {
        let out = query(json!({}));
        assert_eq!(out["maps"].as_array().unwrap().len(), 8, "{out}");
        assert_eq!(out["total"], 8);
        assert!(out.get("next_addr_hex").is_none(), "{out}");
        assert!(out.get("note").is_none(), "{out}");
        assert_eq!(out["maps"][1]["perms"], "r-xp");
        assert_eq!(out["maps"][1]["end_hex"], "0x402000");
    }

    #[test]
    fn perms_is_a_substring_of_the_perms_column() {
        assert_eq!(
            starts(&query(json!({ "perms": "x" }))),
            ["0x401000", "0x7f0000000000", "0x7f0000001000"]
        );
        assert_eq!(
            starts(&query(json!({ "perms": "r-x" }))),
            ["0x401000", "0x7f0000001000"]
        );
        assert_eq!(
            starts(&query(json!({ "perms": "w" }))),
            [
                "0x402000",
                "0x500000",
                "0x7f0000000000",
                "0x7f0000002000",
                "0x7ffffffde000"
            ]
        );
        assert_eq!(starts(&query(json!({ "perms": "s" }))), ["0x7f0000002000"]);
        assert_eq!(
            starts(&query(json!({ "perms": "rwxp" }))),
            ["0x7f0000000000"]
        );
        // A pattern that can match but matches nothing here is an empty page, not an error.
        let none = query(json!({ "perms": "-wx" }));
        assert_eq!(none["maps"], json!([]), "{none}");
        assert_eq!(none["total"], 0);
    }

    #[test]
    fn path_is_a_substring_and_anon_or_empty_selects_anonymous_rows() {
        assert_eq!(
            starts(&query(json!({ "path": "libc" }))),
            ["0x7f0000001000"]
        );
        assert_eq!(starts(&query(json!({ "path": "[heap]" }))), ["0x500000"]);
        assert_eq!(
            starts(&query(json!({ "path": "/bin/app" }))),
            ["0x400000", "0x401000", "0x402000"]
        );
        for anon in ["", "[anon]"] {
            assert_eq!(
                starts(&query(json!({ "path": anon }))),
                ["0x7f0000000000"],
                "{anon:?}"
            );
        }
    }

    /// `PR_SET_VMA_ANON_NAME` regions (`[anon:name]`, `[anon_shmem:name]`) are
    /// anonymous too (#731); a path merely containing "anon" is not.
    #[test]
    fn anon_also_selects_named_anonymous_regions() {
        let maps = vec![
            row(0x1000, 0x2000, "rw-p", ""),
            row(0x2000, 0x3000, "r-xp", "[anon:v8 code]"),
            row(0x3000, 0x4000, "rw-s", "[anon_shmem:ring]"),
            row(0x4000, 0x5000, "rw-p", "[heap]"),
            row(0x5000, 0x6000, "r--p", "/tmp/[anon:x]"),
            row(0x6000, 0x7000, "r--p", "/opt/anon.so"),
        ];
        for anon in ["", "[anon]"] {
            let out = MapsQuery::parse(&json!({ "path": anon }), resolve)
                .unwrap()
                .select(&maps);
            assert_eq!(starts(&out), ["0x1000", "0x2000", "0x3000"], "{anon:?}");
            assert_eq!(out["total"], 3);
        }
        let jit = MapsQuery::parse(&json!({ "path": "[anon]", "perms": "x" }), resolve)
            .unwrap()
            .select(&maps);
        assert_eq!(starts(&jit), ["0x2000"], "{jit}");
        // A name is still a substring filter.
        let named = MapsQuery::parse(&json!({ "path": "v8 code" }), resolve)
            .unwrap()
            .select(&maps);
        assert_eq!(starts(&named), ["0x2000"], "{named}");
    }

    /// `addr` inside a matching region, with `from` past that region's end: the page is
    /// empty, `total` still counts it, and a note says why (#731).
    #[test]
    fn from_past_the_addr_region_says_so() {
        let out = query(json!({ "addr": "0x401800", "from": "0x402000" }));
        assert_eq!(out["maps"], json!([]), "{out}");
        assert_eq!(out["total"], 1);
        assert_eq!(
            out["note"],
            "the region holding 0x401800 (0x401000-0x402000) ends at or before from 0x402000"
        );
        // `from` inside the region keeps it, without a note.
        let kept = query(json!({ "addr": "0x401800", "from": "0x401fff" }));
        assert_eq!(starts(&kept), ["0x401000"], "{kept}");
        assert!(kept.get("note").is_none(), "{kept}");
    }

    #[test]
    fn addr_returns_the_single_region_holding_it() {
        for (addr, want) in [
            (json!("0x401000"), "0x401000"),
            (json!("0x401fff"), "0x401000"),
            (json!(0x500010u64), "0x500000"),
            (json!("0x7ffffffde000"), "0x7ffffffde000"),
        ] {
            let out = query(json!({ "addr": addr }));
            assert_eq!(starts(&out), [want], "{addr}: {out}");
            assert_eq!(out["total"], 1, "{out}");
            assert!(out.get("note").is_none(), "{out}");
        }
    }

    #[test]
    fn addr_in_no_region_is_an_empty_page_naming_the_gap() {
        let out = query(json!({ "addr": "0x403000" }));
        assert_eq!(out["maps"], json!([]), "{out}");
        assert_eq!(out["total"], 0);
        assert_eq!(
            out["note"],
            "0x403000 is in no mapped region: in the unmapped gap 0x403000-0x500000"
        );
        let low = query(json!({ "addr": 0x10 }));
        assert_eq!(
            low["note"],
            "0x10 is in no mapped region: below the first region, which starts at 0x400000"
        );
        let high = query(json!({ "addr": "0xffffffffff600000" }));
        assert_eq!(
            high["note"],
            "0xffffffffff600000 is in no mapped region: above the last region, which ends at 0x7ffffffff000"
        );
        let empty = MapsQuery::parse(&json!({ "addr": 1 }), resolve)
            .unwrap()
            .select(&[]);
        assert_eq!(
            empty["note"],
            "0x1 is in no mapped region: and nothing is mapped"
        );
    }

    #[test]
    fn combined_filters_must_all_match() {
        assert_eq!(
            starts(&query(json!({ "perms": "r-x", "path": "/bin/app" }))),
            ["0x401000"]
        );
        assert_eq!(
            starts(&query(json!({ "perms": "w", "path": "[anon]" }))),
            ["0x7f0000000000"]
        );
        let held = query(json!({ "perms": "x", "path": "libc", "addr": "0x7f0000001800" }));
        assert_eq!(starts(&held), ["0x7f0000001000"], "{held}");
        // The region holding addr exists but the other filters exclude it.
        let excluded = query(json!({ "perms": "w", "addr": "0x401800" }));
        assert_eq!(excluded["maps"], json!([]), "{excluded}");
        assert_eq!(
            excluded["note"],
            "the region holding 0x401800 (0x401000-0x402000 r-xp /bin/app) does not match perms/path"
        );
        // Filters, from and limit together.
        let page = query(json!({ "perms": "w", "from": "0x500000", "limit": 2 }));
        assert_eq!(starts(&page), ["0x500000", "0x7f0000000000"], "{page}");
        assert_eq!(page["total"], 5);
        assert_eq!(page["next_addr_hex"], "0x7f0000002000");
    }

    #[test]
    fn from_starts_at_the_region_holding_it_and_limit_pages_on() {
        // A `from` inside a region keeps that region.
        let out = query(json!({ "from": "0x500800", "limit": 1 }));
        assert_eq!(starts(&out), ["0x500000"], "{out}");
        assert_eq!(out["next_addr_hex"], "0x7f0000000000");
        // The last page has no continuation.
        let last = query(json!({ "from": "0x7f0000002000" }));
        assert_eq!(starts(&last), ["0x7f0000002000", "0x7ffffffde000"]);
        assert!(last.get("next_addr_hex").is_none(), "{last}");
        let past = query(json!({ "from": "0x7ffffffff000" }));
        assert_eq!(past["maps"], json!([]), "{past}");
        assert_eq!(past["total"], 8);
    }

    /// 2000 small regions paged with `limit` and `next_addr_hex`, alone and under a
    /// filter: every matching row exactly once, in order, and `total` on every page.
    #[test]
    fn paging_many_regions_visits_every_row_once() {
        let maps: Vec<MapEntry> = (0..2000u64)
            .map(|i| {
                let start = 0x7f0000000000 + i * 0x2000;
                let perms = if i % 3 == 0 { "r-xp" } else { "rw-p" };
                row(start, start + 0x1000, perms, "")
            })
            .collect();
        for (filter, want) in [(json!({}), 2000usize), (json!({ "perms": "x" }), 667)] {
            for limit in [1u64, 7, 64, 1999, 2000] {
                let mut args = filter.clone();
                args["limit"] = json!(limit);
                let mut seen = Vec::new();
                let mut pages = 0;
                loop {
                    let out = MapsQuery::parse(&args, resolve).unwrap().select(&maps);
                    assert_eq!(out["total"], want, "{args}");
                    let rows = out["maps"].as_array().unwrap();
                    assert!(rows.len() as u64 <= limit);
                    seen.extend(rows.iter().map(|r| r["start"].as_u64().unwrap()));
                    pages += 1;
                    match out.get("next_addr_hex") {
                        Some(next) => args["from"] = next.clone(),
                        None => break,
                    }
                }
                let expected: Vec<u64> = maps
                    .iter()
                    .filter(|m| filter.get("perms").is_none() || m.perms.contains('x'))
                    .map(|m| m.start)
                    .collect();
                assert_eq!(seen, expected, "{filter} limit {limit}");
                assert_eq!(
                    pages,
                    want.div_ceil(limit as usize),
                    "{filter} limit {limit}"
                );
            }
        }
    }

    #[test]
    fn invalid_arguments_are_refused_clearly() {
        let cases = [
            (json!({ "perms": "rx" }), "perms \"rx\" can never match"),
            (json!({ "perms": "xr" }), "can never match"),
            (json!({ "perms": "ps" }), "can never match"),
            (json!({ "perms": "" }), "must be 1 to 4 of the characters"),
            (
                json!({ "perms": "r-xp-" }),
                "must be 1 to 4 of the characters",
            ),
            (json!({ "perms": "R" }), "must be 1 to 4 of the characters"),
            (json!({ "perms": 5 }), "perms must be a string"),
            (json!({ "path": 1 }), "path must be a string"),
            (
                json!({ "limit": 0 }),
                "limit must be an integer 1..=65536, got 0",
            ),
            (json!({ "limit": -1 }), "limit must be an integer"),
            (json!({ "limit": "10" }), "limit must be an integer"),
            (json!({ "limit": 65537 }), "limit must be an integer"),
            (
                json!({ "addr": "nosuch" }),
                "maps addr: unknown symbol `nosuch`",
            ),
            (json!({ "from": true }), "maps from: bad address true"),
        ];
        for (args, want) in cases {
            let err = refused(args.clone());
            assert!(err.contains(want), "{args}: {err}");
        }
        // Explicit nulls are the same as leaving the argument out.
        let out = query(
            json!({ "perms": null, "path": null, "addr": null, "from": null, "limit": null }),
        );
        assert_eq!(out["total"], 8);
    }

    /// The "can never match" hint fits the mistake (#731, #736): a missing, misplaced or
    /// extra `-` gets the fixed pattern, a repeated letter is called repeated, `p`/`s`
    /// misuse is explained, and only an r/x mix-up suggests "r-x".
    #[test]
    fn never_match_hints_fit_the_mistake() {
        for (perms, want, not) in [
            ("rx", "use \"r-x\"", "p (private)"),
            ("rp", "use \"r--p\"", "out of order"),
            ("ws", "use \"w-s\"", "out of order"),
            ("rxs", "use \"r-xs\"", "out of order"),
            (
                "ps",
                "p (private) or s (shared) is the last character",
                "\"r-x\" ",
            ),
            ("sp", "a column has only one of them", "\"x\""),
            (
                "pr",
                "p (private) or s (shared) is the last character",
                "out of order",
            ),
            (
                "rws-",
                "p (private) or s (shared) is the last character",
                "out of order",
            ),
            ("xr", "out of order", "p (private)"),
            ("xr", "read+execute is \"r-x\"", "use \""),
            ("wr", "out of order", "r-x"),
            ("xw", "out of order", "r-x"),
            ("----", "each - stands for one missing r, w or x", "use \""),
            ("x-", "each - stands for one missing r, w or x", "r-x"),
            ("x-", "use \"x\"", "out of order"),
            ("r-w", "each - stands for one missing r, w or x", "r-x"),
            ("r-w", "use \"rw\"", "out of order"),
            // A misplaced or extra - gets the letters with their gaps filled (#736).
            ("rx-", "use \"r-x\"", "out of order"),
            ("rx-", "so no column has \"rx-\"", "repeated"),
            ("-rx", "use \"r-x\"", "out of order"),
            ("r-wx", "use \"rwx\"", "out of order"),
            ("-r-x", "use \"r-x\"", "out of order"),
            // A repeated letter is called repeated, not out of order (#736).
            ("rr", "\"r\" is repeated", "out of order"),
            ("rr", "use \"r\"", "p (private)"),
            ("ww", "\"w\" is repeated", "out of order"),
            ("ww", "use \"w\"", "p (private)"),
            ("xx", "\"x\" is repeated", "out of order"),
            ("xx", "use \"x\"", "p (private)"),
            ("r-r", "\"r\" is repeated", "out of order"),
            ("rwr", "use \"rw\"", "out of order"),
            ("rxr", "use \"r-x\"", "out of order"),
            (
                "xrx",
                "\"x\" is repeated and its letters are out of order",
                "use \"",
            ),
            ("xrx", "read+execute is \"r-x\"", "use \""),
        ] {
            let err = refused(json!({ "perms": perms }));
            assert!(
                err.starts_with(&format!("perms {perms:?} can never match: ")),
                "{perms}: {err}"
            );
            assert!(err.contains(want), "{perms}: {err}");
            assert!(!err.contains(not), "{perms}: {err}");
        }
        // Every suggested fix, over every pattern of 1 to 4 valid characters that can
        // never match, is itself a pattern some column holds, with each of the input's
        // letters once, in the input's order.
        let alphabet = ['r', 'w', 'x', 'p', 's', '-'];
        let mut patterns: Vec<String> = vec![String::new()];
        let mut suggested = 0;
        for _ in 0..4 {
            patterns = patterns
                .iter()
                .flat_map(|p| alphabet.iter().map(move |c| format!("{p}{c}")))
                .collect();
            for perms in &patterns {
                let Err(e) = MapsQuery::parse(&json!({ "perms": perms }), resolve) else {
                    continue;
                };
                let err = format!("{e:#}");
                assert!(err.contains("can never match"), "{perms}: {err}");
                // (The p/s hint names two choices, not one fix.)
                let Some(fixed) = err
                    .rsplit_once(": use \"")
                    .and_then(|(_, f)| f.strip_suffix('"'))
                    .filter(|f| !f.contains('"'))
                else {
                    continue;
                };
                suggested += 1;
                assert!(all_perms().any(|c| c.contains(fixed)), "{perms}: {err}");
                assert!(
                    MapsQuery::parse(&json!({ "perms": fixed }), resolve).is_ok(),
                    "{perms}: {err}"
                );
                let mut want = String::new();
                for c in perms.chars().filter(|&c| c != '-') {
                    if !want.contains(c) {
                        want.push(c);
                    }
                }
                let got: String = fixed.chars().filter(|&c| c != '-').collect();
                assert_eq!(got, want, "{perms}: {err}");
            }
        }
        assert!(suggested > 100, "{suggested}");
    }

    #[test]
    fn every_valid_perms_column_is_listed() {
        let cols: Vec<String> = all_perms().collect();
        assert_eq!(cols.len(), 16);
        for c in ["r-xp", "rw-p", "---p", "rwxs", "r--s"] {
            assert!(cols.iter().any(|x| x == c), "{c}");
        }
    }
}
