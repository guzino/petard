// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Prompt history for the Agents composer (#272): with an empty draft, Up recalls the
//! previous prompt and Down walks back toward the newest, then to an empty draft, as in a
//! terminal. Browsing continues only while the draft is still the recalled prompt; once
//! it is edited, the arrows move the caret again.

/// Prompts kept per composer.
const MAX_PROMPTS: usize = 100;

#[derive(Debug, Clone, Default)]
pub struct PromptHistory {
    /// Sent prompts, oldest first, without consecutive duplicates.
    entries: Vec<String>,
    /// Index of the prompt shown in the draft while browsing.
    at: Option<usize>,
}

impl PromptHistory {
    /// Remember a sent prompt and stop browsing.
    pub fn record(&mut self, prompt: &str) {
        self.at = None;
        let prompt = prompt.trim();
        if prompt.is_empty() || self.entries.last().is_some_and(|p| p == prompt) {
            return;
        }
        self.entries.push(prompt.to_owned());
        if self.entries.len() > MAX_PROMPTS {
            self.entries.remove(0);
        }
    }

    /// Up / Down belong to the history: the draft is empty or still the recalled prompt.
    pub fn owns_arrows(&self, draft: &str) -> bool {
        !self.entries.is_empty()
            && (draft.is_empty() || self.at.is_some_and(|i| self.entries[i] == draft))
    }

    /// The draft is still a recalled prompt, untouched. Popovers stay shut for it, so a
    /// recalled `/help` or `@file` does not trap the arrows.
    pub fn is_browsing(&self, draft: &str) -> bool {
        self.at.is_some_and(|i| self.entries[i] == draft)
    }

    /// Up: the prompt before the one shown (the newest from an empty draft). `None` at the
    /// oldest prompt, or when the arrows do not belong to the history.
    pub fn older(&mut self, draft: &str) -> Option<String> {
        if !self.owns_arrows(draft) {
            return None;
        }
        let at = match self.at.filter(|_| !draft.is_empty()) {
            None => self.entries.len() - 1,
            Some(0) => return None,
            Some(i) => i - 1,
        };
        self.at = Some(at);
        Some(self.entries[at].clone())
    }

    /// Down: the next newer prompt, then an empty draft after the newest.
    pub fn newer(&mut self, draft: &str) -> Option<String> {
        if !self.owns_arrows(draft) || draft.is_empty() {
            return None;
        }
        let i = self.at?;
        if i + 1 < self.entries.len() {
            self.at = Some(i + 1);
            Some(self.entries[i + 1].clone())
        } else {
            self.at = None;
            Some(String::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PromptHistory;

    fn history(prompts: &[&str]) -> PromptHistory {
        let mut h = PromptHistory::default();
        for p in prompts {
            h.record(p);
        }
        h
    }

    #[test]
    fn up_and_down_walk_the_prompts_from_an_empty_draft() {
        let mut h = history(&["first", "second", "third"]);
        assert_eq!(h.older("").as_deref(), Some("third"));
        assert_eq!(h.older("third").as_deref(), Some("second"));
        assert_eq!(h.older("second").as_deref(), Some("first"));
        assert_eq!(h.older("first"), None, "stays at the oldest");
        assert_eq!(h.newer("first").as_deref(), Some("second"));
        assert_eq!(h.newer("second").as_deref(), Some("third"));
        assert_eq!(
            h.newer("third").as_deref(),
            Some(""),
            "past the newest: empty"
        );
        assert_eq!(h.newer(""), None);
    }

    #[test]
    fn an_edited_or_typed_draft_keeps_the_arrows() {
        let mut h = history(&["first", "second"]);
        assert!(!h.owns_arrows("typing a new prompt"));
        assert_eq!(h.older("typing a new prompt"), None);
        assert_eq!(h.older("").as_deref(), Some("second"));
        assert!(!h.owns_arrows("second, edited"));
        assert_eq!(h.older("second, edited"), None);
        assert_eq!(h.newer("second, edited"), None);
    }

    #[test]
    fn recording_skips_blanks_and_repeats_and_ends_browsing() {
        let mut h = history(&["  ", "same", "same", " trimmed \n"]);
        assert_eq!(h.older("").as_deref(), Some("trimmed"));
        assert_eq!(h.older("trimmed").as_deref(), Some("same"));
        assert_eq!(h.older("same"), None, "one 'same', no blank entry");
        h.record("new");
        assert_eq!(h.older("").as_deref(), Some("new"), "browsing restarts");
        assert!(!PromptHistory::default().owns_arrows(""), "empty history");
    }

    #[test]
    fn history_is_bounded() {
        let mut h = PromptHistory::default();
        for i in 0..(super::MAX_PROMPTS + 10) {
            h.record(&format!("p{i}"));
        }
        let mut draft = String::new();
        let mut n = 0;
        while let Some(p) = h.older(&draft) {
            draft = p;
            n += 1;
        }
        assert_eq!(n, super::MAX_PROMPTS);
        assert_eq!(draft, "p10");
    }
}
