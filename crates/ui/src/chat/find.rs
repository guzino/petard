//! Find in the agent transcript (#273): Ctrl+F opens a find bar over the chat, matches are
//! highlighted in the rendered text, and Enter / Shift+Enter step through them.
//!
//! The active term lives in context temp data while the stream draws, so the markdown and
//! bubble renderers can highlight matches without threading it through every call.

use super::client::ChatMessage;
use eframe::egui::{self, text::LayoutJob, Color32};
use std::ops::Range;

/// Background behind a matched run of text.
pub const MATCH_BG: Color32 = super::palette::AMBER_TINT_HI;

/// Find bar state for one transcript.
#[derive(Debug, Default, Clone)]
pub struct FindState {
    pub open: bool,
    pub query: String,
    /// Index into the flattened match list (see [`matches`]).
    pub current: usize,
    /// Focus the query box on the next frame.
    pub focus: bool,
    /// The query and message count `current` was computed for; a change resets stepping.
    pub(crate) seen: (String, usize),
}

impl FindState {
    /// The trimmed query, when the bar is open and has one.
    pub fn term(&self) -> Option<&str> {
        let q = self.query.trim();
        (self.open && !q.is_empty()).then_some(q)
    }
}

fn term_id() -> egui::Id {
    egui::Id::new("chat_find_term")
}

/// Publishes the term the renderers highlight this frame (`None` clears it).
pub fn set_term(ctx: &egui::Context, term: Option<&str>) {
    ctx.data_mut(|d| match term {
        Some(t) => d.insert_temp(term_id(), t.to_string()),
        None => d.remove::<String>(term_id()),
    });
}

/// The term to highlight, while the transcript is drawing with the find bar open.
pub fn term(ctx: &egui::Context) -> Option<String> {
    ctx.data(|d| d.get_temp::<String>(term_id()))
}

/// Byte ranges of case-insensitive occurrences of `needle` in `hay`, without overlaps.
pub fn find_ranges(hay: &str, needle: &str) -> Vec<Range<usize>> {
    let needle: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = hay.char_indices().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let mut k = 0;
        let mut j = i;
        // Compare lowercased chars one source char at a time.
        'scan: while j < chars.len() && k < needle.len() {
            for lc in chars[j].1.to_lowercase() {
                if k >= needle.len() || lc != needle[k] {
                    break 'scan;
                }
                k += 1;
            }
            j += 1;
        }
        if k == needle.len() {
            let end = chars.get(j).map_or(hay.len(), |c| c.0);
            out.push(chars[i].0..end);
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

/// Every match in the transcript as the index of the message holding it, in order.
/// Searches what the reader sees: message text (not thinking or tool internals).
pub fn matches(messages: &[ChatMessage], term: &str) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role != "system")
        .flat_map(|(i, m)| std::iter::repeat_n(i, find_ranges(&m.text, term).len()))
        .collect()
}

/// Gives every occurrence of `term` in `job` the [`MATCH_BG`] background, splitting sections
/// at match edges and keeping each section's own format.
pub fn highlight_job(job: &mut LayoutJob, term: &str) {
    let hits = find_ranges(&job.text, term);
    if hits.is_empty() {
        return;
    }
    let mut sections = Vec::with_capacity(job.sections.len() + hits.len() * 2);
    for sec in job.sections.drain(..) {
        let mut cuts = vec![sec.byte_range.start, sec.byte_range.end];
        for h in &hits {
            for edge in [h.start, h.end] {
                if edge > sec.byte_range.start && edge < sec.byte_range.end {
                    cuts.push(edge);
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        for (n, w) in cuts.windows(2).enumerate() {
            let mut part = sec.clone();
            part.byte_range = w[0]..w[1];
            // Only the first piece keeps the section's leading space.
            if n > 0 {
                part.leading_space = 0.0;
            }
            if hits.iter().any(|h| h.start <= w[0] && w[1] <= h.end) {
                part.format.background = MATCH_BG;
            }
            sections.push(part);
        }
    }
    job.sections = sections;
}

/// Highlights `job` with the active term, if any (see [`term`]).
pub fn highlight_active(ctx: &egui::Context, job: &mut LayoutJob) {
    if let Some(term) = term(ctx) {
        highlight_job(job, &term);
    }
}

/// What the find bar asked for this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindStep {
    Next,
    Prev,
    Close,
}

/// Width of the find bar.
pub const BAR_W: f32 = 340.0;
/// Height of the find bar.
pub const BAR_H: f32 = 36.0;

/// The find bar inside `rect`: query box, `n of m`, previous / next, close. Enter steps to
/// the next match, Shift+Enter to the previous one, Esc closes.
pub fn draw_bar(
    ui: &mut egui::Ui,
    t: &crate::theme::Tokens,
    rect: egui::Rect,
    st: &mut FindState,
    total: usize,
) -> Option<FindStep> {
    use crate::{icons, shell};
    let mut step = None;
    ui.allocate_new_ui(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.painter().rect(
                rect,
                egui::CornerRadius::same(shell::CONTROL_RADIUS),
                shell::SHELL_BG,
                egui::Stroke::new(1.0_f32, shell::CONTROL_BORDER),
                egui::StrokeKind::Inside,
            );
            ui.add_space(6.0);
            let search = shell::themed_search_input(
                ui,
                t,
                "chat_find_query",
                &mut st.query,
                "Find in conversation",
                170.0,
            );
            let resp = &search.text_response;
            if std::mem::take(&mut st.focus) {
                ui.memory_mut(|m| m.request_focus(resp.id));
            }
            // A single-line edit drops focus on Enter: step and keep typing.
            let (enter, shift, esc) = ui.input(|i| {
                // Shift as carried by the Enter press itself.
                let shift = i.events.iter().any(|e| {
                    matches!(e, egui::Event::Key { key: egui::Key::Enter, pressed: true, modifiers, .. }
                        if modifiers.shift)
                });
                (
                    i.key_pressed(egui::Key::Enter),
                    shift,
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if (resp.has_focus() || resp.lost_focus()) && esc {
                step = Some(FindStep::Close);
            } else if resp.lost_focus() && enter {
                step = Some(if shift { FindStep::Prev } else { FindStep::Next });
                ui.memory_mut(|m| m.request_focus(resp.id));
            }
            ui.add_space(6.0);
            let count = match (st.term(), total) {
                (None, _) => String::new(),
                (Some(_), 0) => "No matches".to_string(),
                (Some(_), n) => format!("{} of {n}", st.current.min(n - 1) + 1),
            };
            ui.add_sized(
                egui::Vec2::new(62.0, 20.0),
                egui::Label::new(egui::RichText::new(count).size(11.5).color(t.muted)),
            );
            let has = total > 0;
            if shell::themed_icon_button(ui, t, "Previous match (Shift+Enter)", has, |p, c, ink| {
                icons::paint_chevron(p, c, icons::ChevronDir::Up, 11.0, ink)
            })
            .clicked()
            {
                step = Some(FindStep::Prev);
            }
            if shell::themed_icon_button(ui, t, "Next match (Enter)", has, |p, c, ink| {
                icons::paint_chevron(p, c, icons::ChevronDir::Down, 11.0, ink)
            })
            .clicked()
            {
                step = Some(FindStep::Next);
            }
            if shell::themed_icon_button(ui, t, "Close (Esc)", true, |p, c, ink| {
                icons::paint_clear_x_icon(p, c, 4.0, ink)
            })
            .clicked()
            {
                step = Some(FindStep::Close);
            }
        },
    );
    step
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{FontId, TextFormat};

    #[test]
    fn ranges_are_case_insensitive_and_do_not_overlap() {
        assert_eq!(
            find_ranges("Heap heap HEAP", "heap"),
            vec![0..4, 5..9, 10..14]
        );
        assert_eq!(find_ranges("aaaa", "aa"), vec![0..2, 2..4]);
        assert_eq!(find_ranges("über Über", "über"), vec![0..5, 6..11]);
        assert!(find_ranges("abc", "").is_empty());
        assert!(find_ranges("abc", "abcd").is_empty());
    }

    #[test]
    fn highlight_splits_sections_at_match_edges_and_keeps_formats() {
        let mut job = LayoutJob::default();
        let plain = TextFormat {
            font_id: FontId::proportional(14.0),
            color: Color32::WHITE,
            ..Default::default()
        };
        let bold = TextFormat {
            color: Color32::RED,
            ..plain.clone()
        };
        job.append("free the he", 0.0, plain.clone());
        job.append("ap now", 0.0, bold.clone());
        highlight_job(&mut job, "HEAP");
        let parts: Vec<(&str, Color32, Color32)> = job
            .sections
            .iter()
            .map(|s| {
                (
                    &job.text[s.byte_range.clone()],
                    s.format.color,
                    s.format.background,
                )
            })
            .collect();
        assert_eq!(
            parts,
            vec![
                ("free the ", Color32::WHITE, Color32::TRANSPARENT),
                ("he", Color32::WHITE, MATCH_BG),
                ("ap", Color32::RED, MATCH_BG),
                (" now", Color32::RED, Color32::TRANSPARENT),
            ]
        );
    }
}
