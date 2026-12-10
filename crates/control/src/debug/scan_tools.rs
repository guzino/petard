// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `search_memory`, `who_points_to` and `telescope` (#505): read-only scans of a
//! stopped target. Bytes come through `ProcPtraceSource` (planted int3 bytes masked
//! back to the originals, unreadable pages as holes), regions and bounds from
//! `crate::memory::scan`, and hit labels from `addr_info`'s classifier.

use super::*;
use crate::memory::scan::{self, Selection, Skipped, Span};
use crate::memory::source::ProcPtraceSource;

/// What a scan tells the memory ledger: one read op per call, with no bytes.
pub struct ScanSummary {
    pub addr: u64,
    pub len: usize,
    pub label: String,
}

/// Bounds and region selection common to the scans.
struct ScanArgs {
    sel: Selection,
    max_hits: usize,
    budget: u64,
}

impl ScanArgs {
    fn parse(args: &Value) -> Result<Self> {
        let sel = Selection::parse(args.get("regions")).map_err(|e| anyhow!(e))?;
        let max_hits = match args.get("max_hits") {
            None | Some(Value::Null) => scan::DEFAULT_HITS,
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=scan::MAX_HITS as u64).contains(n))
                .ok_or_else(|| anyhow!("max_hits must be 1..={}, got {v}", scan::MAX_HITS))?
                as usize,
        };
        let budget = match args.get("max_bytes") {
            None | Some(Value::Null) => scan::DEFAULT_BUDGET,
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=scan::MAX_BUDGET).contains(n))
                .ok_or_else(|| anyhow!("max_bytes must be 1..={}, got {v}", scan::MAX_BUDGET))?,
        };
        Ok(Self {
            sel,
            max_hits,
            budget,
        })
    }
}

/// Matches in one chunk: `(bytes, chunk address, limit)` -> hit addresses below `limit`.
type Finder<'a> = &'a dyn Fn(&[u8], u64, u64) -> Vec<u64>;

/// How one scan went.
struct Scanned {
    hits: Vec<u64>,
    scanned_bytes: u64,
    spans: usize,
    skipped: Vec<Skipped>,
    truncated_by: Option<&'static str>,
}

impl DebugSession {
    /// Planted breakpoints' original bytes, to mask int3s in what a scan reads.
    fn bp_shadow(&self) -> Result<BTreeMap<u64, u8>> {
        Ok(self
            .active_slot()?
            .breakpoints
            .values()
            .filter_map(|bp| Some((bp.addr, bp.original?)))
            .collect())
    }

    /// Reads `spans` in 1 MiB chunks within `budget` bytes, and collects the addresses
    /// `find(chunk_bytes, chunk_base, limit)` returns, up to `max_hits`. A chunk is read
    /// `overlap` bytes past its end so matches across chunks are found once. Hits that
    /// touch a hole (`hit_len` bytes) are dropped; holes are listed as skipped.
    fn scan_spans(
        &self,
        via: Pid,
        regions: &[memory::MemRegion],
        spans: &[Span],
        a: &ScanArgs,
        (overlap, hit_len): (u64, u64),
        find: Finder<'_>,
    ) -> Result<Scanned> {
        let shadow = self.bp_shadow()?;
        let mut out = Scanned {
            hits: Vec::new(),
            scanned_bytes: 0,
            spans: 0,
            skipped: Vec::new(),
            truncated_by: None,
        };
        'spans: for span in spans {
            out.spans += 1;
            let mut cur = span.start;
            while cur < span.end {
                let left = a.budget - out.scanned_bytes;
                if left == 0 {
                    out.truncated_by = Some("max_bytes");
                    break 'spans;
                }
                let step = scan::CHUNK.min(span.end - cur).min(left);
                let read_end = (cur + step + overlap).min(span.end);
                let chunk = ProcPtraceSource::read(
                    via.as_raw(),
                    cur,
                    (read_end - cur) as usize,
                    regions,
                    &shadow,
                );
                for h in chunk.holes.iter().filter(|h| h.addr < cur + step) {
                    let end = (h.addr + h.len).min(cur + step);
                    out.skipped.push(Skipped::new(
                        h.addr,
                        end,
                        &span.label,
                        format!("unreadable ({})", h.reason),
                    ));
                }
                for hit in find(&chunk.bytes, cur, cur + step) {
                    if scan::in_hole(&chunk.holes, hit, hit_len) {
                        continue;
                    }
                    if out.hits.len() == a.max_hits {
                        out.truncated_by = Some("max_hits");
                        break 'spans;
                    }
                    out.hits.push(hit);
                }
                out.scanned_bytes += step;
                cur += step;
            }
        }
        if out.truncated_by.is_none()
            && out.scanned_bytes == a.budget
            && spans.iter().map(|s| s.end - s.start).sum::<u64>() > a.budget
        {
            out.truncated_by = Some("max_bytes");
        }
        Ok(out)
    }

    /// Labels hits with `addr_info`'s classifier and builds the common result.
    fn scan_result(
        &self,
        regions: &[memory::MemRegion],
        resolver: &Resolver,
        s: Scanned,
        a: &ScanArgs,
    ) -> Result<Value> {
        let hits: Vec<Value> = s
            .hits
            .iter()
            .map(|&h| {
                let c = self.classify_with(h, regions, resolver)?;
                Ok(serde_json::json!({
                    "addr": h,
                    "addr_hex": format!("0x{h:x}"),
                    "where": c.summary,
                    "class": c.class,
                }))
            })
            .collect::<Result<_>>()?;
        let mut out = serde_json::json!({
            "hits": hits,
            "hit_count": s.hits.len(),
            "scanned_bytes": s.scanned_bytes,
            "scanned_regions": s.spans,
            "skipped_regions": s.skipped,
            "max_hits": a.max_hits,
            "max_bytes": a.budget,
            "truncated": s.truncated_by.is_some(),
        });
        if let Some(by) = s.truncated_by {
            out["truncated_by"] = by.into();
        }
        Ok(out)
    }

    fn scan_summary(spans: &[Span], s: &Value, what: String) -> ScanSummary {
        let mut labels: Vec<&str> = spans.iter().map(|s| s.label.as_str()).collect();
        labels.dedup();
        ScanSummary {
            addr: spans.first().map(|s| s.start).unwrap_or(0),
            len: s["scanned_bytes"].as_u64().unwrap_or(0) as usize,
            label: format!(
                "{what}: {} hit(s) in {}",
                s["hit_count"],
                if labels.is_empty() {
                    "no regions".to_string()
                } else {
                    labels.join(",")
                }
            ),
        }
    }

    /// `search_memory`: bytes, a string or an integer anywhere in the chosen regions.
    pub fn search_memory(&mut self, args: &Value) -> Result<(Value, ScanSummary)> {
        let pattern = scan::pattern_bytes(args).map_err(|e| anyhow!(e))?;
        let align = match args.get("align") {
            None | Some(Value::Null) => 1,
            Some(v) => v
                .as_u64()
                .filter(|n| [1, 2, 4, 8, 16].contains(n))
                .ok_or_else(|| anyhow!("align must be 1, 2, 4, 8 or 16, got {v}"))?,
        };
        let a = ScanArgs::parse(args)?;
        self.require_live_pid()?;
        let via = self.mem_pid()?;
        let (regions, resolver) = self
            .regions_and_resolver()
            .map_err(|e| self.escalate_gone(e))?;
        let (spans, skipped) = scan::plan(&regions, &a.sel);
        let plen = pattern.len() as u64;
        let mut s = self.scan_spans(
            via,
            &regions,
            &spans,
            &a,
            (plen - 1, plen),
            &|hay, base, limit| scan::find_at(hay, &pattern, base, align, limit),
        )?;
        s.skipped.splice(0..0, skipped);
        let mut out = self.scan_result(&regions, &resolver, s, &a)?;
        out["pattern_hex"] = hex::encode(&pattern).into();
        let summary = Self::scan_summary(&spans, &out, format!("search {} B", pattern.len()));
        Ok((out, summary))
    }

    /// `who_points_to`: 8-byte aligned words whose value is in `[addr, addr + len)`.
    pub fn who_points_to(&mut self, addr: u64, args: &Value) -> Result<(Value, ScanSummary)> {
        let len = match args.get("len") {
            None | Some(Value::Null) => 1,
            Some(v) => v
                .as_u64()
                .filter(|n| *n >= 1)
                .ok_or_else(|| anyhow!("len must be a positive integer, got {v}"))?,
        };
        let hi = addr
            .checked_add(len)
            .ok_or_else(|| anyhow!("0x{addr:x} + {len} overflows"))?;
        let a = ScanArgs::parse(args)?;
        self.require_live_pid()?;
        let via = self.mem_pid()?;
        let (regions, resolver) = self
            .regions_and_resolver()
            .map_err(|e| self.escalate_gone(e))?;
        let (spans, skipped) = scan::plan(&regions, &a.sel);
        // 7 bytes of overlap: a word that starts before a chunk's end (chunks start
        // unaligned when the range does) is read whole with the chunk it starts in.
        let mut s = self.scan_spans(via, &regions, &spans, &a, (7, 8), &|hay, base, limit| {
            scan::words_in(hay, base, addr, hi)
                .into_iter()
                .filter(|w| *w < limit)
                .collect()
        })?;
        s.skipped.splice(0..0, skipped);
        let mut out = self.scan_result(&regions, &resolver, s, &a)?;
        // Each hit's value: which byte of the target range it points at.
        let shadow = self.bp_shadow()?;
        if let Some(hits) = out["hits"].as_array_mut() {
            for h in hits {
                let at = h["addr"].as_u64().unwrap_or(0);
                let chunk = ProcPtraceSource::read(via.as_raw(), at, 8, &regions, &shadow);
                let v = u64::from_le_bytes(chunk.bytes[..8].try_into().unwrap_or([0; 8]));
                h["value_hex"] = format!("0x{v:x}").into();
                h["target_offset"] = v.saturating_sub(addr).into();
            }
        }
        out["target"] = serde_json::json!({
            "addr_hex": format!("0x{addr:x}"),
            "len": len,
            "where": self.classify_with(addr, &regions, &resolver)?.summary,
        });
        let summary = Self::scan_summary(&spans, &out, format!("pointers to 0x{addr:x}+{len}"));
        Ok((out, summary))
    }

    /// `telescope`: each of `words` words from `addr`, followed as a pointer chain up to
    /// `depth` dereferences, labelled, stopping at NULL, a non-pointer, a string, or a
    /// cycle.
    pub fn telescope(&mut self, addr: u64, words: u64, depth: u64) -> Result<(Value, ScanSummary)> {
        if !(1..=64).contains(&words) {
            bail!("words must be 1..=64, got {words}");
        }
        if !(1..=16).contains(&depth) {
            bail!("depth must be 1..=16, got {depth}");
        }
        self.require_live_pid()?;
        let via = self.mem_pid()?;
        let (regions, resolver) = self
            .regions_and_resolver()
            .map_err(|e| self.escalate_gone(e))?;
        let shadow = self.bp_shadow()?;
        let read = |at: u64, n: u64| -> Option<Vec<u8>> {
            let r = regions.iter().find(|r| r.start <= at && at < r.end)?;
            if !r.perms.starts_with('r') || at.checked_add(n)? > r.end {
                return None;
            }
            let chunk = ProcPtraceSource::read(via.as_raw(), at, n as usize, &regions, &shadow);
            chunk.holes.is_empty().then_some(chunk.bytes)
        };
        let points_into = |v: u64| {
            regions
                .iter()
                .any(|r| (r.start <= v && v < r.end) && r.perms.starts_with('r'))
        };
        let base = read(addr, words * 8).ok_or_else(|| {
            anyhow!(
                "0x{addr:x}..0x{:x} is not readable: {}",
                addr.saturating_add(words * 8),
                self.classify_with(addr, &regions, &resolver)
                    .map(|c| c.summary)
                    .unwrap_or_default()
            )
        })?;
        let mut rows = Vec::new();
        for i in 0..words {
            let off = i * 8;
            let mut v = u64::from_le_bytes(base[off as usize..off as usize + 8].try_into()?);
            let mut chain = Vec::new();
            let mut visited = BTreeSet::from([addr + off]);
            let mut string = None;
            let end = loop {
                if v == 0 {
                    chain.push(serde_json::json!({ "value_hex": "0x0", "label": "NULL" }));
                    break "null";
                }
                let c = self.classify_with(v, &regions, &resolver)?;
                let pointer = !matches!(c.class, "unmapped" | "null_page" | "guard" | "no_access");
                chain.push(serde_json::json!({
                    "value_hex": format!("0x{v:x}"),
                    "label": if pointer { c.summary.clone() } else { String::new() },
                }));
                if !pointer {
                    break "value";
                }
                if !visited.insert(v) {
                    break "cycle";
                }
                // What v points at: another pointer (or NULL) continues the chain; else
                // printable bytes end it as a string.
                let next =
                    read(v, 8).map(|b| u64::from_le_bytes(b[..8].try_into().unwrap_or([0; 8])));
                let points_on = next.is_some_and(|n| n == 0 || points_into(n));
                if !points_on {
                    let preview = read(v, 48)
                        .or_else(|| read(v, 8))
                        .or_else(|| read(v, 4))
                        .and_then(|b| scan::string_preview(&b));
                    if let Some(p) = preview {
                        string = Some(p);
                        break "string";
                    }
                }
                let Some(next) = next else {
                    break "unreadable";
                };
                if chain.len() as u64 > depth {
                    break "depth";
                }
                v = next;
            };
            let mut line = format!("+0x{off:02x}:");
            for (k, link) in chain.iter().enumerate() {
                let sep = if k == 0 { " " } else { " -> " };
                if link["label"] == "NULL" {
                    line.push_str(&format!("{sep}NULL"));
                } else if text_of(&link["label"]).is_empty() {
                    line.push_str(&format!("{sep}{}", text_of(&link["value_hex"])));
                } else {
                    line.push_str(&format!(
                        "{sep}{} <{}>",
                        text_of(&link["value_hex"]),
                        text_of(&link["label"])
                    ));
                }
            }
            match end {
                "cycle" => line.push_str(" (cycle)"),
                "depth" => line.push_str(" -> ..."),
                "string" => {
                    line.push_str(&format!(" -> {:?}", string.as_deref().unwrap_or_default()))
                }
                _ => {}
            }
            let mut row = serde_json::json!({
                "offset": off,
                "addr_hex": format!("0x{:x}", addr + off),
                "chain": chain,
                "end": end,
                "line": line,
            });
            if let Some(s) = string {
                row["string"] = s.into();
            }
            rows.push(row);
        }
        let out = serde_json::json!({
            "addr_hex": format!("0x{addr:x}"),
            "where": self.classify_with(addr, &regions, &resolver)?.summary,
            "words": rows,
        });
        let summary = ScanSummary {
            addr,
            len: (words * 8) as usize,
            label: format!("telescope {words} word(s), depth {depth}"),
        };
        Ok((out, summary))
    }
}

fn text_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
