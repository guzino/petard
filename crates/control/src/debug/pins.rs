// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pinned memory ranges and what changed in them between stops (#501).
//!
//! `pin_memory` records a range (by address, or by a DWARF type's size) and its bytes.
//! Every stop handed back to the agent (`continue`, `step`) re-reads each pin of that
//! target with one `process_vm_readv` and lists in `stop_reason.changed` what differs
//! from the previous stop: per field when the pin has a type, else per byte span. The
//! stop also carries `maps_changed`, the mappings added and removed since the previous
//! stop. Auto-resumed hits (log breakpoints, false conditions) are never annotated, so
//! they read nothing. `memory_diff` compares on demand: against the previous stop, the
//! bytes at pin time, or the same range in another traced target (a fork child).
//!
//! Pins belong to a target pid. An exec drops them (the old image's addresses name
//! nothing in the new one; the stop lists them in `pins_dropped`); a pin whose range
//! cannot be read stays a pin and reports `unreadable`. When only some of its pages
//! read (half of it unmapped), the pages that do are still compared, and the others
//! are named in `unreadable_ranges` (#837). Pins of a target that exited keep their
//! last snapshot, marked `ended`, until the next `pin_memory` or `unpin_memory`; detach
//! and reset drop them. Either way they never bind to a later target that reuses the
//! pid (#837). The caps are per session.

use super::type_layout::kind_value;
use super::*;
use unicode_properties::{GeneralCategoryGroup, UnicodeEmoji, UnicodeGeneralCategory};

/// At most this many pins in the session.
pub(super) const MAX_PINS: usize = 32;
/// At most this many pinned bytes in the session.
pub(super) const MAX_PIN_BYTES: usize = 64 * 1024;
/// `stop_reason.changed` lists at most this many rows; `changed_total` counts them all.
const STOP_ROWS: usize = 20;
/// `memory_diff` lists at most this many rows.
const DIFF_ROWS: usize = 200;
/// `maps_changed` names at most this many added and this many removed regions.
const MAPS_ROWS: usize = 5;
/// Old and new bytes are shown up to this many bytes per row.
const HEX_BYTES: usize = 32;
/// Changed bytes this close (fewer equal bytes between them) are one span.
const SPAN_GAP: usize = 4;
/// Nested members are expanded this deep for field attribution.
const TYPE_DEPTH: usize = 8;
/// A label is at most this many characters: it is copied into every changed row (#837).
pub(super) const MAX_LABEL_CHARS: usize = 128;
/// Pages of a pin that cannot be read whole are read one by one, at this size.
const PAGE: u64 = 4096;

/// One leaf member of a pin's type: where its bytes are and how they read.
#[derive(Debug, Clone)]
struct Field {
    name: String,
    offset: usize,
    size: usize,
    /// `signed`, `unsigned`, `float` or `pointer` for scalars.
    kind: Option<&'static str>,
    /// `(bit_offset, bit_size)` from the start of the pin, for a bitfield.
    bits: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
struct Pin {
    id: u64,
    pid: i32,
    addr: u64,
    len: usize,
    type_name: Option<String>,
    label: Option<String>,
    fields: Vec<Field>,
    /// The bytes when it was pinned.
    pinned: Vec<u8>,
    /// The bytes at the last stop reported (or at pin time).
    last: Vec<u8>,
    /// Why the range (or part of it) could not be read at the last stop, until it can be
    /// again.
    unreadable: Option<String>,
    /// Why its target left the session (`exited`, `signaled`, ...): the pin keeps its
    /// snapshot but never binds to a later target with the same pid (#837).
    ended: Option<String>,
}

impl Pin {
    /// Whether the pin still names memory of a target of this session.
    fn bound(&self, targets: &BTreeMap<i32, TargetSlot>) -> bool {
        self.ended.is_none() && targets.contains_key(&self.pid)
    }
}

/// A pin's range read now: whole, or page by page when that fails (#837).
struct PinRead {
    /// The bytes; a page that could not be read keeps the previous bytes (`fallback`), so
    /// it shows no change.
    bytes: Vec<u8>,
    /// Pin offsets of the pages that could not be read, `[start, end)`, merged.
    unreadable: Vec<(usize, usize)>,
    /// The first error.
    error: Option<String>,
}

impl PinRead {
    /// Nothing of the range could be read.
    fn none(&self) -> bool {
        self.unreadable.len() == 1 && self.unreadable[0] == (0, self.bytes.len())
    }

    /// `["+0x1000..+0x1fff"]`, inclusive like `span`.
    fn ranges(&self) -> Vec<String> {
        self.unreadable
            .iter()
            .map(|(s, e)| format!("+0x{s:x}..+0x{:x}", e - 1))
            .collect()
    }

    /// What the stop and `list_pins` say about it, `None` when all of it read.
    fn why(&self) -> Option<String> {
        let error = self.error.as_deref().unwrap_or("unreadable");
        if self.unreadable.is_empty() {
            None
        } else if self.none() {
            Some(error.to_string())
        } else {
            Some(format!("{} unreadable: {error}", self.ranges().join(", ")))
        }
    }
}

/// Read `len` bytes at `addr` through `read`: whole when it can, else each page alone,
/// with the pages that fail taken from `fallback` (#837).
fn read_pin_pages(
    addr: u64,
    fallback: &[u8],
    mut read: impl FnMut(u64, &mut [u8]) -> Result<()>,
) -> PinRead {
    let len = fallback.len();
    let mut bytes = vec![0u8; len];
    let error = match read(addr, &mut bytes) {
        Ok(()) => {
            return PinRead {
                bytes,
                unreadable: Vec::new(),
                error: None,
            }
        }
        Err(e) => format!("{e:#}"),
    };
    let mut unreadable: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while at < len {
        let page_end = (addr.wrapping_add(at as u64) / PAGE + 1).wrapping_mul(PAGE);
        let take = (page_end.wrapping_sub(addr.wrapping_add(at as u64)) as usize).min(len - at);
        let take = if take == 0 { len - at } else { take };
        let chunk = &mut bytes[at..at + take];
        if read(addr.wrapping_add(at as u64), chunk).is_err() {
            chunk.copy_from_slice(&fallback[at..at + take]);
            match unreadable.last_mut() {
                Some((_, end)) if *end == at => *end = at + take,
                _ => unreadable.push((at, at + take)),
            }
        }
        at += take;
    }
    PinRead {
        bytes,
        unreadable,
        error: Some(error),
    }
}

/// A character a label may not hold (#864): a control character but tab (C0, DEL, C1),
/// a line or paragraph separator, the bidi controls, which reorder the text around them
/// (an override can make a label read backwards), and the Unicode tag characters
/// (U+E0000..U+E007F), which render as nothing and can carry hidden text after visible
/// text, and the unassigned rest of that block but the variation selectors supplement
/// (U+E0080..U+E00FF, U+E01F0..U+E0FFF): default-ignorable, so they too render as nothing.
fn label_refuses(c: char) -> bool {
    (c.is_control() && c != '\t')
        || matches!(
            c,
            '\u{2028}'
                | '\u{2029}'
                | '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{E0000}'..='\u{E007F}'
        )
        || is_unassigned_ignorable(c)
}

/// The unassigned code points of the tags and variation selectors block (U+E0080..U+E00FF,
/// U+E01F0..U+E0FFF): Default_Ignorable_Code_Point, so shown as nothing even by a
/// renderer that does not know them (#864).
fn is_unassigned_ignorable(c: char) -> bool {
    matches!(c, '\u{E0080}'..='\u{E00FF}' | '\u{E01F0}'..='\u{E0FFF}')
}

/// Whether `c` is a format character, General_Category=Cf (Unicode 15.1): invisible,
/// or shown only as part of the text around it.
fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Whether `c` is Default_Ignorable_Code_Point (Unicode 15.1), assigned or not: a
/// renderer shows nothing for it, even for one it does not know.
fn is_default_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFF8}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Whether `c` is a noncharacter: U+FDD0..U+FDEF and the last two code points of every
/// plane (U+FFFE, U+FFFF, .. U+10FFFF). Never text; shown as nothing or a box.
fn is_noncharacter(c: char) -> bool {
    let u = c as u32;
    (0xFDD0..=0xFDEF).contains(&u) || u & 0xFFFE == 0xFFFE
}

/// A character that renders as nothing (#864): whitespace, every format character
/// ([`is_format`]), every default-ignorable code point, assigned or not
/// ([`is_default_ignorable`]: the combining grapheme joiner, Hangul fillers, Khmer
/// inherent vowels, Mongolian free variation selectors, variation selectors, ...), the
/// noncharacters, the braille blank and the Khitan small script filler. A label made
/// only of these shows as blank.
fn renders_blank(c: char) -> bool {
    c.is_whitespace()
        || is_format(c)
        || is_default_ignorable(c)
        || is_noncharacter(c)
        || matches!(c, '\u{2800}' | '\u{16FE4}')
}

/// Whether `label` shows as blank: every character renders as nothing
/// ([`renders_blank`]), except that a Hangul vowel or final jamo right after the vowel
/// filler U+1160 (no leading consonant) is part of that empty syllable too.
fn label_blank(label: &str) -> bool {
    let mut after_filler = false;
    label.chars().all(|c| {
        let jamo = matches!(c, '\u{1160}'..='\u{11FF}' | '\u{D7B0}'..='\u{D7FF}');
        let blank = renders_blank(c) || (after_filler && jamo);
        after_filler = (c == '\u{1160}' || after_filler) && jamo;
        blank
    })
}

/// Whether `c` is Extended_Pictographic as an emoji sequence uses it: an emoji character
/// (Emoji=Yes) that is not ASCII (the keycap bases), a regional indicator or a skin-tone
/// modifier.
fn is_pictographic(c: char) -> bool {
    !c.is_ascii()
        && c.is_emoji_char()
        && !matches!(c, '\u{1F1E6}'..='\u{1F1FF}' | '\u{1F3FB}'..='\u{1F3FF}')
}

/// A CJK unified or compatibility ideograph: the only bases an ideographic variation
/// selector (U+E0100..U+E01EF) picks a glyph for.
fn is_cjk_ideograph(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFF}'
    )
}

/// A Mongolian (or Todo, Sibe, Manchu) letter: the only bases a Mongolian free variation
/// selector picks a glyph for.
fn is_mongolian_letter(c: char) -> bool {
    matches!(c, '\u{1820}'..='\u{1878}' | '\u{1880}'..='\u{1884}' | '\u{1887}'..='\u{18A8}' | '\u{18AA}')
}

/// Where a variation selector may stand (#864): it picks a glyph for the character right
/// before it, so that one must be a base it can pick for: a standardized one (U+FE00..
/// U+FE0F) a visible character that is not a mark (a letter, symbol, digit or emoji), an
/// ideographic one (U+E0100..U+E01EF) a CJK ideograph, a Mongolian free one a Mongolian
/// letter. Anywhere else it selects nothing and only carries data. `None` for a character
/// that is not a variation selector.
fn variation_selector_fits(c: char, prev: Option<char>) -> Option<bool> {
    let fits = |base: fn(char) -> bool| prev.is_some_and(base);
    match c {
        '\u{FE00}'..='\u{FE0F}' => Some(fits(|p| {
            !renders_blank(p) && p.general_category_group() != GeneralCategoryGroup::Mark
        })),
        '\u{E0100}'..='\u{E01EF}' => Some(fits(is_cjk_ideograph)),
        '\u{180B}'..='\u{180D}' | '\u{180F}' => Some(fits(is_mongolian_letter)),
        _ => None,
    }
}

/// Whether the invisible `chars[i]` is part of a well-formed emoji sequence (#864): a
/// zero-width joiner between two pictographs (the left one may carry VS16 or a skin-tone
/// modifier), or VS16 or VS15 right after a pictograph or a keycap base (0-9, #, *).
fn in_emoji_sequence(chars: &[char], i: usize) -> bool {
    let before = |k: usize| i.checked_sub(k).map(|j| chars[j]);
    match chars[i] {
        '\u{200D}' => {
            let left = match before(1) {
                Some('\u{FE0F}' | '\u{1F3FB}'..='\u{1F3FF}') => before(2),
                other => other,
            };
            left.is_some_and(is_pictographic)
                && chars.get(i + 1).copied().is_some_and(is_pictographic)
        }
        '\u{FE0E}' | '\u{FE0F}' => {
            before(1).is_some_and(|p| is_pictographic(p) || matches!(p, '0'..='9' | '#' | '*'))
        }
        _ => false,
    }
}

/// A label as stored. Refused: one longer than [`MAX_LABEL_CHARS`] (#837), one that
/// renders blank (empty, whitespace or invisible characters only), and one with a
/// control, separator or bidi control character (#864): it is shown on every row, where
/// it would only read as escapes, blank or reordered. Also refused, as they can carry
/// hidden text after visible text: a variation selector not right after a base it applies
/// to ([`variation_selector_fits`]), and more invisible characters than visible ones,
/// those of a well-formed emoji sequence aside ([`in_emoji_sequence`]).
fn pin_label(label: Option<&str>) -> Result<Option<String>> {
    let Some(label) = label else {
        return Ok(None);
    };
    // Refused characters first: a label of tag characters only is named as such, not
    // as blank.
    if let Some(c) = label.chars().find(|&c| label_refuses(c)) {
        if is_unassigned_ignorable(c) {
            bail!(
                "label has the unassigned code point U+{:04X}: the rest of the tags and \
                 variation selectors block renders as nothing and can carry hidden text, so \
                 none of it is allowed",
                c as u32
            );
        }
        if ('\u{E0000}'..='\u{E007F}').contains(&c) {
            bail!(
                "label has the tag character U+{:04X}: tag characters render as nothing and \
                 can carry hidden text, so none are allowed; that includes the subdivision \
                 flags (England, Scotland, Wales), which are built from them: name the place \
                 instead",
                c as u32
            );
        }
        bail!(
            "label has the control character U+{:04X}: no control, line separator, bidi \
             control or tag characters (tab is allowed)",
            c as u32
        );
    }
    if label_blank(label) {
        bail!(
            "label is empty or only whitespace or invisible characters: give some text, or \
             leave label out"
        );
    }
    let chars: Vec<char> = label.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| chars[j]);
        if variation_selector_fits(c, prev) == Some(false) {
            let after = match prev {
                Some(p) => format!("after U+{:04X}", p as u32),
                None => "at the start".to_string(),
            };
            bail!(
                "label has the variation selector U+{:04X} {after}: a variation selector picks \
                 a glyph for the character right before it (U+FE00..U+FE0F a visible \
                 character that is not a mark, U+E0100..U+E01EF a CJK ideograph, a Mongolian \
                 one a Mongolian letter); anywhere else it selects nothing and can carry \
                 hidden text",
                c as u32
            );
        }
    }
    // Invisible characters carry data unless a visible one is there for each (#864):
    // whitespace shows as space, and the joiners and selectors of a well-formed emoji
    // sequence are part of the emoji.
    let visible = chars.iter().filter(|&&c| !renders_blank(c)).count();
    let invisible = (0..chars.len())
        .filter(|&i| {
            let c = chars[i];
            renders_blank(c) && !c.is_whitespace() && !in_emoji_sequence(&chars, i)
        })
        .count();
    if invisible > visible {
        bail!(
            "label has {invisible} invisible characters for {visible} visible ones: at most \
             one per visible character (joiners and selectors inside an emoji sequence do \
             not count), more can carry hidden text"
        );
    }
    let chars = chars.len();
    if chars > MAX_LABEL_CHARS {
        bail!(
            "label is {chars} characters; at most {MAX_LABEL_CHARS} (it is copied into every \
             changed row)"
        );
    }
    Ok(Some(label.to_string()))
}

/// The session's pins and each target's mappings at its last reported stop.
#[derive(Default)]
pub(super) struct PinStore {
    pins: BTreeMap<u64, Pin>,
    next_id: u64,
    /// Region identities (`start-end perms offset inode path`) at the last stop, by pid.
    maps: HashMap<i32, Vec<String>>,
    /// Pins an exec dropped, by pid, for the next stop's `pins_dropped`.
    dropped: HashMap<i32, Vec<Value>>,
}

impl PinStore {
    fn bytes(&self) -> usize {
        self.pins.values().map(|p| p.len).sum()
    }

    /// An exec in `pid`: its pins name the old image's memory, so they go, and the next
    /// stop lists them; its mappings start over.
    pub(super) fn exec(&mut self, pid: i32) {
        let gone: Vec<u64> = self
            .pins
            .values()
            .filter(|p| p.pid == pid)
            .map(|p| p.id)
            .collect();
        for id in gone {
            if let Some(p) = self.pins.remove(&id) {
                let mut row = serde_json::json!({
                    "pin": p.id,
                    "addr_hex": format!("0x{:x}", p.addr),
                    "len": p.len,
                    "reason": "exec",
                });
                if let Some(label) = &p.label {
                    row["label"] = label.clone().into();
                }
                self.dropped.entry(pid).or_default().push(row);
            }
        }
        self.maps.remove(&pid);
    }

    /// Target `pid` left the session as `state` (#837). Its pins never bind to a later
    /// target with the same pid: after an exit (or a kill the session did not do) they
    /// keep their snapshot as `ended`; on detach, reset and the rest they go, with any
    /// `pins_dropped` not yet reported. Its mappings baseline goes either way.
    pub(super) fn forget(&mut self, pid: i32, state: &str) {
        let keep = matches!(state, "exited" | "signaled" | "gone" | "dead");
        self.pins
            .retain(|_, p| p.pid != pid || p.ended.is_some() || keep);
        for p in self.pins.values_mut() {
            if p.pid == pid && p.ended.is_none() {
                p.ended = Some(state.to_string());
            }
        }
        self.maps.remove(&pid);
        if !keep {
            self.dropped.remove(&pid);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `bytes` as hex, at most `HEX_BYTES` of them.
fn hex_capped(bytes: &[u8]) -> String {
    hex(&bytes[..bytes.len().min(HEX_BYTES)])
}

fn region_key(r: &memory::MemRegion) -> String {
    format!(
        "0x{:x}-0x{:x} {} {:x} {} {}",
        r.start, r.end, r.perms, r.offset, r.inode, r.path
    )
}

/// A region as the agent reads it: `0x..-0x.. perms path` (`anon` when it has none).
fn region_line(key: &str) -> String {
    let mut parts = key.splitn(5, ' ');
    let range = parts.next().unwrap_or_default();
    let perms = parts.next().unwrap_or_default();
    let path = parts.nth(2).filter(|p| !p.is_empty()).unwrap_or("anon");
    format!("{range} {perms} {path}")
}

/// The value of `field` in `bytes` (the whole pin), or `None` when it is not a scalar.
fn field_value(field: &Field, bytes: &[u8]) -> Option<String> {
    let at = |off: usize, n: usize| -> Option<u64> {
        let slice = bytes.get(off..off + n)?;
        let mut word = [0u8; 8];
        word[..n].copy_from_slice(slice);
        Some(u64::from_le_bytes(word))
    };
    if let Some((bit_offset, bit_size)) = field.bits {
        if bit_size == 0 || bit_size > 56 {
            return None;
        }
        let first = (bit_offset / 8) as usize;
        let shift = bit_offset % 8;
        let n = ((shift + bit_size).div_ceil(8) as usize).min(8);
        let raw = at(first, n)? >> shift;
        return Some(format!("{}", raw & ((1u64 << bit_size) - 1)));
    }
    match (field.kind, field.size) {
        (Some(kind), n @ 1..=8) => Some(kind_value(at(field.offset, n)?, n as u64, kind)),
        _ => None,
    }
}

/// The byte range of `field` inside a pin of `len` bytes.
fn field_bytes(field: &Field, len: usize) -> std::ops::Range<usize> {
    let (start, end) = match field.bits {
        Some((bit_offset, bit_size)) => (
            (bit_offset / 8) as usize,
            (bit_offset + bit_size).div_ceil(8) as usize,
        ),
        None => (field.offset, field.offset + field.size),
    };
    start.min(len)..end.min(len)
}

/// What differs between `old` and `new` (the same pin's bytes): one row per changed
/// field when the pin has a type (bytes no field covers, padding, as spans), else one
/// row per span of changed bytes.
fn diff_rows(pin: &Pin, old: &[u8], new: &[u8]) -> Vec<Value> {
    let len = old.len().min(new.len());
    let mut rows = Vec::new();
    // The common case, one compare: nothing changed.
    if old[..len] == new[..len] {
        return rows;
    }
    let mut covered = vec![false; len];
    let base = |row: &mut Value| {
        row["pin"] = pin.id.into();
        if let Some(label) = &pin.label {
            row["label"] = label.clone().into();
        }
    };
    for field in &pin.fields {
        let range = field_bytes(field, len);
        if range.is_empty() {
            continue;
        }
        let changed = old[range.clone()] != new[range.clone()];
        let bits_changed = field
            .bits
            .is_some_and(|_| field_value(field, old) != field_value(field, new));
        for c in &mut covered[range.clone()] {
            *c = true;
        }
        if !(changed && (field.bits.is_none() || bits_changed)) {
            continue;
        }
        let mut row = serde_json::json!({});
        base(&mut row);
        row["field"] = field.name.clone().into();
        row["addr_hex"] = format!("0x{:x}", pin.addr + range.start as u64).into();
        match (field_value(field, old), field_value(field, new)) {
            (Some(o), Some(n)) => {
                row["old"] = o.into();
                row["new"] = n.into();
            }
            _ => {
                row["old_hex"] = hex_capped(&old[range.clone()]).into();
                row["new_hex"] = hex_capped(&new[range.clone()]).into();
                if range.len() > HEX_BYTES {
                    row["bytes"] = range.len().into();
                }
            }
        }
        rows.push(row);
    }
    let mut i = 0;
    while i < len {
        if covered[i] || old[i] == new[i] {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        let mut j = i + 1;
        while j < len && j - end <= SPAN_GAP {
            if !covered[j] && old[j] != new[j] {
                end = j;
            }
            j += 1;
        }
        let mut row = serde_json::json!({});
        base(&mut row);
        row["addr_hex"] = format!("0x{:x}", pin.addr + start as u64).into();
        row["span"] = format!("+0x{start:x}..+0x{end:x}").into();
        row["old_hex"] = hex_capped(&old[start..=end]).into();
        row["new_hex"] = hex_capped(&new[start..=end]).into();
        if end + 1 - start > HEX_BYTES {
            row["bytes"] = (end + 1 - start).into();
        }
        rows.push(row);
        i = end + 1;
    }
    rows
}

/// Changed-byte spans between two copies of the memory at `addr`, as untyped pin rows
/// without a pin (`addr_hex`, `span`, `old_hex`, `new_hex`, `bytes`): `dirty_pages`
/// diffs (#502).
pub(super) fn byte_spans(addr: u64, old: &[u8], new: &[u8]) -> Vec<Value> {
    let pin = Pin {
        id: 0,
        pid: 0,
        addr,
        len: old.len(),
        type_name: None,
        label: None,
        fields: Vec::new(),
        pinned: Vec::new(),
        last: Vec::new(),
        unreadable: None,
        ended: None,
    };
    let mut rows = diff_rows(&pin, old, new);
    for row in &mut rows {
        if let Some(o) = row.as_object_mut() {
            o.remove("pin");
        }
    }
    rows
}

/// The leaf members of a type layout, for field attribution: members that have members
/// of their own (`hdr` of `hdr.len`, a base class) are covered by those.
fn leaf_fields(members: &[crate::symbols::Member]) -> Vec<Field> {
    let parent = |name: &str| {
        members.iter().any(|m| {
            m.name.len() > name.len()
                && m.name.starts_with(name)
                && matches!(m.name.as_bytes()[name.len()], b'.' | b'[')
        })
    };
    members
        .iter()
        .filter(|m| !parent(&m.name))
        .filter_map(|m| {
            let offset = m.offset? as usize;
            let bits = m.bit_size.zip(m.bit_offset).map(|(size, off)| (off, size));
            let size = match bits {
                Some(_) => 0,
                None => m.size? as usize,
            };
            Some(Field {
                name: m.name.clone(),
                offset,
                size,
                kind: m.kind.map(|k| k.as_str()),
                bits,
            })
        })
        .collect()
}

impl DebugSession {
    /// The bytes of `len` at `addr` in target `pid`, read through a task that can reach
    /// its memory.
    fn read_pin_range(&self, pid: i32, addr: u64, len: usize) -> Result<Vec<u8>> {
        let slot = self
            .targets
            .get(&pid)
            .ok_or_else(|| anyhow!("pid {pid} is not a target of this session"))?;
        let mut buf = vec![0u8; len];
        read_proc_mem(slot.mem_task(), addr, &mut buf)?;
        Ok(buf)
    }

    /// Pins of targets that are gone keep their snapshot until the agent pins or unpins
    /// again.
    fn prune_pins_of_gone_targets(&mut self) {
        let targets = &self.targets;
        self.pins.pins.retain(|_, p| p.bound(targets));
        self.pins.maps.retain(|pid, _| targets.contains_key(pid));
        self.pins.dropped.retain(|pid, _| targets.contains_key(pid));
    }

    fn pin_json(&self, p: &Pin) -> Value {
        let mut v = serde_json::json!({
            "pin_id": p.id,
            "target": memory::target_id(p.pid),
            "live": p.bound(&self.targets),
            "addr": p.addr,
            "addr_hex": format!("0x{:x}", p.addr),
            "len": p.len,
        });
        if let Some(t) = &p.type_name {
            v["type"] = t.clone().into();
            v["fields"] = p.fields.len().into();
        }
        if let Some(label) = &p.label {
            v["label"] = label.clone().into();
        }
        if let Some(why) = &p.unreadable {
            v["unreadable"] = true.into();
            v["error"] = why.clone().into();
        }
        if let Some(state) = &p.ended {
            v["ended"] = state.clone().into();
        }
        v
    }

    /// `pin_memory`: pin `len` bytes at `addr` of the active target, or `sizeof(type)`
    /// when only `type` is given, and keep their bytes.
    pub fn pin_memory(
        &mut self,
        addr_arg: &Value,
        len: Option<u64>,
        type_name: Option<&str>,
        label: Option<&str>,
    ) -> Result<Value> {
        let pid = self.require_live_pid()?.as_raw();
        let label = pin_label(label)?;
        self.prune_pins_of_gone_targets();
        let addr = self.resolve_addr(addr_arg)?;
        let type_name = type_name.map(str::trim).filter(|t| !t.is_empty());
        let (resolved, fields, type_size) = match type_name {
            Some(name) => {
                let path = self
                    .resolver()?
                    .main_module_path()
                    .map_err(|e| anyhow!(e))?;
                let (resolved, size, members) =
                    crate::symbols::type_layout_live(&path, name, TYPE_DEPTH, None)?;
                (Some(resolved), leaf_fields(&members), size)
            }
            None => (None, Vec::new(), None),
        };
        let len = match (len, type_size) {
            (Some(n), _) => n,
            (None, Some(n)) => n,
            (None, None) if resolved.is_some() => {
                bail!(
                    "type {} has no size in DWARF; pass len",
                    resolved.unwrap_or_default()
                )
            }
            (None, None) => bail!("len required (or a type whose size gives it)"),
        };
        if len == 0 {
            bail!("len must be at least 1");
        }
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        if self.pins.pins.len() >= MAX_PINS {
            bail!("at most {MAX_PINS} pins per session; unpin_memory one first");
        }
        let used = self.pins.bytes();
        if len > MAX_PIN_BYTES.saturating_sub(used) {
            bail!(
                "at most {MAX_PIN_BYTES} pinned bytes per session: {used} are pinned, \
                 {len} more do not fit; unpin_memory or pin fewer bytes"
            );
        }
        let bytes = self
            .read_pin_range(pid, addr, len)
            .with_context(|| format!("cannot read {len} bytes at 0x{addr:x} to pin them"))?;
        self.pins.next_id += 1;
        let id = self.pins.next_id;
        let pin = Pin {
            id,
            pid,
            addr,
            len,
            type_name: resolved,
            label,
            fields,
            pinned: bytes.clone(),
            last: bytes,
            unreadable: None,
            ended: None,
        };
        let mut out = self.pin_json(&pin);
        out["pins"] = (self.pins.pins.len() + 1).into();
        out["pinned_bytes"] = (used + len).into();
        self.pins.pins.insert(id, pin);
        Ok(out)
    }

    /// `unpin_memory {pin_id}` or `{pin_id: "all"}`.
    pub fn unpin_memory(&mut self, which: &Value) -> Result<Value> {
        let removed: Vec<u64> = match which {
            Value::String(s) if s == "all" => {
                let ids = self.pins.pins.keys().copied().collect();
                self.pins.pins.clear();
                ids
            }
            v => {
                let id = v
                    .as_u64()
                    .ok_or_else(|| anyhow!("pin_id must be a pin id or \"all\", got {v}"))?;
                self.pins
                    .pins
                    .remove(&id)
                    .ok_or_else(|| anyhow!("no pin {id}; list_pins shows the pins"))?;
                vec![id]
            }
        };
        self.prune_pins_of_gone_targets();
        Ok(serde_json::json!({
            "unpinned": removed,
            "pins": self.pins.pins.len(),
            "pinned_bytes": self.pins.bytes(),
        }))
    }

    /// `list_pins`: every pin of the session, with the caps.
    pub fn list_pins(&self) -> Value {
        let pins: Vec<Value> = self.pins.pins.values().map(|p| self.pin_json(p)).collect();
        serde_json::json!({
            "pins": pins,
            "count": self.pins.pins.len(),
            "pinned_bytes": self.pins.bytes(),
            "max_pins": MAX_PINS,
            "max_pinned_bytes": MAX_PIN_BYTES,
        })
    }

    /// `memory_diff`: pins of the active target (or `pin_id`) now against the last
    /// stop, the bytes at pin time, or the same range in another traced target.
    pub fn memory_diff(
        &mut self,
        pin_id: Option<u64>,
        since: Option<&str>,
        against: Option<&str>,
    ) -> Result<Value> {
        let pins: Vec<Pin> = match pin_id {
            Some(id) => vec![self
                .pins
                .pins
                .get(&id)
                .cloned()
                .ok_or_else(|| anyhow!("no pin {id}; list_pins shows the pins"))?],
            None => {
                let pid = self
                    .active_pid
                    .ok_or_else(|| anyhow!("no target process; call launch or attach first"))?;
                self.pins
                    .pins
                    .values()
                    .filter(|p| p.pid == pid && p.ended.is_none())
                    .cloned()
                    .collect()
            }
        };
        if pins.is_empty() {
            bail!("no pins on this target; pin_memory first");
        }
        let other = match against {
            Some(target) => {
                let pid = memory::parse_target(target)
                    .ok_or_else(|| anyhow!("against.target must be pid:<N>, got {target}"))?;
                if !self.targets.contains_key(&pid) {
                    bail!(
                        "pid {pid} is not a target of this session: attach it (a fork child) \
                         or launch it first"
                    );
                }
                Some(pid)
            }
            None => None,
        };
        let since = match (since, other) {
            (_, Some(_)) => "against",
            (None | Some("last_stop"), None) => "last_stop",
            (Some("pin"), None) => "pin",
            (Some(s), None) => bail!("since must be \"last_stop\" or \"pin\", got {s}"),
        };
        let mut rows = Vec::new();
        let mut per_pin = Vec::new();
        for pin in &pins {
            let live = pin.bound(&self.targets);
            let mut summary = serde_json::json!({ "pin": pin.id, "live": live });
            let mut skipped = Vec::new();
            let mut now = match self.targets.get(&pin.pid).filter(|_| live) {
                Some(slot) => {
                    let via = slot.mem_task();
                    let read = read_pin_pages(pin.addr, &pin.last, |addr, buf| {
                        read_proc_mem(via, addr, buf)
                    });
                    if read.none() {
                        summary["unreadable"] = true.into();
                        summary["error"] = read.error.unwrap_or_default().into();
                        per_pin.push(summary);
                        continue;
                    }
                    if !read.unreadable.is_empty() {
                        // Half unmapped: the pages that read are compared (#837).
                        summary["unreadable_ranges"] = read.ranges().into();
                        summary["error"] = read.error.clone().unwrap_or_default().into();
                    }
                    skipped = read.unreadable;
                    read.bytes
                }
                None => pin.last.clone(),
            };
            let old = match other {
                Some(pid) => match self.read_pin_range(pid, pin.addr, pin.len) {
                    Ok(b) => b,
                    Err(e) => {
                        summary["unreadable_in_other"] = true.into();
                        summary["error"] = format!("{e:#}").into();
                        per_pin.push(summary);
                        continue;
                    }
                },
                None if since == "pin" => pin.pinned.clone(),
                None => pin.last.clone(),
            };
            // Pages that did not read show no change, whatever they are compared with.
            for &(start, end) in &skipped {
                let end = end.min(old.len()).min(now.len());
                if start < end {
                    now[start..end].copy_from_slice(&old[start..end]);
                }
            }
            let found = diff_rows(pin, &old, &now);
            summary["changed"] = found.len().into();
            per_pin.push(summary);
            rows.extend(found);
        }
        let total = rows.len();
        rows.truncate(DIFF_ROWS);
        let mut out = serde_json::json!({
            "since": since,
            "pins": per_pin,
            "changed": rows,
            "changed_total": total,
        });
        if let Some(pid) = other {
            // Rows read `old` from that target and `new` from this one.
            out["against"] = memory::target_id(pid).into();
        }
        if total > DIFF_ROWS {
            out["truncated"] = true.into();
        }
        Ok(out)
    }

    /// At a stop handed back to the agent: what changed in `pid`'s pins since its
    /// previous stop (`changed`), the mappings added and removed (`maps_changed`), and
    /// the pins an exec dropped (`pins_dropped`). Each pin's snapshot moves to now.
    pub(super) fn pins_at_stop(
        &mut self,
        reason: &mut StopReason,
        pid: i32,
        gone: bool,
        regions: Option<&[memory::MemRegion]>,
    ) {
        if let Some(dropped) = self.pins.dropped.remove(&pid) {
            reason.pins_dropped = Some(dropped);
        }
        if gone || !self.targets.contains_key(&pid) {
            return;
        }
        if let Some(regions) = regions {
            let now: Vec<String> = regions.iter().map(region_key).collect();
            if let Some(before) = self.pins.maps.get(&pid) {
                let old: BTreeSet<&String> = before.iter().collect();
                let new: BTreeSet<&String> = now.iter().collect();
                let added: Vec<&&String> = new.difference(&old).collect();
                let removed: Vec<&&String> = old.difference(&new).collect();
                if !added.is_empty() || !removed.is_empty() {
                    let lines = |list: &[&&String]| -> Vec<String> {
                        list.iter()
                            .take(MAPS_ROWS)
                            .map(|k| region_line(k))
                            .collect()
                    };
                    reason.maps_changed = Some(serde_json::json!({
                        "added": added.len(),
                        "removed": removed.len(),
                        "added_regions": lines(&added),
                        "removed_regions": lines(&removed),
                    }));
                }
            }
            self.pins.maps.insert(pid, now);
        }
        // The task to read through, picked once per stop (it looks at /proc).
        let Some(via) = self.targets.get(&pid).map(TargetSlot::mem_task) else {
            return;
        };
        let mut rows = Vec::new();
        for pin in self
            .pins
            .pins
            .values_mut()
            .filter(|p| p.pid == pid && p.ended.is_none())
        {
            let read = read_pin_pages(pin.addr, &pin.last, |addr, buf| {
                read_proc_mem(via, addr, buf)
            });
            let why = read.why();
            // Reported when it becomes (partly) unreadable or which pages changes; it stays
            // a pin. Pages that read are diffed now (#837); the others keep their last
            // bytes, and the next stop that reads them is diffed against those.
            if why.is_some() && why != pin.unreadable {
                let mut row = serde_json::json!({
                    "pin": pin.id,
                    "addr_hex": format!("0x{:x}", pin.addr),
                    "unreadable": true,
                    "error": read.error.clone().unwrap_or_default(),
                });
                if !read.none() {
                    row["unreadable_ranges"] = read.ranges().into();
                }
                if let Some(label) = &pin.label {
                    row["label"] = label.clone().into();
                }
                rows.push(row);
            }
            if !read.none() {
                rows.extend(diff_rows(pin, &pin.last, &read.bytes));
                pin.last = read.bytes;
            }
            pin.unreadable = why;
        }
        if !rows.is_empty() {
            let total = rows.len();
            rows.truncate(STOP_ROWS);
            if total > STOP_ROWS {
                reason.changed_truncated = Some(true);
                reason.changed_total = Some(total);
            }
            reason.changed = Some(rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(fields: Vec<Field>, len: usize) -> Pin {
        Pin {
            id: 1,
            pid: 1,
            addr: 0x1000,
            len,
            type_name: None,
            label: None,
            fields,
            pinned: vec![0; len],
            last: vec![0; len],
            unreadable: None,
            ended: None,
        }
    }

    fn field(name: &str, offset: usize, size: usize, kind: Option<&'static str>) -> Field {
        Field {
            name: name.into(),
            offset,
            size,
            kind,
            bits: None,
        }
    }

    #[test]
    fn untyped_pins_report_merged_byte_spans() {
        let p = pin(Vec::new(), 32);
        let old = vec![0u8; 32];
        let mut new = old.clone();
        new[8] = 1;
        new[11] = 2;
        new[20] = 3;
        let rows = diff_rows(&p, &old, &new);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0]["span"], "+0x8..+0xb");
        assert_eq!(rows[0]["old_hex"], "00000000");
        assert_eq!(rows[0]["new_hex"], "01000002");
        assert_eq!(rows[0]["addr_hex"], "0x1008");
        assert_eq!(rows[1]["span"], "+0x14..+0x14");
        assert!(diff_rows(&p, &old, &old).is_empty());
    }

    #[test]
    fn typed_pins_report_fields_with_values_and_padding_as_spans() {
        let mut bits = field("flag", 0, 0, Some("unsigned"));
        bits.bits = Some((12 * 8 + 1, 3));
        let p = pin(
            vec![
                field("a", 0, 4, Some("signed")),
                field("b", 8, 4, Some("unsigned")),
                field("name", 16, 8, None),
                bits,
            ],
            24,
        );
        let mut old = vec![0u8; 24];
        old[0..4].copy_from_slice(&5i32.to_le_bytes());
        let mut new = old.clone();
        new[0..4].copy_from_slice(&(-3i32).to_le_bytes());
        new[5] = 9; // padding
        new[16] = b'x';
        new[12] = 0b0000_1010; // flag = 0b101
        let rows = diff_rows(&p, &old, &new);
        let fields: Vec<&str> = rows.iter().filter_map(|r| r["field"].as_str()).collect();
        assert_eq!(fields, ["a", "name", "flag"], "{rows:?}");
        assert_eq!(rows[0]["old"], "5");
        assert_eq!(rows[0]["new"], "-3");
        assert_eq!(rows[1]["new_hex"], "7800000000000000");
        assert_eq!(rows[2]["old"], "0");
        assert_eq!(rows[2]["new"], "5");
        assert_eq!(rows[3]["span"], "+0x5..+0x5", "{rows:?}");
    }

    #[test]
    fn long_changes_are_capped_and_counted() {
        let p = pin(Vec::new(), 100);
        let old = vec![0u8; 100];
        let new = vec![1u8; 100];
        let rows = diff_rows(&p, &old, &new);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["old_hex"].as_str().unwrap().len(), HEX_BYTES * 2);
        assert_eq!(rows[0]["bytes"], 100);
    }

    /// A fake address space: pages `mapped` (by page index from 0) read as 0x10 + index.
    fn fake_read(mapped: &'static [u64]) -> impl FnMut(u64, &mut [u8]) -> Result<()> {
        move |addr, buf| {
            let first = addr / PAGE;
            let last = (addr + buf.len() as u64 - 1) / PAGE;
            if (first..=last).all(|p| mapped.contains(&p)) {
                for (i, b) in buf.iter_mut().enumerate() {
                    *b = ((addr + i as u64) / PAGE) as u8 + 0x10;
                }
                Ok(())
            } else {
                bail!("EFAULT")
            }
        }
    }

    #[test]
    fn a_half_unmapped_pin_reads_the_pages_that_are_there() {
        // From 0x800: [0x800, 0x1000) of page 0, page 1, [0x2000, 0x2800) of page 2.
        let last = vec![0xaa; 0x2000];
        let whole = read_pin_pages(0x800, &last, fake_read(&[0, 1, 2]));
        assert!(whole.unreadable.is_empty() && whole.why().is_none());
        assert_eq!(whole.bytes[0], 0x10);
        assert_eq!(whole.bytes[0x1fff], 0x12);

        // Page 1 gone: its bytes keep the last ones, the others read.
        let mid = read_pin_pages(0x800, &last, fake_read(&[0, 2]));
        assert_eq!(mid.unreadable, vec![(0x800, 0x1800)]);
        assert_eq!(mid.ranges(), vec!["+0x800..+0x17ff"]);
        assert!(!mid.none());
        assert_eq!(mid.bytes[0x7ff], 0x10);
        assert_eq!(mid.bytes[0x800], 0xaa);
        assert_eq!(mid.bytes[0x17ff], 0xaa);
        assert_eq!(mid.bytes[0x1800], 0x12);
        let why = mid.why().unwrap();
        assert!(
            why.starts_with("+0x800..+0x17ff unreadable: EFAULT"),
            "{why}"
        );

        // Neighbouring pages gone merge into one range; all gone is `none`.
        let tail = read_pin_pages(0x800, &last, fake_read(&[0]));
        assert_eq!(tail.unreadable, vec![(0x800, 0x2000)]);
        let gone = read_pin_pages(0x800, &last, fake_read(&[]));
        assert!(gone.none());
        assert_eq!(gone.why().as_deref(), Some("EFAULT"));
        assert_eq!(gone.bytes, last);

        // A pin inside one page that is gone.
        let small = read_pin_pages(0x1010, &[1, 2, 3], fake_read(&[0]));
        assert!(small.none());
        assert_eq!(small.bytes, vec![1, 2, 3]);
    }

    #[test]
    fn labels_are_capped() {
        assert_eq!(pin_label(None).unwrap(), None);
        // Characters, not bytes: 128 two-byte characters fit.
        let at_cap = "\u{e9}".repeat(MAX_LABEL_CHARS);
        assert_eq!(
            pin_label(Some(&at_cap)).unwrap().as_deref(),
            Some(at_cap.as_str())
        );
        let err = pin_label(Some(&"x".repeat(MAX_LABEL_CHARS + 1))).unwrap_err();
        assert!(format!("{err:#}").contains("at most 128"), "{err:#}");
    }

    /// #864: empty and whitespace-only labels are refused, and so is any C0 control
    /// character but tab.
    #[test]
    fn pin_labels_refuse_blank_text_and_control_characters() {
        for blank in ["", " ", "\t", " \t  ", "\u{3000}"] {
            let err = pin_label(Some(blank)).unwrap_err();
            assert!(
                format!("{err:#}").contains("empty or only whitespace"),
                "{blank:?}: {err:#}"
            );
        }
        for (bad, code) in [
            ("a\nb", "U+000A"),
            ("\u{1b}[31mred", "U+001B"),
            ("x\0", "U+0000"),
            ("\rcr", "U+000D"),
        ] {
            let err = pin_label(Some(bad)).unwrap_err();
            assert!(format!("{err:#}").contains(code), "{bad:?}: {err:#}");
        }
        assert_eq!(pin_label(Some("a\tb")).unwrap().as_deref(), Some("a\tb"));
        assert_eq!(
            pin_label(Some(" padded ")).unwrap().as_deref(),
            Some(" padded ")
        );
        assert_eq!(
            pin_label(Some("caf\u{e9}")).unwrap().as_deref(),
            Some("caf\u{e9}")
        );
    }

    /// #864 (from #877's testing): DEL, C1 controls, line separators and bidi controls
    /// are refused too, and a label of invisible characters only is blank. Invisible
    /// characters inside text (an emoji's zero-width joiner) are kept.
    #[test]
    fn pin_labels_refuse_c1_bidi_and_invisible_only_text() {
        for (bad, code) in [
            ("del\u{7f}", "U+007F"),
            ("nel\u{85}", "U+0085"),
            ("\u{9b}31m", "U+009B"),
            ("a\u{2028}b", "U+2028"),
            ("a\u{2029}b", "U+2029"),
            ("evil\u{202e}txt.exe", "U+202E"),
            ("\u{2066}iso", "U+2066"),
            ("mark\u{200f}", "U+200F"),
        ] {
            let err = pin_label(Some(bad)).unwrap_err();
            assert!(format!("{err:#}").contains(code), "{bad:?}: {err:#}");
        }
        for blank in [
            "\u{200b}",
            "\u{feff}",
            "\u{2060}",
            " \u{200b}\u{200d} ",
            "\u{ad}",
        ] {
            let err = pin_label(Some(blank)).unwrap_err();
            assert!(
                format!("{err:#}").contains("invisible"),
                "{blank:?}: {err:#}"
            );
        }
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(pin_label(Some(family)).unwrap().as_deref(), Some(family));
        assert_eq!(
            pin_label(Some("\u{5e9}\u{5dc}\u{5d5}\u{5dd}"))
                .unwrap()
                .as_deref(),
            Some("\u{5e9}\u{5dc}\u{5d5}\u{5dd}")
        );
    }

    /// #864 (from #903's testing): Unicode tag characters are refused wherever they are,
    /// alone (blank) or after visible text (hidden text); every format character and the
    /// blank letters and marks count as invisible, so a label of only those is blank.
    /// Visible text with a zero-width joiner, a variation selector or right-to-left
    /// letters is kept.
    #[test]
    fn pin_labels_refuse_tags_and_format_or_blank_only_text() {
        let tagged = format!("ok{}", "\u{E0068}\u{E0069}\u{E007F}");
        for (bad, code) in [
            ("\u{E0041}", "U+E0041"),
            (tagged.as_str(), "U+E0068"),
            ("x\u{E0001}", "U+E0001"),
            ("\u{E0000}y", "U+E0000"),
        ] {
            let err = pin_label(Some(bad)).unwrap_err();
            assert!(format!("{err:#}").contains(code), "{bad:?}: {err:#}");
        }
        for blank in [
            "\u{FFF9}\u{FFFA}\u{FFFB}",
            "\u{206A}\u{206F}",
            "\u{E0100}",
            "\u{E01EF}",
            "\u{2800}",
            "\u{1D173}\u{1D17A}",
            "\u{17B4}\u{17B5}",
            "\u{180B}\u{180C}\u{180D}\u{180F}",
            "\u{1BCA0}\u{1BCA3}",
            "\u{3164}\u{FFA0}\u{115F}\u{1160}",
            "\u{13430}",
            "\u{110CD}",
            " \u{2800}\u{200B}\u{E0100} ",
        ] {
            let err = pin_label(Some(blank)).unwrap_err();
            assert!(
                format!("{err:#}").contains("invisible"),
                "{blank:?}: {err:#}"
            );
        }
        for kept in [
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
            "\u{2764}\u{FE0F}",
            "\u{845B}\u{E0100}",
            "\u{5e9}\u{5dc}\u{5d5}\u{5dd} 42",
            "\u{627}\u{644}\u{639}\u{631}\u{628}\u{64a}\u{629}",
            "\u{2800}\u{2801}",
            "a\u{200b}b",
        ] {
            assert_eq!(
                pin_label(Some(kept)).unwrap().as_deref(),
                Some(kept),
                "{kept:?}"
            );
        }
    }

    /// #864 (from #911's testing): a variation selector after another carries data, not a
    /// glyph choice; unassigned default-ignorable code points, noncharacters, the Khitan
    /// filler and jamo after the Hangul vowel filler render blank; a tag is named as one.
    #[test]
    fn pin_labels_refuse_stacked_variation_selectors_and_ignorable_only_text() {
        let channel = format!("x{}", "\u{E0100}".repeat(100));
        for bad in [
            channel.as_str(),
            "a\u{FE0F}\u{FE0E}",
            "\u{845B}\u{E0100}\u{E0101}",
        ] {
            let err = format!("{:#}", pin_label(Some(bad)).unwrap_err());
            assert!(err.contains("has the variation selector"), "{bad:?}: {err}");
        }
        for blank in [
            "\u{2065}",
            "\u{FFF0}",
            "\u{FFF8}",
            "\u{FDD0}\u{FDEF}",
            "\u{FFFE}",
            "\u{FFFF}",
            "\u{1FFFE}",
            "\u{10FFFF}",
            "\u{16FE4}",
            "\u{1160}\u{1161}",
            "\u{1160}\u{1161}\u{11A8}",
        ] {
            let err = format!("{:#}", pin_label(Some(blank)).unwrap_err());
            assert!(err.contains("invisible"), "{blank:?}: {err}");
        }
        // England's flag: a waving black flag and tags.
        let england = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
        for tagged in [england, "\u{E0041}"] {
            let err = format!("{:#}", pin_label(Some(tagged)).unwrap_err());
            assert!(
                err.contains("the tag character U+E00")
                    && err.contains("subdivision flags")
                    && !err.contains("control character"),
                "{tagged:?}: {err}"
            );
        }
        for kept in [
            "\u{2764}\u{FE0F}",
            "\u{845B}\u{E0100}",
            "\u{1820}\u{180B}",
            "\u{1100}\u{1161}",
            "\u{115F}\u{1161}",
            "x\u{FE0F}y\u{FE0F}",
        ] {
            assert_eq!(
                pin_label(Some(kept)).unwrap().as_deref(),
                Some(kept),
                "{kept:?}"
            );
        }
    }

    /// #864 (from #917's testing): interleaving variation selectors with other invisibles,
    /// or the unassigned rest of plane 14, still carried hidden text after one letter. A
    /// variation selector must follow a base it picks a glyph for, the unassigned plane-14
    /// code points are refused, and invisibles outside emoji sequences are capped at one
    /// per visible character.
    #[test]
    fn pin_labels_cap_invisibles_and_place_variation_selectors() {
        let x = |unit: &str, n: usize| format!("x{}", unit.repeat(n));
        let refused = |label: &str, why: &str| {
            let err = format!("{:#}", pin_label(Some(label)).unwrap_err());
            assert!(err.contains(why), "{label:?}: {err}");
        };
        for (unit, n) in [
            ("\u{E0100}\u{200D}", 60),
            ("\u{E01EF}\u{200C}", 60),
            ("\u{FE0F}\u{200B}", 60),
            ("\u{034F}\u{E0105}", 60),
            ("\u{0301}\u{E0100}", 60),
            ("\u{0301}\u{FE00}", 60),
            ("\u{180B}\u{180E}", 60),
            ("\u{200B}\u{FE0F}", 1),
        ] {
            refused(&x(unit, n), "has the variation selector");
        }
        for c in [
            "\u{E0200}",
            "\u{E01F0}",
            "\u{E0080}",
            "\u{E00FF}",
            "\u{E0FFF}",
        ] {
            refused(&x(c, 120), "unassigned code point");
            refused(c, "unassigned code point");
        }
        for (unit, n) in [
            ("\u{200D}", 2),
            ("\u{200D}", 120),
            ("\u{034F}", 120),
            ("\u{200B}\u{200C}\u{2060}", 40),
            ("\u{00AD}", 2),
            ("\u{2800}", 2),
        ] {
            refused(&x(unit, n), "invisible characters for");
        }
        // A ZWJ or VS16 that is not inside an emoji sequence counts.
        for label in [
            "\u{2764}\u{FE0F}\u{200D}\u{200D}",
            "\u{1F600}\u{200D}x\u{200D}\u{200D}",
            "1\u{20E3}\u{200D}\u{200D}\u{200D}",
        ] {
            refused(label, "invisible characters for");
        }

        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        let kiss =
            "\u{1F9D1}\u{1F3FB}\u{200D}\u{2764}\u{FE0F}\u{200D}\u{1F48B}\u{200D}\u{1F9D1}\u{1F3FF}";
        let eye = "\u{1F441}\u{FE0F}\u{200D}\u{1F5E8}\u{FE0F}";
        let rainbow = "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}";
        let kept = [
            rainbow.repeat(8),
            eye.repeat(8),
            kiss.repeat(6),
            family.repeat(10),
            "\u{1F3CC}\u{FE0F}\u{200D}\u{2642}\u{FE0F}".into(),
            "\u{1F3F4}\u{200D}\u{2620}\u{FE0F}".into(),
            "\u{1F9D1}\u{1F3FD}\u{200D}\u{1F4BB}".into(),
            "\u{1F44D}\u{1F3FD}".into(),
            "\u{1F1E9}\u{1F1EA}".into(),
            "1\u{FE0F}\u{20E3}#\u{FE0F}\u{20E3}*\u{FE0F}\u{20E3}".into(),
            "\u{263A}\u{FE0E}".into(),
            "\u{845B}\u{E0100}\u{8FBB}\u{E0101}".into(),
            "\u{1820}\u{180B}\u{1821}\u{180C}".into(),
            "\u{1820}\u{180E}\u{1820}".into(),
            "\u{0645}\u{0631}\u{062D}\u{0628}\u{0627}".into(),
            "\u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645}".into(),
            "\u{0915}\u{094D}\u{200D}\u{0937}".into(),
            "co\u{00AD}operate".into(),
            "\u{D55C}\u{AE00}".into(),
            "x\u{FE0F}y\u{FE0F}".into(),
            "x\u{200B}".into(),
            "a  b\tc".into(),
        ];
        for label in &kept {
            assert_eq!(
                pin_label(Some(label)).unwrap().as_deref(),
                Some(label.as_str()),
                "{label:?}"
            );
        }
    }

    /// #864 property: one visible character followed by any interleaving of two or more
    /// invisible characters (three or more after an emoji or keycap base, whose first
    /// VS16 belongs to it) is refused, whatever the mix.
    #[test]
    fn interleaved_invisibles_after_one_visible_character_are_always_refused() {
        let pool: Vec<char> = [
            '\u{00AD}',
            '\u{034F}',
            '\u{115F}',
            '\u{1160}',
            '\u{17B4}',
            '\u{17B5}',
            '\u{180B}',
            '\u{180C}',
            '\u{180D}',
            '\u{180E}',
            '\u{180F}',
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{2060}',
            '\u{2061}',
            '\u{2064}',
            '\u{2065}',
            '\u{2800}',
            '\u{3164}',
            '\u{FE00}',
            '\u{FE0E}',
            '\u{FE0F}',
            '\u{FEFF}',
            '\u{FFA0}',
            '\u{FFF0}',
            '\u{1BCA0}',
            '\u{1D173}',
            '\u{E0100}',
            '\u{E0105}',
            '\u{E01EF}',
            '\u{E0080}',
            '\u{E0200}',
            '\u{E0FFF}',
        ]
        .into();
        let bases = [
            'x',
            '\u{845B}',
            '\u{1820}',
            '\u{2764}',
            '\u{1F600}',
            '1',
            '\u{0645}',
        ];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..20_000 {
            let base = bases[next(bases.len())];
            let len = 3 + next(MAX_LABEL_CHARS - 3);
            let mut label = String::from(base);
            for _ in 0..len {
                label.push(pool[next(pool.len())]);
            }
            assert!(pin_label(Some(&label)).is_err(), "{label:?}");
        }
    }

    #[test]
    fn a_target_leaving_unbinds_its_pins_and_drops_them_unless_it_exited() {
        let mut store = PinStore::default();
        for (id, pid) in [(1, 7), (2, 7), (3, 8), (4, 9)] {
            let mut p = pin(Vec::new(), 4);
            p.id = id;
            p.pid = pid;
            store.pins.insert(id, p);
        }
        store.maps.insert(7, vec!["a".into()]);
        store.maps.insert(8, vec!["b".into()]);
        store.dropped.insert(7, vec![Value::Null]);
        store.dropped.insert(8, vec![Value::Null]);
        store.forget(7, "exited");
        store.forget(8, "detached");
        // Exited: kept and ended; detached: gone with its baseline and pending notices.
        assert_eq!(
            store.pins.keys().copied().collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert_eq!(store.pins[&1].ended.as_deref(), Some("exited"));
        assert_eq!(store.pins[&4].ended, None);
        assert!(store.maps.is_empty());
        assert!(store.dropped.contains_key(&7) && !store.dropped.contains_key(&8));
        // A later target with pid 7 that is reset leaves the ended pins as they were.
        store.forget(7, "reset");
        assert_eq!(store.pins[&2].ended.as_deref(), Some("exited"));
        store.forget(9, "reset");
        assert!(!store.pins.contains_key(&4));
    }

    #[test]
    fn region_lines_name_range_perms_and_path() {
        assert_eq!(region_line("0x10-0x20 rw-p 0 0 "), "0x10-0x20 rw-p anon");
        assert_eq!(
            region_line("0x10-0x20 r-xp 1000 77 /usr/lib/libm.so.6"),
            "0x10-0x20 r-xp /usr/lib/libm.so.6"
        );
    }
}
