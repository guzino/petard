// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! End-to-end UI scenarios (#980): the real `PetardApp`, headless, against an in-process fake
//! host. One scenario per file, each at the three window sizes in `support`.
//! Run with `cargo test -p petard-ui --test e2e`; see docs/ci.md.

mod support;

mod s01_starts_disconnected;
mod s02_thirty_tabs;
mod s03_long_review_diff;
mod s04_ir_initial_view;
mod s05_facts_controls;
mod s06_review_long_report;
mod s07_review_discard_selected;
mod s08_review_repin;
mod s09_context_menu_width;
mod s10_terminal_fixture;
mod s10_terminal_tabs;
