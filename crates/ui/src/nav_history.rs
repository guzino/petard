// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Editor-wide back / forward over workspace pages (Agents, Memory, Facts, IR Graph, Console).
//!
//! History is recorded by observing the current page once per frame, so every way of
//! changing page (sidebar, deep links, review jumps, shortcuts) lands in it without each call
//! site knowing. Back / forward come from the titlebar buttons, `Alt+Left` / `Alt+Right`, and
//! the mouse side buttons. Inside Memory the side buttons first walk its own address history;
//! a page owns a step by calling [`mark_handled`] that frame.

use eframe::egui::{Context, Id, Key, PointerButton};

/// Oldest entries drop off past this depth.
pub const MAX_DEPTH: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavStep {
    Back,
    Forward,
}

#[derive(Debug, Clone)]
pub struct NavHistory<T: Copy + PartialEq> {
    back: Vec<T>,
    fwd: Vec<T>,
    last: Option<T>,
}

impl<T: Copy + PartialEq> Default for NavHistory<T> {
    fn default() -> Self {
        Self {
            back: Vec::new(),
            fwd: Vec::new(),
            last: None,
        }
    }
}

impl<T: Copy + PartialEq> NavHistory<T> {
    /// Records `current` as where the user is now. A change since the last observation is a
    /// new visit: the previous page goes on the back stack and forward history is dropped.
    pub fn observe(&mut self, current: T) {
        if let Some(prev) = self.last {
            if prev != current {
                self.back.push(prev);
                if self.back.len() > MAX_DEPTH {
                    self.back.remove(0);
                }
                self.fwd.clear();
            }
        }
        self.last = Some(current);
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.fwd.is_empty()
    }

    /// The page to show for `step` from `current`, moving `current` onto the other stack.
    pub fn step(&mut self, step: NavStep, current: T) -> Option<T> {
        let (from, to) = match step {
            NavStep::Back => (&mut self.back, &mut self.fwd),
            NavStep::Forward => (&mut self.fwd, &mut self.back),
        };
        let target = from.pop()?;
        to.push(current);
        self.last = Some(target);
        Some(target)
    }
}

fn handled_id() -> Id {
    Id::new("petard_nav_step_handled")
}

/// A page consumed this frame's back / forward itself (e.g. Memory's address history).
pub fn mark_handled(ctx: &Context) {
    ctx.data_mut(|d| d.insert_temp(handled_id(), true));
}

/// Reads and clears the page's claim on this frame's step.
pub fn take_handled(ctx: &Context) -> bool {
    ctx.data_mut(|d| d.remove_temp::<bool>(handled_id()))
        .unwrap_or(false)
}

/// Back / forward requested this frame by the mouse side buttons or `Alt+Left` / `Alt+Right`
/// (not AltGr, and not while a text field has the keyboard). Reads without consuming, so a
/// page can still handle the same input first.
pub fn requested_step(ctx: &Context) -> Option<NavStep> {
    let typing = ctx.wants_keyboard_input();
    ctx.input(|i| {
        let alt_only = i.modifiers.alt && !i.modifiers.ctrl && !i.modifiers.shift;
        let key = |k| !typing && alt_only && i.key_pressed(k);
        if i.pointer.button_pressed(PointerButton::Extra1) || key(Key::ArrowLeft) {
            Some(NavStep::Back)
        } else if i.pointer.button_pressed(PointerButton::Extra2) || key(Key::ArrowRight) {
            Some(NavStep::Forward)
        } else {
            None
        }
    })
}

/// Tooltip for the titlebar buttons.
pub fn tooltip(step: NavStep) -> &'static str {
    match step {
        NavStep::Back => "Back (Alt+Left, mouse back button)",
        NavStep::Forward => "Forward (Alt+Right, mouse forward button)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Modifiers, Pos2, RawInput};

    #[test]
    fn visits_go_back_and_forward_and_a_new_visit_drops_forward() {
        let mut h = NavHistory::default();
        h.observe(1);
        h.observe(2);
        h.observe(3);
        assert!(h.can_go_back() && !h.can_go_forward());
        assert_eq!(h.step(NavStep::Back, 3), Some(2));
        h.observe(2);
        assert_eq!(h.step(NavStep::Back, 2), Some(1));
        h.observe(1);
        assert!(!h.can_go_back());
        assert_eq!(h.step(NavStep::Back, 1), None);
        assert_eq!(h.step(NavStep::Forward, 1), Some(2));
        h.observe(2);
        h.observe(4);
        assert!(!h.can_go_forward(), "a new visit drops forward history");
        assert_eq!(h.step(NavStep::Back, 4), Some(2));
    }

    #[test]
    fn staying_on_a_page_records_nothing_and_depth_is_capped() {
        let mut h = NavHistory::default();
        for _ in 0..5 {
            h.observe(7);
        }
        assert!(!h.can_go_back());
        for i in 0..(MAX_DEPTH as i32 + 20) {
            h.observe(i);
        }
        let mut n = 0;
        let mut cur = MAX_DEPTH as i32 + 19;
        while let Some(p) = h.step(NavStep::Back, cur) {
            cur = p;
            n += 1;
        }
        assert_eq!(n, MAX_DEPTH);
    }

    fn frame(ctx: &Context, events: Vec<Event>, mods: Modifiers) -> Option<NavStep> {
        let mut step = None;
        let _ = ctx.run(
            RawInput {
                events,
                modifiers: mods,
                ..Default::default()
            },
            |ctx| step = requested_step(ctx),
        );
        step
    }

    fn button(b: PointerButton) -> Vec<Event> {
        let pos = Pos2::new(10.0, 10.0);
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: b,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    fn key(k: Key, m: Modifiers) -> Vec<Event> {
        vec![Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: m,
        }]
    }

    #[test]
    fn side_buttons_and_alt_arrows_request_steps_but_altgr_does_not() {
        let ctx = Context::default();
        assert_eq!(
            frame(&ctx, button(PointerButton::Extra1), Modifiers::NONE),
            Some(NavStep::Back)
        );
        assert_eq!(
            frame(&ctx, button(PointerButton::Extra2), Modifiers::NONE),
            Some(NavStep::Forward)
        );
        assert_eq!(
            frame(&ctx, key(Key::ArrowLeft, Modifiers::ALT), Modifiers::ALT),
            Some(NavStep::Back)
        );
        assert_eq!(
            frame(&ctx, key(Key::ArrowRight, Modifiers::ALT), Modifiers::ALT),
            Some(NavStep::Forward)
        );
        let altgr = Modifiers {
            alt: true,
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(frame(&ctx, key(Key::ArrowLeft, altgr), altgr), None);
        assert_eq!(
            frame(&ctx, key(Key::ArrowLeft, Modifiers::NONE), Modifiers::NONE),
            None
        );
    }

    #[test]
    fn a_page_can_claim_the_step() {
        let ctx = Context::default();
        assert!(!take_handled(&ctx));
        mark_handled(&ctx);
        assert!(take_handled(&ctx));
        assert!(!take_handled(&ctx), "the claim lasts one read");
    }
}
