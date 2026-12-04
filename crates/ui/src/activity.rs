// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! App-wide activity feed: short, human-readable results of actions taken in the app
//! (a file opened, something copied, a run notice). Producers post into the egui context;
//! the bottom bar shows the latest entry in its right corner and keeps a short history.
//!
//! Only post what the user cannot already see happen. Navigation that visibly changes the
//! screen (opening Settings, switching tabs) does not belong here.

use eframe::egui::{Context, Id};

/// Entries kept for the history list.
pub const HISTORY_LEN: usize = 12;
/// How long the newest entry stays visible in the bottom bar.
pub const FRESH_SECS: f64 = 6.0;
/// How long an error stays in the bottom bar (hovering holds it; the close button
/// dismisses it sooner).
pub const ERROR_SECS: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    /// Neutral confirmation (queued, rebuilding).
    Info,
    /// Something landed (copied, attached, approved, committed, PR opened).
    Done,
    /// Needs attention, but nothing failed (paused, not available right now).
    Warn,
    /// Something failed (a request, a save). The bar shows it as an error pill.
    Error,
    /// A workspace file was opened; the entry can reopen it.
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTarget {
    pub path: String,
    pub line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Activity {
    pub kind: ActivityKind,
    pub text: String,
    /// Longer detail for the tooltip (full path, error body).
    pub detail: Option<String>,
    pub file: Option<FileTarget>,
    /// A web link the entry opens on click (a pull request).
    pub link: Option<String>,
    /// `ctx.input().time` when posted.
    pub at: f64,
}

impl Activity {
    pub fn new(kind: ActivityKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            detail: None,
            file: None,
            link: None,
            at: 0.0,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_link(mut self, url: impl Into<String>) -> Self {
        self.link = Some(url.into());
        self
    }

    /// Clicking the entry does something (reopens a file or opens a link).
    pub fn opens(&self) -> bool {
        self.file.is_some() || self.link.is_some()
    }

    /// `Opened ir.rs` with the full `path:line` as detail and a reopen target.
    pub fn opened_file(path: &str, line: Option<usize>) -> Self {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let full = match line {
            Some(l) => format!("{path}:{l}"),
            None => path.to_string(),
        };
        let label = match line {
            Some(l) => format!("Opened {name}:{l}"),
            None => format!("Opened {name}"),
        };
        Self {
            kind: ActivityKind::File,
            text: label,
            detail: Some(full),
            file: Some(FileTarget {
                path: path.to_string(),
                line,
            }),
            link: None,
            at: 0.0,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Feed {
    /// Newest last.
    entries: Vec<Activity>,
    reopen: Option<FileTarget>,
    /// A file to show in the system file manager (resolved against the workspace by the app).
    reveal: Option<String>,
}

fn feed_id() -> Id {
    Id::new("petard_activity_feed")
}

fn with_feed<R>(ctx: &Context, f: impl FnOnce(&mut Feed) -> R) -> R {
    ctx.data_mut(|d| f(d.get_temp_mut_or_default::<Feed>(feed_id())))
}

/// Records `activity` as the newest entry (stamped with the current frame time).
pub fn post(ctx: &Context, mut activity: Activity) {
    activity.at = ctx.input(|i| i.time);
    with_feed(ctx, |feed| {
        // Collapse an immediate repeat (same text) into one fresh entry.
        if feed.entries.last().is_some_and(|e| e.text == activity.text) {
            feed.entries.pop();
        }
        feed.entries.push(activity);
        let overflow = feed.entries.len().saturating_sub(HISTORY_LEN);
        feed.entries.drain(..overflow);
    });
    ctx.request_repaint();
}

/// Posts a failure to the bottom bar. Parts of the app report action errors here instead
/// of painting them inline.
pub fn error(ctx: &Context, text: impl Into<String>) {
    post(ctx, Activity::new(ActivityKind::Error, text));
}

/// Posts a notice that needs attention but is not a failure.
pub fn warn(ctx: &Context, text: impl Into<String>) {
    post(ctx, Activity::new(ActivityKind::Warn, text));
}

/// How long `kind` stays in the bottom bar.
pub fn visible_secs(kind: ActivityKind) -> f64 {
    if kind == ActivityKind::Error {
        ERROR_SECS
    } else {
        FRESH_SECS
    }
}

/// Entries newest first.
pub fn recent(ctx: &Context) -> Vec<Activity> {
    with_feed(ctx, |feed| feed.entries.iter().rev().cloned().collect())
}

/// Asks the Agents page to reopen `target` in its file viewer.
pub fn request_reopen(ctx: &Context, target: FileTarget) {
    with_feed(ctx, |feed| feed.reopen = Some(target));
    ctx.request_repaint();
}

/// Asks the app to show `path` in the system file manager.
pub fn request_reveal(ctx: &Context, path: String) {
    with_feed(ctx, |feed| feed.reveal = Some(path));
    ctx.request_repaint();
}

pub fn take_reveal(ctx: &Context) -> Option<String> {
    with_feed(ctx, |feed| feed.reveal.take())
}

pub fn has_pending_reopen(ctx: &Context) -> bool {
    with_feed(ctx, |feed| feed.reopen.is_some())
}

pub fn take_reopen(ctx: &Context) -> Option<FileTarget> {
    with_feed(ctx, |feed| feed.reopen.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_keeps_newest_first_collapses_repeats_and_caps_history() {
        let ctx = Context::default();
        for i in 0..(HISTORY_LEN + 3) {
            post(
                &ctx,
                Activity::new(ActivityKind::Done, format!("Copied {i}")),
            );
        }
        post(&ctx, Activity::new(ActivityKind::Done, "Copied again"));
        post(&ctx, Activity::new(ActivityKind::Done, "Copied again"));
        let r = recent(&ctx);
        assert_eq!(r.len(), HISTORY_LEN);
        assert_eq!(r[0].text, "Copied again");
        assert_ne!(r[1].text, "Copied again");
    }

    #[test]
    fn opened_file_names_the_file_and_can_be_reopened() {
        let a = Activity::opened_file("crates/control/src/ir.rs", Some(42));
        assert_eq!(a.text, "Opened ir.rs:42");
        assert_eq!(a.detail.as_deref(), Some("crates/control/src/ir.rs:42"));
        let ctx = Context::default();
        request_reopen(&ctx, a.file.clone().unwrap());
        assert!(has_pending_reopen(&ctx));
        assert_eq!(take_reopen(&ctx), a.file);
        assert!(!has_pending_reopen(&ctx));
    }
}
