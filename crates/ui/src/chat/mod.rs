// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Agents page: one borderless recessed island holding the thread header, the message stream
//! (or welcome view), and the dock (gate band, queued follow-up strip, context chips,
//! composer), stacked with no gutters or divider lines and kept in a centered column.
//!
//! Submodules own one region each; this file wires their outputs to sends, steers and shell
//! actions.

pub mod artifacts;
pub mod ask;
pub mod attach;
pub mod chips;
pub mod client;
pub mod composer;
pub mod diag;
pub mod find;
pub mod gate_card;
pub mod header;
pub mod layout;
pub mod palette;
pub mod popover;
pub mod popups;
pub mod prompt_history;
pub mod queue;
pub mod reveal;
pub mod stream;
pub mod timeline;
pub mod todos;
pub mod turn_rail;
pub mod welcome;
pub mod working;

pub use client::{apply_status_json, mark_unreachable, refresh_chat, ChatState};

use crate::activity::ActivityKind;
use crate::theme::Tokens;
use crate::transport::{RunSnapshot, RunState, StepMode};
use eframe::egui::{self, Align, Layout, RichText, Ui, UiBuilder, Vec2};
use std::sync::{Arc, Mutex};

/// Local extra agent tab spawned via `+ Agent` in the Multi-Agent Top Bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraAgentTab {
    pub id: String,
    pub title: String,
    pub role: String,
}

/// What a composer submit means, given the run state when it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerIntent {
    /// Start a turn with the draft (idle).
    Send,
    /// Hold the draft until the running turn finishes cleanly (`Enter` while busy).
    Queue,
    /// Deliver the draft into the running turn's next round (`Ctrl+Enter` while busy).
    Steer,
}

/// Effects the shell applies outside the Agents page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatAction {
    /// The context meter was clicked: show the dock's Context tab.
    OpenContext,
    Stop,
    SetMode(StepMode),
    OpenRunSettings,
    SetModel(composer::ScopedValue),
    SetEffort(composer::ScopedValue),
    /// Set active session context window limit (in tokens).
    SetContextWindow(u32),
    /// Keep or drop the session override on New chat.
    SetPin(bool),
    /// Use the fast model for the session, or return to the session model.
    SetFast(bool),
    OpenMemory,
    /// Inline gate band: approve once through the transport latch (same path as F10).
    ApproveGate,
    /// Inline gate band: stop the turn at the gate (same path as Shift+F5).
    RejectGate,
    /// Inline gate band: refuse the held call with a note; the turn goes on (#982).
    DenyGate(String),
    /// Inline gate band: show the pending write in Memory.
    InspectGate,
    /// Open the dock's Review tab, on revision `rev` when given, focused on `path` when given.
    OpenDiff {
        rev: Option<u32>,
        path: Option<String>,
    },
    /// Switch to Console view (optionally flashing a specific op_id).
    OpenConsole(Option<String>),
    /// Middle-clicked address chip: queue it in Memory, stay on this page (#295).
    QueueMemory {
        raw: String,
        addr: u64,
    },
    /// Middle-clicked op chip: queue its flash in Console, stay on this page (#295).
    QueueConsole(String),
    /// Open Settings modal.
    OpenSettings,
    /// Show the dock's Terminal tab (a run waits on a terminal prompt).
    OpenTerminal,
    /// Show a global toast notification.
    #[allow(dead_code)]
    Toast(String),
}

#[derive(Debug, Default)]
pub struct ChatViewState {
    pub composer: composer::ComposerState,
    pub stream: stream::StreamState,
    pub queue: queue::QueueState,
    /// One-line note under the composer (declined queue/steer, export copied).
    pub notice: Option<String>,
    /// Active tab id in the Multi-Agent Top Bar (`"primary"`, a worker `agent_id`, or local extra tab).
    pub active_tab_id: String,
    /// Extra local agent tabs created with `+ Agent`.
    pub extra_tabs: Vec<ExtraAgentTab>,
    /// Counter for generating unique `+ Agent` tab ids.
    next_tab_seq: usize,
    /// Active borderless chat popup (Thinking Trace, Image Preview, File Viewer).
    pub active_popup: Option<popups::ChatPopup>,
    /// Activity results waiting to be posted to the app-wide feed (bottom bar, right corner).
    outbox: Vec<crate::activity::Activity>,
    /// Optimistic per-session context window override applied until the host status reflects it.
    pub pending_context_window: Option<u32>,
    /// Last `transport::stop_dispatch_seq` folded into the queue.
    seen_stop_seq: u64,
    /// Attach dialogs (workspace picker, disk dialog result, sent-attachment preview).
    pub attach: attach::AttachUi,
    /// Scroll and expansion state of each spawned agent's chat tab, by agent id.
    worker_streams: std::collections::HashMap<String, stream::StreamState>,
    /// The last chat action error already posted to the bottom bar, with its action's seq.
    posted_action_error: (u64, Option<String>),
    /// The host's last turn error already posted to the bottom bar.
    posted_turn_error: Option<String>,
    /// A lost connection was posted to the bottom bar; cleared once the host answers again.
    posted_offline: bool,
    /// Finished worker tabs the person closed, with the length of that worker's chat then;
    /// one that runs again, or whose chat grows, comes back.
    closed_workers: std::collections::HashMap<String, usize>,
}

impl ChatViewState {
    /// Queues a short result line for the bottom-bar activity slot.
    pub fn post(&mut self, kind: crate::activity::ActivityKind, text: impl Into<String>) {
        self.outbox.push(crate::activity::Activity::new(kind, text));
    }

    pub fn post_activity(&mut self, activity: crate::activity::Activity) {
        self.outbox.push(activity);
    }
}

/// Read-only inputs for one frame of the Agents page.
#[derive(Debug, Clone)]
pub struct ChatPage<'a> {
    pub chat: &'a ChatState,
    pub run: Option<&'a RunSnapshot>,
    #[allow(dead_code)]
    pub mode_enabled: bool,
    #[allow(dead_code)]
    pub mode_tooltip: String,
    pub stop_enabled: bool,
    pub model_label: String,
    pub model_tooltip: String,
    pub target_label: Option<String>,
    pub controls: composer::ComposerControls,
    /// `@` mention candidates (built only while the draft contains `@`).
    pub mentions: Vec<popover::Mention>,
}

/// True while a turn is in flight from either the chat poll or the run-control snapshot.
pub fn page_busy(chat: &ChatState, run: Option<&RunSnapshot>) -> bool {
    chat.turn_busy()
        || run.is_some_and(|r| {
            matches!(
                r.state,
                RunState::Running | RunState::Pausing | RunState::Paused | RunState::Stopping
            )
        })
}

/// Pre-fills the composer from Memory "Ask Agent": replaces an empty draft, else appends
/// after a blank line so nothing the user typed is lost.
pub fn apply_ask_agent(draft: &mut String, text: &str) {
    if draft.trim().is_empty() {
        *draft = text.to_string();
    } else {
        draft.push_str("\n\n");
        draft.push_str(text);
    }
}

/// Same as `apply_ask_agent`, and also attaches a structured context chip when the prompt
/// references a hex memory range/address or review revision.
pub fn apply_ask_agent_with_chips(draft: &mut String, chips: &mut chips::ChipShelf, text: &str) {
    apply_ask_agent(draft, text);
    if let Some(chip) = chips::ContextChip::from_ask_agent_text(text) {
        chips.push(chip);
    }
}

pub fn draw_agents_page(
    ui: &mut Ui,
    t: &Tokens,
    page: &ChatPage<'_>,
    view: &mut ChatViewState,
    draft: &mut String,
    slot: &Arc<Mutex<ChatState>>,
    mut request_focus: bool,
) -> Vec<ChatAction> {
    let chat = page.chat;
    let mut actions = Vec::new();
    timeline::scope_full_outputs(
        ui.ctx(),
        chat.project.as_ref().map_or("", |p| p.id.as_str()),
        page.run.map_or("", |r| r.epoch.as_str()),
    );
    client::fetch_full_outputs(ui.ctx());
    // Reopen a file picked from the bottom-bar activity history.
    if let Some(target) = crate::activity::take_reopen(ui.ctx()) {
        view.active_popup = Some(popups::ChatPopup::open_file(
            view.stream.workspace_root.as_deref(),
            target.path,
            target.line,
        ));
    }
    if !chat.failed_answers.is_empty() {
        let failed = slot
            .lock()
            .map(|mut g| std::mem::take(&mut g.failed_answers))
            .unwrap_or_default();
        for call_id in failed {
            ask::answer_failed(&mut view.stream.ask_drafts, &call_id);
        }
    }
    if chat.rejected_draft.is_some() || chat.steer_notice.is_some() {
        let (rejected, steer_notice, rejected_attachments) = slot
            .lock()
            .map(|mut g| {
                (
                    g.rejected_draft.take(),
                    g.steer_notice.take(),
                    g.rejected_attachments.take(),
                )
            })
            .unwrap_or_default();
        // A refused send gives its attachments back to the composer.
        for att in rejected_attachments.unwrap_or_default() {
            let _ = view
                .composer
                .chips
                .push_attachment(chips::ContextChip::from_attachment(att));
        }
        let rejected = rejected.filter(|t| t != client::ATTACHMENT_ONLY_MESSAGE);
        if let Some(text) = rejected {
            if !view.queue.on_rejected(&text) && draft.trim().is_empty() {
                *draft = text;
            }
        }
        if let Some(notice) = steer_notice {
            let kind = if notice.starts_with("Steer failed") {
                ActivityKind::Error
            } else {
                ActivityKind::Warn
            };
            view.post(kind, notice);
        }
    }
    post_action_error(chat, view);
    post_host_errors(chat, view);
    let busy = page_busy(chat, page.run);
    let ready = chat.reachable && chat.has_chat_project();
    let turn_id = page.run.and_then(|r| r.turn_id.as_deref());
    // The agent waits on a question: Enter in the composer answers it (#166).
    let question_open = busy && client::open_question(&chat.messages).is_some();
    // Only a Stop that was actually sent pauses the queue; opening (or cancelling) the
    // Stop popover does not.
    let stop_seq = crate::transport::stop_dispatch_seq(ui.ctx());
    if stop_seq != view.seen_stop_seq {
        view.seen_stop_seq = stop_seq;
        view.queue.note_stop();
    }
    let last_kind = queue::last_turn_status(&chat.messages);
    if let Some(text) = view.queue.tick(queue::QueueTick {
        busy,
        ready,
        run_state: page.run.map(|r| r.state),
        last_kind,
    }) {
        view.stream.request_jump();
        client::send_message(Arc::clone(slot), text);
    }
    let page_rect = egui::Rect::from_min_size(ui.cursor().min, ui.available_size());
    let outer = page_rect.shrink(layout::PAGE_PAD);
    let outer_w = outer.width().max(1.0);
    // Workspace island: borderless `#08090D` well with symmetric `R_ISLAND` corners, full page
    // height like every other page's island. The header row sits inside its top edge, padded
    // like the side dock's header so the two rows line up. Separation comes from tonal
    // contrast alone (no stroke, no corner masks painted over the backdrop).
    let well_rect = outer;
    ui.painter()
        .rect_filled(well_rect, palette::R_ISLAND, palette::WELL_BG);
    let header_left = well_rect.left() + crate::shell::ISLAND_HEADER_INSET_X;
    let header_top =
        (well_rect.top() + crate::shell::ISLAND_HEADER_INSET_TOP).min(well_rect.bottom());
    let top_bar_rect = egui::Rect::from_min_size(
        egui::pos2(header_left, header_top),
        Vec2::new(
            (outer_w - 2.0 * crate::shell::ISLAND_HEADER_INSET_X).max(1.0),
            layout::HEADER_H,
        ),
    );
    let content_top = top_bar_rect.bottom().min(well_rect.bottom() - 1.0);
    let content =
        egui::Rect::from_min_max(egui::pos2(well_rect.left(), content_top), well_rect.max);
    let page_w = content.width().max(1.0);
    let page_h = content.height().max(1.0);
    let tier = layout::tier(page_w);
    let rail_visible = chat.has_conversation()
        && view.active_tab_id == "primary"
        && !chat.messages.is_empty()
        && page_w >= 220.0
        && page_h >= 160.0;
    let (col_w, side_pad) = layout::aligned_column(
        page_w,
        if rail_visible {
            turn_rail::RAIL_COL_W
        } else {
            0.0
        },
    );

    let row_h = ui.fonts(|f| f.row_height(&composer::text_font()));
    let metrics = layout::composer_metrics(view.composer.rows, row_h, page_h);
    let composer_total_h = metrics.box_h + composer::extra_chrome_height(&view.composer);
    let gate_h = gate_card::reserved_height(page.run, col_w);
    let queue_h = view.queue.reserved_height();
    // The notice wraps inside the column (`/help` lists every chat chord).
    let notice_w = (col_w - 12.0).max(40.0);
    let notice_h = view.notice.as_deref().map_or(0.0, |note| {
        let h = ui.fonts(|f| {
            f.layout(
                note.to_string(),
                egui::FontId::proportional(NOTICE_SIZE),
                palette::TEXT_MUTED,
                notice_w,
            )
            .size()
            .y
        });
        (h + 4.0).max(layout::NOTICE_H)
    });
    view.stream.live_agents = page.run.map(|r| r.agents.clone()).unwrap_or_default();
    view.stream.active_model_label = page.model_label.clone();

    let dock_h = (gate_h
        + queue_h
        + composer_total_h
        + notice_h
        + layout::DOCK_GAP
        + layout::DOCK_BOTTOM_PAD)
        .min((page_h - layout::STREAM_MIN_H).max(0.0));
    let stream_h = (page_h - dock_h).max(layout::STREAM_MIN_H);
    let stream_region = egui::Rect::from_min_size(content.min, Vec2::new(page_w, stream_h));
    let dock_region = egui::Rect::from_min_size(
        egui::pos2(content.left(), stream_region.bottom()),
        Vec2::new(page_w, dock_h),
    );

    if view.active_tab_id.is_empty() {
        view.active_tab_id = "primary".into();
    }

    let debugger_lease_holder = page
        .run
        .and_then(|r| r.debugger_lease.as_ref())
        .map(|l| l.holder_agent_id.clone());
    let active_workers = page
        .run
        .map(|r| {
            r.agents
                .iter()
                .filter(|a| a.status == "running" || a.status == "waiting_gate")
                .count()
        })
        .unwrap_or(0);

    // Build Multi-Agent Top Bar tabs: Primary Coordinator + delegated workers + local `+ Agent` tabs.
    let holder_ref = debugger_lease_holder.as_deref();
    let primary_holds_dbg = page.target_label.is_some()
        && holder_ref.is_none_or(|h| h.is_empty() || h == "primary" || h.starts_with("host-"));
    let mut tabs = vec![header::AgentTabItem {
        id: "primary".into(),
        title: header::session_label(
            chat.project.as_ref().map(|p| p.name.as_str()),
            &chat.session_id,
        ),
        role: String::new(),
        status: if busy {
            header::AgentTabStatus::Running
        } else if chat.has_conversation() {
            header::AgentTabStatus::Ok
        } else {
            header::AgentTabStatus::Idle
        },
        active: view.active_tab_id == "primary",
        holds_debugger_lease: primary_holds_dbg,
        closable: false,
    }];
    let live_agents: &[crate::transport::AgentRunSummary] =
        page.run.map(|r| r.agents.as_slice()).unwrap_or(&[]);
    let workers = worker_tabs(
        live_agents,
        &chat.workers,
        &view.active_tab_id,
        &view.closed_workers,
    );
    // A closed worker shown again runs again (or has a new task): its tab stays this time.
    view.closed_workers
        .retain(|id, _| !workers.iter().any(|tab| &tab.id == id));
    tabs.extend(workers);
    for extra in &view.extra_tabs {
        tabs.push(header::AgentTabItem {
            id: extra.id.clone(),
            title: extra.title.clone(),
            role: extra.role.clone(),
            status: header::AgentTabStatus::Idle,
            active: view.active_tab_id == extra.id,
            holds_debugger_lease: false,
            closable: true,
        });
    }
    // Ensure active tab exists; fall back to primary if a worker finished and disappeared.
    if !tabs.iter().any(|tab| tab.active) {
        view.active_tab_id = "primary".into();
        if let Some(first) = tabs.first_mut() {
            first.active = true;
        }
    }

    let hm = header::HeaderModel {
        session_label: header::session_label(
            chat.project.as_ref().map(|p| p.name.as_str()),
            &chat.session_id,
        ),
        target_label: page.target_label.clone(),
        reachable: chat.reachable,
        has_project: chat.has_active_project(),
        busy,
        has_messages: chat.has_conversation(),
        debugger_lease_holder,
        active_workers,
        tabs,
        popup_open: view.active_popup.is_some(),
        // Local agent tabs have no backend yet (#982).
        new_agent: false,
    };
    // 1. Multi-Agent Top Bar inside the top edge of the `#08090D` well.
    let header_action = region(ui, top_bar_rect, 0.0, |ui| header::show(ui, t, &hm).0);
    match header_action {
        Some(header::HeaderAction::InitChat) | Some(header::HeaderAction::New) => {
            client::start_new_chat(Arc::clone(slot));
            reset_for_new_chat(view);
        }
        Some(header::HeaderAction::Export) => {
            ui.ctx().copy_text(client::export_markdown(&chat.messages));
            view.post(ActivityKind::Done, "Copied conversation as Markdown");
        }
        Some(header::HeaderAction::OpenTarget) => actions.push(ChatAction::OpenMemory),
        Some(header::HeaderAction::SelectTab(id)) => {
            view.active_tab_id = id;
        }
        Some(header::HeaderAction::CloseTab(id)) => close_tabs(view, &[id], &chat.workers),
        Some(header::HeaderAction::CloseTabs(ids)) => close_tabs(view, &ids, &chat.workers),
        Some(header::HeaderAction::CopyAgentId(id)) => {
            ui.ctx().copy_text(id);
            view.post(ActivityKind::Done, "Copied agent id");
        }
        Some(header::HeaderAction::NewAgentTab) => {
            view.next_tab_seq += 1;
            let seq = view.next_tab_seq;
            let id = format!("agent-tab-{seq}");
            view.extra_tabs.push(ExtraAgentTab {
                id: id.clone(),
                title: format!("Agent #{seq}"),
                role: String::new(),
            });
            view.active_tab_id = id;
            request_focus = true;
        }
        None => {}
    }

    // 2. Stream / Timeline Stage inside the `#08090D` chat well.
    region(ui, stream_region, 0.0, |ui| {
        // Hard-clip the stream to the island: egui's ScrollArea otherwise widens its content clip
        // by `clip_rect_margin`, letting scrolled rows bleed above the island's top edge.
        ui.set_clip_rect(stream_region.intersect(ui.clip_rect()));
        let stream_rect = egui::Rect::from_min_size(
            ui.cursor().min,
            Vec2::new(page_w, stream_region.height().max(1.0)),
        );
        ui.allocate_new_ui(
            UiBuilder::new()
                .max_rect(stream_rect)
                .layout(Layout::top_down(Align::Min)),
            |ui| {
                ui.set_min_size(stream_rect.size());
                // A spawned agent's tab: its own chat (task, every tool call, its report).
                let worker_chat = chat
                    .workers
                    .get(&view.active_tab_id)
                    .filter(|m| !m.is_empty());
                let selected_worker = page.run.and_then(|r| {
                    r.agents
                        .iter()
                        .find(|a| a.agent_id == view.active_tab_id)
                        .cloned()
                });
                if let Some(messages) = worker_chat {
                    let id = view.active_tab_id.clone();
                    let mut ws = view.worker_streams.remove(&id).unwrap_or_default();
                    ws.workspace_root = view.stream.workspace_root.clone();
                    ws.active_model_label = view.stream.active_model_label.clone();
                    ws.turn_continuing = messages
                        .last()
                        .is_some_and(|m| m.status.as_deref() == Some("running"));
                    stream::show(
                        ui,
                        t,
                        &format!("{}:{id}", chat.session_id),
                        messages,
                        stream::StreamGeom { col_w, side_pad },
                        &mut ws,
                    );
                    view.stream.absorb_pending(&mut ws);
                    view.worker_streams.insert(id, ws);
                } else if let Some(worker) = selected_worker {
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.add_space(side_pad);
                        egui::Frame::NONE
                            .fill(palette::SURFACE_1)
                            .corner_radius(palette::R_CARD)
                            .inner_margin(egui::Margin::same(14))
                            .show(ui, |ui| {
                                ui.set_width((col_w - 28.0).max(160.0));
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&worker.agent_id)
                                            .strong()
                                            .size(14.0)
                                            .color(palette::VIOLET_TEXT),
                                    );
                                    egui::Frame::NONE
                                        .fill(palette::SURFACE_2)
                                        .corner_radius(palette::R_CHIP)
                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(&worker.role)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(palette::TEXT_SECONDARY),
                                            );
                                        });
                                    if worker.holds_debugger_lease {
                                        egui::Frame::NONE
                                            .fill(palette::TEAL_TINT)
                                            .corner_radius(palette::R_CHIP)
                                            .inner_margin(egui::Margin::symmetric(6, 2))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new("EXCLUSIVE DBG LEASE")
                                                        .monospace()
                                                        .size(10.0)
                                                        .color(palette::TEAL_TEXT),
                                                );
                                            });
                                    }
                                });
                                ui.add_space(6.0);
                                if !worker.task_summary.is_empty() {
                                    ui.label(
                                        RichText::new(&worker.task_summary)
                                            .size(13.0)
                                            .color(palette::TEXT_PRIMARY),
                                    );
                                }
                                if let Some(summary) = worker.summary.as_deref() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new(summary)
                                            .size(12.5)
                                            .color(palette::TEXT_SECONDARY),
                                    );
                                }
                                if let Some(err) = worker.error.as_deref() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new(err).size(12.5).color(palette::ROSE_TEXT),
                                    );
                                }
                                if worker.status == "running" || worker.status == "waiting_gate" {
                                    ui.add_space(10.0);
                                    let status_txt = worker
                                        .active_tool
                                        .as_deref()
                                        .map(stream::humanize_tool_name)
                                        .unwrap_or_else(|| "Working...".into());
                                    working::paint_working_pill(
                                        ui,
                                        &status_txt,
                                        None,
                                        crate::motion::reduce_motion(),
                                    );
                                }
                            });
                    });
                } else if !chat.has_conversation() || view.active_tab_id.starts_with("agent-tab-") {
                    let wm = welcome::WelcomeModel {
                        reachable: chat.reachable,
                        has_project: chat.has_active_project(),
                        provider_ready: chat.provider_ready,
                    };
                    let view_h = ui.available_height();
                    let act = egui::ScrollArea::vertical()
                        .id_salt(("agents_welcome", &view.active_tab_id))
                        .auto_shrink([false, false])
                        .show(ui, |ui| welcome::show(ui, t, &wm, col_w, view_h))
                        .inner;
                    match act {
                        Some(welcome::WelcomeAction::Fill(text)) => {
                            *draft = text;
                            request_focus = true;
                        }
                        Some(welcome::WelcomeAction::Send(text)) if ready && !busy => {
                            view.active_tab_id = "primary".into();
                            client::send_message(Arc::clone(slot), text);
                        }
                        _ => {}
                    }
                } else {
                    view.stream.turn_continuing = busy;
                    view.stream.rewind_ready = ready && !busy && !chat.sending;
                    stream::show(
                        ui,
                        t,
                        &chat.session_id,
                        &chat.messages,
                        stream::StreamGeom { col_w, side_pad },
                        &mut view.stream,
                    );
                }
            },
        );
    });

    // Drain rich stream actions (Reply, Diff View, Image/Thinking Popups, Launch, Toast).
    for sa in view.stream.take_pending_actions() {
        match sa {
            stream::StreamAction::ReplyTo(quote) => {
                view.composer.reply_to = Some(quote);
                request_focus = true;
            }
            stream::StreamAction::OpenAgentTab(agent_id) => {
                view.active_tab_id = agent_id;
            }
            stream::StreamAction::OpenDiff(path) => {
                actions.push(ChatAction::OpenDiff { rev: None, path });
            }
            stream::StreamAction::OpenTerminal => actions.push(ChatAction::OpenTerminal),
            stream::StreamAction::OpenAttachment(meta) => {
                // A workspace text file opens in the file viewer; anything else (images,
                // uploaded files) opens the attachment preview.
                match meta.path.clone().filter(|_| !meta.is_image()) {
                    Some(path) => {
                        view.active_popup = Some(popups::ChatPopup::open_file(
                            view.stream.workspace_root.as_deref(),
                            path.clone(),
                            None,
                        ));
                    }
                    None if meta.id.is_empty() => {
                        view.post(ActivityKind::Info, "Still sending; try again in a moment");
                    }
                    None => {
                        view.attach.preview = Some(attach::AttachmentPreview::open(ui.ctx(), meta));
                    }
                }
            }
            stream::StreamAction::OpenImagePopup { title, path } => {
                view.active_popup = Some(popups::ChatPopup::ImagePreview {
                    title,
                    path,
                    zoom: 1.0,
                    pan: egui::Vec2::ZERO,
                    show_aura: true,
                });
            }
            stream::StreamAction::OpenThinkingPopup {
                title,
                model,
                segments,
                segment_titles,
                total_ms,
            } => {
                view.active_popup = Some(popups::ChatPopup::ThinkingTrace {
                    title,
                    model,
                    segments,
                    segment_titles,
                    total_ms,
                });
            }
            stream::StreamAction::RebuildAndLaunch => {
                send_quick(
                    composer::REBUILD_PROMPT.to_string(),
                    ready,
                    busy,
                    turn_id,
                    view,
                    slot,
                );
            }
            stream::StreamAction::Toast(msg) => {
                view.post(ActivityKind::Done, msg);
            }
            stream::StreamAction::Resend { rewind_to, message } => {
                client::resend(Arc::clone(slot), rewind_to, message);
            }
            stream::StreamAction::AnswerQuestion { call_id, answers } => {
                client::answer_question(Arc::clone(slot), call_id, answers);
            }
        }
    }
    // Intercept FilePath deep links to open our native borderless FileViewer popup (with Selection attach!).
    {
        let mut passthrough = Vec::new();
        for link in view.stream.take_pending_links() {
            match link {
                stream::StreamDeepLink::FilePath { path, line } => {
                    view.active_popup = Some(popups::ChatPopup::open_file(
                        view.stream.workspace_root.as_deref(),
                        path.clone(),
                        line,
                    ));
                    view.post_activity(crate::activity::Activity::opened_file(&path, line));
                }
                other => passthrough.push(other),
            }
        }
        // Middle-clicked chips: pages of their own are queued; the rest open over this page.
        for link in view.stream.take_background_links() {
            match link {
                stream::StreamDeepLink::MemoryAddr { raw, addr } => {
                    actions.push(ChatAction::QueueMemory { raw, addr });
                }
                stream::StreamDeepLink::ConsoleOp { op_id, .. } => {
                    actions.push(ChatAction::QueueConsole(op_id));
                }
                other => passthrough.push(other),
            }
        }
        // Re-queue remaining deep links (`MemoryAddr`, `ConsoleOp`, `ReviewRev`) for `main.rs`.
        for link in passthrough {
            match link {
                stream::StreamDeepLink::ConsoleOp { op_id, .. } => {
                    actions.push(ChatAction::OpenConsole(
                        (!op_id.is_empty()).then_some(op_id),
                    ));
                }
                stream::StreamDeepLink::ReviewRev(rev) => {
                    actions.push(ChatAction::OpenDiff {
                        rev: Some(rev),
                        path: None,
                    });
                }
                stream::StreamDeepLink::MemoryAddr { .. } => {
                    // Push back so main.rs routes MemoryAddr to exact address!
                    view.stream.push_deep_link(link);
                }
                stream::StreamDeepLink::FilePath { .. } => {}
            }
        }
    }

    let centered = |ui: &mut Ui, add: &mut dyn FnMut(&mut Ui)| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(side_pad);
            ui.vertical(|ui| {
                ui.set_width(col_w);
                add(ui);
            });
        });
    };

    let out = region(ui, dock_region, layout::DOCK_GAP, |ui| {
        let mut gate_action = None;
        if gate_h > 0.0 {
            centered(ui, &mut |ui| gate_action = gate_card::show(ui, t, page.run));
        }
        match gate_action {
            Some(gate_card::GateAction::Approve) => actions.push(ChatAction::ApproveGate),
            Some(gate_card::GateAction::Reject) => {
                actions.push(ChatAction::RejectGate);
            }
            Some(gate_card::GateAction::Deny(note)) => actions.push(ChatAction::DenyGate(note)),
            Some(gate_card::GateAction::Inspect) => actions.push(ChatAction::InspectGate),
            None => {}
        }
        let mut queue_cmd = None;
        if queue_h > 0.0 {
            centered(ui, &mut |ui| {
                queue_cmd = view.queue.show_strip(ui, t, busy, tier);
            });
        }
        match queue_cmd {
            Some(queue::QueueCommand::Send(text)) if ready && !busy => {
                view.stream.request_jump();
                client::send_message(Arc::clone(slot), text);
            }
            Some(queue::QueueCommand::Send(text)) => {
                view.queue.push(&text);
            }
            Some(queue::QueueCommand::Steer(text)) => match turn_id {
                Some(tid) => client::steer(Arc::clone(slot), text, tid.to_string()),
                None => {
                    view.queue.push(&text);
                    view.post(
                        ActivityKind::Warn,
                        "This host reports no running turn id to steer.",
                    );
                }
            },
            Some(queue::QueueCommand::Edit(text)) => {
                apply_ask_agent(draft, &text);
                request_focus = true;
            }
            None => {}
        }

        let ws_root = view.stream.workspace_root.clone();
        let cm = composer::ComposerModel {
            busy,
            question_open,
            ready,
            not_ready_hint: not_ready_hint(chat),
            to_coordinator: view.active_tab_id != "primary",
            model_label: page.model_label.clone(),
            model_tooltip: page.model_tooltip.clone(),
            controls: page.controls.clone(),
            stop_enabled: page.stop_enabled,
            tier,
            mentions: &page.mentions,
            workspace_root: ws_root.as_deref(),
            quick: chat
                .project
                .as_ref()
                .map(|p| composer::QuickActions::for_project(&p.kind, &p.toolchain))
                .unwrap_or_default(),
        };
        let mut out = composer::ComposerOutput::default();
        centered(ui, &mut |ui| {
            out = composer::show(
                ui,
                t,
                &cm,
                &mut view.composer,
                draft,
                request_focus,
                metrics,
                col_w,
            );
        });

        if let Some(req) = out.attach {
            run_attach_request(ui.ctx(), view, req);
        }
        drive_attach_ui(ui.ctx(), t, view);

        if out.stop {
            actions.push(ChatAction::Stop);
        }
        if out.open_run_settings {
            actions.push(ChatAction::OpenRunSettings);
        }
        if let Some(model) = out.set_model.clone() {
            actions.push(ChatAction::SetModel(model));
        }
        if let Some(effort) = out.set_effort.clone() {
            actions.push(ChatAction::SetEffort(effort));
        }
        if let Some(tokens) = out.set_context_window {
            actions.push(ChatAction::SetContextWindow(tokens));
        }
        if let Some(pin) = out.set_pin {
            actions.push(ChatAction::SetPin(pin));
        }
        if let Some(fast) = out.set_fast {
            actions.push(ChatAction::SetFast(fast));
        }
        if out.open_context {
            actions.push(ChatAction::OpenContext);
        }
        if let Some(prompt) = out.quick_send.clone() {
            send_quick(prompt, ready, busy, turn_id, view, slot);
        }
        if out.open_diff {
            actions.push(ChatAction::OpenDiff {
                rev: None,
                path: None,
            });
        }
        if out.open_console {
            actions.push(ChatAction::OpenConsole(None));
        }
        if let Some(intent) = out.intent {
            view.active_tab_id = "primary".into();
            submit(
                intent,
                busy,
                question_open,
                ready,
                turn_id,
                draft,
                view,
                slot,
            );
        }
        if let Some(cmd) = out.command {
            run_slash_command(
                cmd,
                page,
                (busy, ready, turn_id),
                view,
                slot,
                ui.ctx(),
                &mut actions,
            );
        }
        if let Some(note) = view.notice.as_deref() {
            ui.horizontal(|ui| {
                ui.add_space(side_pad + 12.0);
                ui.allocate_ui(Vec2::new(notice_w, notice_h), |ui| {
                    ui.set_max_width(notice_w);
                    ui.add(
                        egui::Label::new(
                            RichText::new(note)
                                .color(palette::TEXT_MUTED)
                                .size(NOTICE_SIZE),
                        )
                        .wrap(),
                    );
                });
            });
        }
        out
    });

    // 3. Render active borderless Chat Popup (Thinking Trace, Image Preview, File Viewer).
    if let Some(mut popup) = view.active_popup.take() {
        let p_out = popups::show_popup(
            ui.ctx(),
            &mut popup,
            view.stream.workspace_root.as_deref(),
            &mut view.stream.image_cache,
        );
        if let Some(chip) = p_out.attach_chip {
            view.composer.chips.push(chip);
            request_focus = true;
        }
        if let Some(toast) = p_out.toast {
            view.post(ActivityKind::Done, toast);
        }
        if let Some(err) = p_out.error {
            view.post(ActivityKind::Error, err);
        }
        if !p_out.close {
            view.active_popup = Some(popup);
        }
    }

    // 4. Hand this frame's results to the app-wide activity feed (bottom bar, right corner).
    for activity in view.outbox.drain(..) {
        crate::activity::post(ui.ctx(), activity);
    }

    let _ = request_focus;

    let tier_label = match tier {
        layout::Tier::Wide => "wide",
        layout::Tier::Medium => "medium",
        layout::Tier::Compact => "compact",
    };
    diag::publish(diag::ChatDiagnostics {
        tier: tier_label.into(),
        center_w: col_w,
        composer_rows: view.composer.rows,
        composer_focused: out.editor.as_ref().is_some_and(|r| r.has_focus()),
        busy,
        turn_id: turn_id.map(str::to_string),
        chat_rev: chat.rev.unwrap_or(0),
        message_count: chat.messages.len(),
        queue_len: view.queue.len(),
        queue_paused: view.queue.paused().is_some(),
        popover_open: view.composer.popover.is_open(),
        gate_visible: gate_h > 0.0,
        chips_count: view.composer.chips.len(),
        reduce_motion: crate::motion::reduce_motion(),
    });
    ui.expand_to_include_rect(page_rect);
    actions
}

/// Draws `add` in `rect` (a region from `layout::regions`) below a `top_gap` inset. Regions
/// paint no frame of their own; they share the one page island.
fn region<R>(ui: &mut Ui, rect: egui::Rect, top_gap: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let inner = egui::Rect::from_min_max(
        egui::pos2(rect.left(), (rect.top() + top_gap).min(rect.bottom())),
        rect.max,
    );
    ui.allocate_new_ui(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.set_min_size(inner.size());
            ui.set_max_size(inner.size());
            add(ui)
        },
    )
    .inner
}

/// A failed send or new chat goes to the bottom bar once per action, not above the stream.
/// Keyed by the action's seq too, so a second refused send posts its reason again; the seq
/// is bumped in the same lock that clears the error, so the previous error never re-posts.
fn post_action_error(chat: &ChatState, view: &mut ChatViewState) {
    let key = (chat.action_seq, chat.action_error.clone());
    if key != view.posted_action_error {
        if let Some(err) = chat.action_error.as_deref() {
            view.post(ActivityKind::Error, capitalize_first(err));
        }
        view.posted_action_error = key;
    }
}

/// Posts the host's errors to the bottom bar once each, never inline on the page: a lost
/// connection (once per outage; the title bar's connection icon shows it while it lasts) and
/// the error the last turn ended with (once per distinct error).
fn post_host_errors(chat: &ChatState, view: &mut ChatViewState) {
    match chat.offline_notice() {
        Some(notice) if !view.posted_offline => {
            view.post(ActivityKind::Error, notice);
            view.posted_offline = true;
        }
        Some(_) => {}
        None => {
            if chat.reachable {
                view.posted_offline = false;
            }
        }
    }
    if chat.last_error != view.posted_turn_error {
        if let Some(err) = chat.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
            view.post(ActivityKind::Error, capitalize_first(err));
        }
        view.posted_turn_error = chat.last_error.clone();
    }
}

/// `send failed: x` -> `Send failed: x`, so host-side wording reads as a sentence in the bar.
fn capitalize_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Executes a `/` command picked in the composer popover.
fn run_slash_command(
    cmd: popover::SlashCommand,
    page: &ChatPage<'_>,
    (busy, ready, turn_id): (bool, bool, Option<&str>),
    view: &mut ChatViewState,
    slot: &Arc<Mutex<ChatState>>,
    ctx: &egui::Context,
    actions: &mut Vec<ChatAction>,
) {
    use popover::SlashCommand as C;
    view.notice = None;
    match cmd {
        C::Rebuild => send_quick(
            composer::REBUILD_PROMPT.to_string(),
            ready,
            busy,
            turn_id,
            view,
            slot,
        ),
        C::Diff => {
            actions.push(ChatAction::OpenDiff {
                rev: None,
                path: None,
            });
        }
        C::Console => {
            actions.push(ChatAction::OpenConsole(None));
        }
        C::Settings => {
            actions.push(ChatAction::OpenSettings);
        }
        C::New if busy => {
            view.post(
                ActivityKind::Warn,
                "A new session can start once the turn ends.",
            );
        }
        C::New => {
            client::start_new_chat(Arc::clone(slot));
            reset_for_new_chat(view);
        }
        C::Stop if busy && page.stop_enabled => {
            actions.push(ChatAction::Stop);
        }
        C::Stop => view.post(ActivityKind::Warn, "No running turn to stop."),
        C::Mode(mode) if page.mode_enabled => actions.push(ChatAction::SetMode(mode)),
        C::Mode(_) => view.post(ActivityKind::Warn, page.mode_tooltip.clone()),
        C::Export => {
            ctx.copy_text(client::export_markdown(&page.chat.messages));
            view.post(ActivityKind::Done, "Conversation copied as Markdown");
        }
        C::Clear => {
            view.queue.clear();
            view.post(ActivityKind::Done, "Queued follow-ups cleared");
        }
        C::Help => view.notice = Some(chat_help_text()),
    }
}

/// Text size of the notice under the composer.
const NOTICE_SIZE: f32 = 11.0;

/// Why the composer is off: the host is offline, the project is still mounting, or no chat
/// session is open.
fn not_ready_hint(chat: &ChatState) -> &'static str {
    let mounting = chat
        .project
        .as_ref()
        .is_some_and(|p| !p.id.is_empty() && p.mount_status == "pending");
    if !chat.reachable {
        "Host offline, reconnecting..."
    } else if mounting {
        "Project mounting, one moment..."
    } else {
        composer::NO_SESSION_HINT
    }
}

/// Sends a canned prompt (the Rebuild and Pull & Clean pills, `/rebuild`, a build strip's
/// Launch) to the coordinator: steered into a running turn, queued when there is no turn id
/// to steer, else sent.
fn send_quick(
    prompt: String,
    ready: bool,
    busy: bool,
    turn_id: Option<&str>,
    view: &mut ChatViewState,
    slot: &Arc<Mutex<ChatState>>,
) {
    view.active_tab_id = "primary".into();
    if !ready {
        view.post(ActivityKind::Warn, "Start a chat session first");
    } else if busy {
        match turn_id {
            Some(tid) => client::steer(Arc::clone(slot), prompt, tid.to_string()),
            None => {
                view.queue.push(&prompt);
                view.post(ActivityKind::Info, "Queued for the next turn");
            }
        }
    } else {
        view.stream.request_jump();
        client::send_message(Arc::clone(slot), prompt);
    }
}

/// Closes the tabs `ids`; closing the active one shows the primary tab.
fn close_tabs(
    view: &mut ChatViewState,
    ids: &[String],
    chats: &std::collections::BTreeMap<String, Vec<client::ChatMessage>>,
) {
    view.extra_tabs.retain(|tab| !ids.contains(&tab.id));
    // Header tabs are closable only when finished, and the primary tab never is.
    for id in ids.iter().filter(|id| *id != "primary") {
        let len = chats.get(id).map_or(0, Vec::len);
        view.closed_workers.insert(id.clone(), len);
    }
    if ids.contains(&view.active_tab_id) {
        view.active_tab_id = "primary".into();
    }
}

/// What the page drops when a new chat starts: the stream state, and any worker tab (the
/// new chat starts on the primary tab, from the header's New Chat or `/new`).
fn reset_for_new_chat(view: &mut ChatViewState) {
    view.stream = stream::StreamState::default();
    view.active_tab_id = "primary".into();
    view.closed_workers.clear();
}

/// One-line summary of the chat chords from the shortcut registry.
pub fn chat_help_text() -> String {
    crate::shortcuts::SHORTCUTS
        .iter()
        .filter(|e| e.scope == crate::shortcuts::ShortcutScope::Chat)
        .map(|e| format!("{} {}", e.chord, e.action))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Routes a composer intent: idle sends go to the host, busy intents go to the queue.
#[allow(clippy::too_many_arguments)]
fn submit(
    intent: ComposerIntent,
    busy: bool,
    question_open: bool,
    ready: bool,
    turn_id: Option<&str>,
    draft: &mut String,
    view: &mut ChatViewState,
    slot: &Arc<Mutex<ChatState>>,
) {
    // The first Selection chip travels as the structured selection on the user bubble; any
    // further ones go in the prompt text like other chips, so none is lost.
    let sel_at = view
        .composer
        .chips
        .chips
        .iter()
        .position(|c| c.to_selection_attachment().is_some());
    let selection = sel_at.and_then(|i| view.composer.chips.chips[i].to_selection_attachment());
    let mut non_sel = chips::ChipShelf::default();
    for (i, c) in view.composer.chips.chips.iter().enumerate() {
        if Some(i) != sel_at {
            non_sel.push(c.clone());
        }
    }
    let text = non_sel.format_for_prompt(draft);
    let attachments = view.composer.chips.outgoing();
    if text.is_empty() && selection.is_none() && attachments.is_empty() {
        return;
    }
    let reply_to = view.composer.reply_to.clone();
    let intent = answer_intent(resolve_intent(intent, busy), question_open);
    if !attachments.is_empty() && intent != ComposerIntent::Send {
        // Queue and steer carry text only; files wait in the composer for the next send.
        view.post(
            ActivityKind::Warn,
            "Attachments go with the next message, once this turn finishes.",
        );
        return;
    }
    match intent {
        ComposerIntent::Send => {
            if ready && !busy {
                view.composer.history.record(draft);
                draft.clear();
                view.composer.chips.clear();
                view.composer.reply_to = None;
                view.notice = None;
                view.stream.request_jump();
                client::send_message_with_meta(
                    Arc::clone(slot),
                    text,
                    reply_to,
                    selection,
                    attachments,
                );
            }
        }
        busy_intent => match view.queue.offer(busy_intent, &text, turn_id) {
            queue::QueueOutcome::Queued => {
                view.composer.history.record(draft);
                draft.clear();
                view.composer.chips.clear();
                view.composer.reply_to = None;
                view.notice = None;
            }
            queue::QueueOutcome::Steer(text) => {
                view.composer.history.record(draft);
                draft.clear();
                view.composer.chips.clear();
                view.composer.reply_to = None;
                view.notice = None;
                view.stream.request_jump();
                if let Some(tid) = turn_id {
                    client::steer(Arc::clone(slot), text, tid.to_string());
                }
            }
            queue::QueueOutcome::Declined { reason } => view.post(ActivityKind::Warn, reason),
        },
    }
}

/// Runs an Attach menu action: open the workspace picker or the native dialog, or turn
/// the clipboard picture into a chip.
fn run_attach_request(ctx: &egui::Context, view: &mut ChatViewState, req: attach::AttachRequest) {
    match req {
        attach::AttachRequest::WorkspaceFile => {
            view.attach.picker = Some(attach::WorkspacePicker::new(ctx));
        }
        attach::AttachRequest::DiskFile => {
            attach::spawn_disk_dialog(ctx, std::sync::Arc::clone(&view.attach.disk_pick));
        }
        attach::AttachRequest::PasteImage => {
            view.composer.pasted_images += 1;
            let n = view.composer.pasted_images;
            match attach::paste_image_chip(n)
                .and_then(|chip| view.composer.chips.push_attachment(chip))
            {
                Ok(()) => {}
                // A Ctrl+V with neither text nor a picture is not worth a warning.
                Err(e) if e.contains("no image") => view.composer.pasted_images -= 1,
                Err(e) => attach::warn(ctx, format!("Not attached: {e}")),
            }
        }
    }
}

/// Per-frame attach work: files chosen in the native dialog, the workspace picker, and the
/// preview of a sent attachment.
fn drive_attach_ui(ctx: &egui::Context, t: &Tokens, view: &mut ChatViewState) {
    let picked = view
        .attach
        .disk_pick
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .unwrap_or_default();
    for path in picked {
        let root = view.stream.workspace_root.clone();
        match chips::ContextChip::from_dropped_path(&path, root.as_deref())
            .and_then(|c| view.composer.chips.push_attachment(c))
        {
            Ok(()) => {}
            Err(e) => attach::warn(ctx, format!("Not attached: {e}")),
        }
    }
    if let Some(picker) = view.attach.picker.as_mut() {
        match attach::show_workspace_picker(ctx, t, picker) {
            attach::PickerOutcome::Open => {}
            attach::PickerOutcome::Close => view.attach.picker = None,
            attach::PickerOutcome::Picked(path) => {
                let chip = chips::ContextChip::from_attachment(
                    client::OutgoingAttachment::WorkspaceFile { path },
                );
                if let Err(e) = view.composer.chips.push_attachment(chip) {
                    attach::warn(ctx, format!("Not attached: {e}"));
                }
                view.attach.picker = None;
            }
        }
    }
    if let Some(preview) = view.attach.preview.as_mut() {
        if !attach::show_preview(ctx, t, preview) {
            view.attach.preview = None;
        }
    }
}

/// A `Send` that lands while busy (button raced the poll) becomes a `Queue`; `Queue` and
/// `Steer` after the turn ended become a plain `Send`.
pub fn resolve_intent(intent: ComposerIntent, busy: bool) -> ComposerIntent {
    match (intent, busy) {
        (ComposerIntent::Send, true) => ComposerIntent::Queue,
        (_, false) => ComposerIntent::Send,
        (other, true) => other,
    }
}

/// While the agent waits on a question a queued reply would never run (the turn waits for
/// it), so it goes now, as the answer (#166).
pub fn answer_intent(intent: ComposerIntent, question_open: bool) -> ComposerIntent {
    match intent {
        ComposerIntent::Queue if question_open => ComposerIntent::Steer,
        other => other,
    }
}

/// Tabs for spawned agents: every agent the run reports now (live status), then every agent
/// that has a chat from earlier in this conversation, so a finished agent keeps its tab.
/// A finished agent's tab can be closed (#982); a closed tab stays hidden until that agent
/// runs again or its chat grows.
fn worker_tabs(
    live: &[crate::transport::AgentRunSummary],
    chats: &std::collections::BTreeMap<String, Vec<client::ChatMessage>>,
    active: &str,
    closed: &std::collections::HashMap<String, usize>,
) -> Vec<header::AgentTabItem> {
    let mut tabs = all_worker_tabs(live, chats, active);
    for tab in &mut tabs {
        tab.closable = matches!(
            tab.status,
            header::AgentTabStatus::Ok | header::AgentTabStatus::Err
        );
    }
    tabs.retain(|tab| {
        !tab.closable || closed.get(&tab.id) != Some(&chats.get(&tab.id).map_or(0, Vec::len))
    });
    tabs
}

fn all_worker_tabs(
    live: &[crate::transport::AgentRunSummary],
    chats: &std::collections::BTreeMap<String, Vec<client::ChatMessage>>,
    active: &str,
) -> Vec<header::AgentTabItem> {
    let mut tabs: Vec<header::AgentTabItem> = live
        .iter()
        .map(|agent| header::AgentTabItem {
            id: agent.agent_id.clone(),
            title: agent.agent_id.clone(),
            role: agent.role.clone(),
            status: match agent.status.as_str() {
                "running" | "waiting_gate" => header::AgentTabStatus::Running,
                "completed" => header::AgentTabStatus::Ok,
                "failed" => header::AgentTabStatus::Err,
                _ => header::AgentTabStatus::Idle,
            },
            active: active == agent.agent_id,
            holds_debugger_lease: agent.holds_debugger_lease,
            closable: false,
        })
        .collect();
    for (id, messages) in chats {
        if messages.is_empty() || tabs.iter().any(|t| &t.id == id) {
            continue;
        }
        let last = messages.iter().rev().find(|m| m.role == "assistant");
        tabs.push(header::AgentTabItem {
            id: id.clone(),
            title: id.clone(),
            // `researcher-1` -> `researcher`.
            role: id
                .rsplit_once('-')
                .map(|(r, _)| r)
                .unwrap_or(id)
                .to_string(),
            status: match last.and_then(|m| m.status.as_deref()) {
                Some("running") => header::AgentTabStatus::Running,
                Some("final") => header::AgentTabStatus::Ok,
                Some("error") => header::AgentTabStatus::Err,
                _ => header::AgentTabStatus::Idle,
            },
            active: active == id,
            holds_debugger_lease: false,
            closable: false,
        });
    }
    tabs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawned_agents_keep_a_tab_after_they_finish() {
        let live = vec![crate::transport::AgentRunSummary {
            agent_id: "editor-1".into(),
            role: "editor".into(),
            status: "running".into(),
            ..Default::default()
        }];
        let msg = |role: &str, status: &str| client::ChatMessage {
            role: role.into(),
            status: Some(status.into()),
            ..client::ChatMessage::default()
        };
        let mut chats = std::collections::BTreeMap::new();
        chats.insert(
            "editor-1".to_string(),
            vec![msg("user", "final"), msg("assistant", "running")],
        );
        chats.insert(
            "researcher-1".to_string(),
            vec![msg("user", "final"), msg("assistant", "final")],
        );
        chats.insert("verifier-1".to_string(), Vec::new());

        let tabs = worker_tabs(&live, &chats, "researcher-1", &Default::default());
        let ids: Vec<&str> = tabs.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            ["editor-1", "researcher-1"],
            "one tab per agent with a chat"
        );
        assert_eq!(tabs[0].status, header::AgentTabStatus::Running);
        assert_eq!(tabs[1].status, header::AgentTabStatus::Ok);
        assert_eq!(tabs[1].role, "researcher");
        assert!(tabs[1].active);
        assert!(!tabs[0].active);
    }

    /// #982 M1: a finished worker's tab can be closed; it comes back if that agent runs again.
    #[test]
    fn finished_worker_tabs_close_and_come_back_when_the_agent_runs_again() {
        let msg = |role: &str, status: &str| client::ChatMessage {
            role: role.into(),
            status: Some(status.into()),
            ..client::ChatMessage::default()
        };
        let mut chats = std::collections::BTreeMap::new();
        chats.insert(
            "researcher-1".to_string(),
            vec![msg("user", "final"), msg("assistant", "final")],
        );
        chats.insert(
            "editor-1".to_string(),
            vec![msg("user", "final"), msg("assistant", "running")],
        );
        let none = std::collections::HashMap::new();
        let tabs = worker_tabs(&[], &chats, "primary", &none);
        let closable = |tabs: &[header::AgentTabItem], id: &str| {
            tabs.iter().find(|t| t.id == id).map(|t| t.closable)
        };
        assert_eq!(closable(&tabs, "researcher-1"), Some(true), "finished");
        assert_eq!(closable(&tabs, "editor-1"), Some(false), "still running");

        let closed: std::collections::HashMap<String, usize> =
            [("researcher-1".to_string(), 2)].into();
        let tabs = worker_tabs(&[], &chats, "primary", &closed);
        assert_eq!(
            closable(&tabs, "researcher-1"),
            None,
            "closed tabs stay closed"
        );

        let mut grown = chats.clone();
        grown
            .get_mut("researcher-1")
            .unwrap()
            .extend([msg("user", "final"), msg("assistant", "final")]);
        let tabs = worker_tabs(&[], &grown, "primary", &closed);
        assert_eq!(
            closable(&tabs, "researcher-1"),
            Some(true),
            "a closed worker given a new task is back"
        );

        let live = vec![crate::transport::AgentRunSummary {
            agent_id: "researcher-1".into(),
            role: "researcher".into(),
            status: "running".into(),
            ..Default::default()
        }];
        let tabs = worker_tabs(&live, &chats, "primary", &closed);
        assert_eq!(
            closable(&tabs, "researcher-1"),
            Some(false),
            "a closed worker that runs again is back"
        );

        // Closing a worker tab through the page hides it and falls back to the primary tab.
        let mut view = ChatViewState {
            active_tab_id: "researcher-1".into(),
            ..Default::default()
        };
        close_tabs(&mut view, &["researcher-1".to_string()], &chats);
        assert_eq!(view.active_tab_id, "primary");
        assert_eq!(view.closed_workers.get("researcher-1"), Some(&2));
    }

    /// #982: `/new` puts the page back on the primary tab, as the header's New Chat does.
    #[test]
    fn a_new_chat_returns_to_the_primary_tab() {
        let mut view = ChatViewState {
            active_tab_id: "researcher-1".into(),
            ..Default::default()
        };
        reset_for_new_chat(&mut view);
        assert_eq!(view.active_tab_id, "primary");
    }
    use crate::transport::RunSnapshot;

    #[test]
    fn ask_agent_prefills_an_empty_composer_and_appends_to_a_draft() {
        let mut draft = String::new();
        apply_ask_agent(&mut draft, "[Memory] About pid 40\nQuestion: ");
        assert_eq!(draft, "[Memory] About pid 40\nQuestion: ");
        let mut typed = "why is this 42?".to_string();
        apply_ask_agent(&mut typed, "[Memory] About pid 40");
        assert_eq!(typed, "why is this 42?\n\n[Memory] About pid 40");
    }

    #[test]
    fn caret_to_end_places_the_composer_caret_after_the_prefilled_draft() {
        let ctx = egui::Context::default();
        let id = composer::draft_id();
        let draft = "Explain 0x404000.\nQuestion: ";
        composer::caret_to_end(&ctx, id, draft);
        let st = egui::text_edit::TextEditState::load(&ctx, id).expect("state stored");
        let range = st.cursor.char_range().expect("caret set");
        assert_eq!(range.primary.index, draft.chars().count());
        assert_eq!(range.secondary.index, draft.chars().count());
    }

    #[test]
    fn intents_resolve_against_the_current_run_state() {
        use ComposerIntent::*;
        assert_eq!(resolve_intent(Send, false), Send);
        assert_eq!(resolve_intent(Send, true), Queue);
        assert_eq!(resolve_intent(Queue, true), Queue);
        assert_eq!(resolve_intent(Steer, true), Steer);
        assert_eq!(resolve_intent(Queue, false), Send);
        assert_eq!(resolve_intent(Steer, false), Send);
        assert_eq!(
            answer_intent(Queue, true),
            Steer,
            "a reply answers the question"
        );
        assert_eq!(answer_intent(Queue, false), Queue);
        assert_eq!(answer_intent(Send, true), Send);
    }

    #[test]
    fn busy_follows_chat_poll_or_run_snapshot() {
        let idle = ChatState::default();
        assert!(!page_busy(&idle, None));
        let mut run = RunSnapshot {
            state: RunState::Paused,
            ..Default::default()
        };
        assert!(page_busy(&idle, Some(&run)));
        run.state = RunState::AwaitingReview;
        assert!(!page_busy(&idle, Some(&run)));
        let running = ChatState {
            host_status: "running".into(),
            ..Default::default()
        };
        assert!(page_busy(&running, None));
    }

    #[test]
    fn enter_while_busy_queues_and_clears_the_draft() {
        let slot = Arc::new(Mutex::new(ChatState::default()));
        let mut view = ChatViewState::default();
        let mut draft = "follow up".to_string();
        submit(
            ComposerIntent::Queue,
            true,
            false,
            true,
            Some("t-1"),
            &mut draft,
            &mut view,
            &slot,
        );
        assert!(draft.is_empty());
        assert_eq!(view.queue.len(), 1);
        let mut empty = String::new();
        submit(
            ComposerIntent::Send,
            false,
            false,
            true,
            None,
            &mut empty,
            &mut view,
            &slot,
        );
        assert!(view.notice.is_none(), "empty drafts are a no-op");
    }

    #[test]
    fn steer_without_a_turn_id_keeps_the_draft_and_explains_why() {
        let slot = Arc::new(Mutex::new(ChatState::default()));
        let mut view = ChatViewState::default();
        let mut draft = "look at rsp".to_string();
        submit(
            ComposerIntent::Steer,
            true,
            false,
            true,
            None,
            &mut draft,
            &mut view,
            &slot,
        );
        assert_eq!(draft, "look at rsp");
        assert!(view.notice.is_none(), "nothing under the composer");
        assert!(
            view.outbox
                .iter()
                .any(|a| a.kind == crate::activity::ActivityKind::Warn),
            "the reason goes to the bottom bar"
        );
        assert!(view.queue.is_empty());
    }

    #[test]
    fn the_same_refusal_posts_again_for_each_send_but_not_every_frame() {
        let mut view = ChatViewState::default();
        let mut chat = ChatState::default();
        let posts = |chat: &ChatState, view: &mut ChatViewState| {
            post_action_error(chat, view);
            view.outbox.drain(..).count()
        };
        let refuse = |chat: &mut ChatState| {
            chat.action_error = None;
            chat.action_seq += 1;
            chat.action_error = Some("no API key is set".into());
        };
        refuse(&mut chat);
        assert_eq!(posts(&chat, &mut view), 1);
        assert_eq!(
            posts(&chat, &mut view),
            0,
            "once per refusal, not per frame"
        );
        refuse(&mut chat);
        assert_eq!(posts(&chat, &mut view), 1, "a second send posts again");
    }

    #[test]
    fn host_errors_reach_the_bottom_bar_once_each() {
        let mut view = ChatViewState::default();
        let mut chat = ChatState {
            offline_error: Some("http://127.0.0.1:7410/api/chat: Network Error".into()),
            ..ChatState::default()
        };
        let texts = |view: &mut ChatViewState| -> Vec<String> {
            view.outbox.drain(..).map(|a| a.text).collect()
        };

        post_host_errors(&chat, &mut view);
        post_host_errors(&chat, &mut view);
        assert_eq!(
            texts(&mut view),
            vec!["Lost connection to the host (127.0.0.1:7410)"],
            "one post per outage, without the raw transport error"
        );

        chat.reachable = true;
        chat.offline_error = None;
        chat.last_error = Some("model returned 500".into());
        post_host_errors(&chat, &mut view);
        post_host_errors(&chat, &mut view);
        assert_eq!(texts(&mut view), vec!["Model returned 500"]);

        chat.reachable = false;
        chat.offline_error = Some("down".into());
        post_host_errors(&chat, &mut view);
        assert_eq!(
            texts(&mut view),
            vec!["Lost connection to the host"],
            "a new outage posts again"
        );
    }

    #[test]
    fn refused_queued_send_stays_queued_instead_of_refilling_the_composer() {
        let mut view = ChatViewState::default();
        view.queue.push("queued one");
        view.queue.tick(queue::QueueTick {
            busy: true,
            ready: true,
            ..Default::default()
        });
        let sent = view.queue.tick(queue::QueueTick {
            busy: false,
            ready: true,
            ..Default::default()
        });
        assert_eq!(sent.as_deref(), Some("queued one"));
        let chat = ChatState {
            rejected_draft: Some("queued one".into()),
            ..ready_chat(false)
        };
        let ctx = egui::Context::default();
        let mut draft = String::new();
        page_frame(
            &ctx,
            Vec2::new(1152.0, 760.0),
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![],
        );
        assert!(draft.is_empty());
        assert_eq!(view.queue.len(), 1);
    }

    #[allow(clippy::too_many_arguments)]
    fn page_frame(
        ctx: &egui::Context,
        size: Vec2,
        chat: &ChatState,
        run: Option<&RunSnapshot>,
        view: &mut ChatViewState,
        draft: &mut String,
        focus: bool,
        events: Vec<egui::Event>,
    ) -> (Vec<ChatAction>, egui::Rect) {
        let t = Tokens::default();
        let slot = Arc::new(Mutex::new(chat.clone()));
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut used = egui::Rect::NOTHING;
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let page = ChatPage {
                    chat,
                    run,
                    mode_enabled: true,
                    mode_tooltip: String::new(),
                    stop_enabled: true,
                    model_label: "grok-4".into(),
                    model_tooltip: String::new(),
                    target_label: Some("pid 40 hello".into()),
                    controls: composer::ComposerControls::default(),
                    mentions: vec![popover::Mention::new(
                        popover::MentionKind::Target,
                        "pid 40 hello",
                    )],
                };
                actions = draw_agents_page(ui, &t, &page, view, draft, &slot, focus);
                used = ui.min_rect();
            });
        });
        (actions, used)
    }

    /// One page frame; returns the actions and every painted text with its rect.
    fn page_texts(
        ctx: &egui::Context,
        size: Vec2,
        chat: &ChatState,
        view: &mut ChatViewState,
        events: Vec<egui::Event>,
    ) -> (Vec<ChatAction>, Vec<(String, egui::Rect)>) {
        let t = Tokens::default();
        let slot = Arc::new(Mutex::new(chat.clone()));
        let mut draft = String::new();
        let mut actions = Vec::new();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let page = ChatPage {
                        chat,
                        run: None,
                        mode_enabled: true,
                        mode_tooltip: String::new(),
                        stop_enabled: true,
                        model_label: "grok-4".into(),
                        model_tooltip: String::new(),
                        target_label: None,
                        controls: composer::ComposerControls::default(),
                        mentions: Vec::new(),
                    };
                    actions = draw_agents_page(ui, &t, &page, view, &mut draft, &slot, false);
                });
            },
        );
        let texts = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.galley.rect.translate(ts.pos.to_vec2()),
                )),
                _ => None,
            })
            .collect();
        (actions, texts)
    }

    /// #982 M5: `/rebuild` and a build strip's Launch send the Rebuild pill's prompt (busy
    /// with no turn id to steer, so it waits in the queue) instead of a toast.
    #[test]
    fn slash_rebuild_and_launch_send_the_rebuild_prompt() {
        let ctx = egui::Context::default();
        let chat = ready_chat(true);
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        let size = Vec2::new(1152.0, 760.0);
        page_frame(&ctx, size, &chat, None, &mut view, &mut draft, true, vec![]);
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![egui::Event::Text("/rebuild".into())],
        );
        assert!(view.composer.popover.is_open());
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let queued = |view: &ChatViewState| {
            view.queue
                .items()
                .filter(|i| i.text == composer::REBUILD_PROMPT)
                .count()
        };
        assert_eq!(queued(&view), 1, "/rebuild sends the pill's prompt");

        view.queue.clear();
        view.stream
            .push_action(stream::StreamAction::RebuildAndLaunch);
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![],
        );
        assert_eq!(queued(&view), 1, "Launch sends it too");
    }

    /// #982 M6: a `rev N` chip opens Review on that revision.
    #[test]
    fn a_revision_chip_opens_review_on_that_revision() {
        let ctx = egui::Context::default();
        let chat = ready_chat(false);
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        view.stream
            .push_deep_link(stream::StreamDeepLink::ReviewRev(3));
        let (actions, _) = page_frame(
            &ctx,
            Vec2::new(1152.0, 760.0),
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![],
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ChatAction::OpenDiff {
                    rev: Some(3),
                    path: None
                }
            )),
            "{actions:?}"
        );
    }

    /// #982 M2: on a worker's tab the composer says where its messages go.
    #[test]
    fn a_worker_tab_composer_says_messages_go_to_the_coordinator() {
        let ctx = egui::Context::default();
        let mut chat = ready_chat(false);
        let worker = client::ChatMessage {
            role: "assistant".into(),
            text: "Read the allocator.".into(),
            status: Some("final".into()),
            ..client::ChatMessage::default()
        };
        chat.workers.insert("researcher-1".into(), vec![worker]);
        let size = Vec2::new(1152.0, 760.0);
        let mut view = ChatViewState::default();
        page_texts(&ctx, size, &chat, &mut view, vec![]);
        let (_, texts) = page_texts(&ctx, size, &chat, &mut view, vec![]);
        let label = "Messages go to the coordinator";
        assert!(
            !texts.iter().any(|(s, _)| s.contains(label)),
            "not on primary"
        );
        view.active_tab_id = "researcher-1".into();
        page_texts(&ctx, size, &chat, &mut view, vec![]);
        let (_, texts) = page_texts(&ctx, size, &chat, &mut view, vec![]);
        assert!(
            texts.iter().any(|(s, _)| s.contains(label)),
            "{:?}",
            texts.iter().map(|(s, _)| s).collect::<Vec<_>>()
        );
    }

    /// #982: `/help` wraps inside the column instead of running off the page.
    #[test]
    fn help_wraps_inside_the_page() {
        for size in [Vec2::new(1152.0, 760.0), Vec2::new(686.0, 700.0)] {
            let ctx = egui::Context::default();
            let chat = ready_chat(false);
            let mut view = ChatViewState {
                notice: Some(chat_help_text()),
                ..Default::default()
            };
            page_texts(&ctx, size, &chat, &mut view, vec![]);
            let (_, texts) = page_texts(&ctx, size, &chat, &mut view, vec![]);
            let help = texts
                .iter()
                .find(|(s, _)| s.contains("Ctrl+Enter"))
                .map(|(_, r)| *r)
                .expect("the help notice is painted");
            assert!(
                help.right() <= size.x + 0.5 && help.bottom() <= size.y + 0.5,
                "{size:?}: {help:?}"
            );
        }
    }

    /// #982: the composer's hint says why it is off: offline, or a project still mounting.
    #[test]
    fn the_not_ready_hint_names_offline_and_mounting() {
        let offline = ChatState {
            reachable: false,
            offline_error: Some("http://127.0.0.1:7410/api/chat: Connection Failed".into()),
            ..ready_chat(false)
        };
        let painted = painted_text(&offline);
        assert!(painted.contains("Host offline"), "{painted}");
        assert!(!painted.contains("Start a chat session to message the agent"));

        let mut mounting = ready_chat(false);
        mounting.project.as_mut().unwrap().kind = "upload".into();
        mounting.project.as_mut().unwrap().mount_status = "pending".into();
        let painted = painted_text(&mounting);
        assert!(painted.contains("Project mounting"), "{painted}");
        assert!(!painted.contains("Start a chat session to message the agent"));
    }

    fn painted_text(chat: &ChatState) -> String {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let slot = Arc::new(Mutex::new(chat.clone()));
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        let mut painted = String::new();
        for _ in 0..2 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1152.0, 760.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let page = ChatPage {
                            chat,
                            run: None,
                            mode_enabled: true,
                            mode_tooltip: String::new(),
                            stop_enabled: true,
                            model_label: "grok-4".into(),
                            model_tooltip: String::new(),
                            target_label: None,
                            controls: composer::ComposerControls::default(),
                            mentions: Vec::new(),
                        };
                        draw_agents_page(ui, &t, &page, &mut view, &mut draft, &slot, false);
                    });
                },
            );
            painted = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        painted
    }

    /// Text on the page, and whether the busy-turn stop square is painted.
    fn page_paint(chat: &ChatState) -> (String, bool) {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let slot = Arc::new(Mutex::new(chat.clone()));
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        let mut painted = String::new();
        let mut stop = false;
        let stop_fill = palette::ROSE_TINT;
        for _ in 0..2 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1152.0, 760.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let page = ChatPage {
                            chat,
                            run: None,
                            mode_enabled: true,
                            mode_tooltip: String::new(),
                            stop_enabled: true,
                            model_label: "grok-4".into(),
                            model_tooltip: String::new(),
                            target_label: None,
                            controls: composer::ComposerControls::default(),
                            mentions: Vec::new(),
                        };
                        draw_agents_page(ui, &t, &page, &mut view, &mut draft, &slot, false);
                    });
                },
            );
            painted = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .chain(palette::accessible_labels(&out))
                .collect::<Vec<_>>()
                .join("\n");
            stop = out.shapes.iter().any(|c| match &c.shape {
                egui::Shape::Rect(r) => {
                    r.fill == stop_fill
                        && (r.rect.width() - 30.0).abs() < 1.0
                        && (r.rect.height() - 30.0).abs() < 1.0
                }
                _ => false,
            });
        }
        (painted, stop)
    }

    #[test]
    fn continuing_turn_keeps_the_promise_in_progress_and_the_stop_control() {
        let mut chat = ready_chat(true);
        chat.messages[1].text = "I'll investigate the crash.".into();
        chat.messages[1].status = Some("final".into());
        let (painted, stop) = page_paint(&chat);
        assert!(painted.contains("Working..."), "{painted}");
        assert!(
            !painted.contains("investigate"),
            "the closer is not the end of the turn: {painted}"
        );
        assert!(stop, "stop stays while the turn continues");

        let mut done = ready_chat(false);
        done.messages[1].text = "I'll investigate the crash.".into();
        done.messages[1].status = Some("final".into());
        let (painted, stop) = page_paint(&done);
        assert!(painted.contains("I'll investigate the crash."), "{painted}");
        assert!(painted.contains("Copy response"), "{painted}");
        assert!(!stop, "an idle turn has no stop control");

        let mut answer = ready_chat(true);
        answer.messages[1].text = "Fixed the clamp in decode.".into();
        answer.messages[1].status = Some("final".into());
        let (painted, stop) = page_paint(&answer);
        assert!(painted.contains("Fixed the clamp in decode."), "{painted}");
        assert!(painted.contains("Copy response"), "{painted}");
        assert!(
            stop,
            "a finished answer while the host is busy still has stop"
        );
    }

    #[test]
    fn opened_workspace_projects_enable_the_composer_and_hide_init_chat() {
        for kind in ["upload", "local", "clone", "github", "chat"] {
            for with_conversation in [true, false] {
                let mut chat = ready_chat(false);
                chat.project = Some(client::ChatProject {
                    id: format!("p-{kind}"),
                    name: "petard-mem-challenge".into(),
                    kind: kind.into(),
                    mount_status: "ready".into(),
                    toolchain: String::new(),
                });
                if !with_conversation {
                    chat.messages.clear();
                }
                let painted = painted_text(&chat);
                assert!(!painted.contains("Init Chat"), "{kind}: {painted}");
                assert!(
                    painted.contains("Type / for instant commands"),
                    "{kind}: composer enabled: {painted}"
                );
                assert!(!painted.contains("Start a chat session"), "{kind}");
            }
        }

        let mut none = ready_chat(false);
        none.project = None;
        none.messages.clear();
        let painted = painted_text(&none);
        assert!(painted.contains("Init Chat"), "{painted}");
        assert!(painted.contains("Start a chat session"));

        let mut mounting = ready_chat(false);
        mounting.project.as_mut().unwrap().kind = "upload".into();
        mounting.project.as_mut().unwrap().mount_status = "pending".into();
        let painted = painted_text(&mounting);
        assert!(
            !painted.contains("Init Chat"),
            "a mounting project is never replaced by a sandbox"
        );
        assert!(painted.contains("Project mounting"), "{painted}");
    }

    fn ready_chat(busy: bool) -> ChatState {
        ChatState {
            reachable: true,
            host_status: if busy { "running" } else { "idle" }.into(),
            provider: "xai".into(),
            provider_ready: true,
            project: Some(client::ChatProject {
                id: "p1".into(),
                name: "sandbox".into(),
                kind: "chat".into(),
                mount_status: "ready".into(),
                toolchain: String::new(),
            }),
            messages: vec![
                client::ChatMessage::local("user", "why did it stop?"),
                client::ChatMessage::local("assistant", "SIGSEGV at 0x401000."),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn page_fits_every_tier_and_keeps_the_busy_editor_typeable() {
        for (w, h) in [
            (1152.0, 760.0),
            (686.0, 700.0),
            (422.0, 600.0),
            (375.0, 533.0),
            (336.0, 533.0),
        ] {
            let ctx = egui::Context::default();
            let chat = ready_chat(true);
            let mut view = ChatViewState::default();
            let mut draft = String::new();
            let size = Vec2::new(w, h);
            page_frame(&ctx, size, &chat, None, &mut view, &mut draft, true, vec![]);
            let (_, used) = page_frame(
                &ctx,
                size,
                &chat,
                None,
                &mut view,
                &mut draft,
                false,
                vec![egui::Event::Text("steer this".into())],
            );
            assert_eq!(draft, "steer this", "typing works while busy at {w}");
            assert!(
                used.right() <= w + 0.5,
                "no horizontal overflow at {w}: {used:?}"
            );
            assert!(
                used.bottom() <= h + 0.5,
                "no vertical overflow at {w}: {used:?}"
            );
        }
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        popover::key_event(key, modifiers)
    }

    #[test]
    fn shift_f5_from_the_focused_composer_opens_the_stop_popover() {
        use crate::transport::{self, BottomBarState, HostRunView, OpenOverlay, RunControlStore};
        use std::sync::atomic::AtomicBool;
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let chat = ready_chat(true);
        let run = RunSnapshot {
            epoch: "e".into(),
            turn_id: Some("t-3".into()),
            state: RunState::Running,
            live_targets: 1,
            ..Default::default()
        };
        let store = Arc::new(Mutex::new(RunControlStore {
            view: HostRunView::Live(Box::new(run.clone())),
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(Mutex::new(chat.clone()));
        let mut bar = BottomBarState::default();
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        let mut frame = |events: Vec<egui::Event>, focus: bool, bar: &mut BottomBarState| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1280.0, 800.0),
                )),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let out = ctx.run(raw, |ctx| {
                transport::handle_shortcuts(ctx, bar, &store, &dirty);
                transport::show_bottom_bar(
                    ctx,
                    &t,
                    bar,
                    &store,
                    &dirty,
                    &transport::BottomBarContext::default(),
                );
                egui::CentralPanel::default().show(ctx, |ui| {
                    let page = ChatPage {
                        chat: &chat,
                        run: Some(&run),
                        mode_enabled: true,
                        mode_tooltip: String::new(),
                        stop_enabled: true,
                        model_label: "grok-4".into(),
                        model_tooltip: String::new(),
                        target_label: None,
                        controls: composer::ComposerControls::default(),
                        mentions: Vec::new(),
                    };
                    actions = draw_agents_page(ui, &t, &page, &mut view, &mut draft, &slot, focus);
                });
                for a in &actions {
                    if *a == ChatAction::Stop {
                        transport::request_stop(ctx, bar, &store, &dirty);
                    }
                }
            });
            format!("{:?}", out.shapes)
        };
        frame(vec![], true, &mut bar);
        frame(vec![], false, &mut bar);
        assert!(ctx.memory(|m| m.has_focus(composer::draft_id())));
        frame(
            vec![key(egui::Key::F5, egui::Modifiers::SHIFT)],
            false,
            &mut bar,
        );
        let mut shapes = String::new();
        for _ in 0..3 {
            shapes = frame(vec![], false, &mut bar);
        }
        assert_eq!(bar.open_overlay, Some(OpenOverlay::StopPopover));
        assert!(shapes.contains("Stop, keep target frozen"));
        assert!(
            view.queue.paused().is_none(),
            "opening the popover does not pause the queue"
        );
    }

    #[test]
    fn ask_agent_while_busy_focuses_with_caret_at_end_and_enter_queues() {
        let ctx = egui::Context::default();
        let chat = ready_chat(true);
        let run = RunSnapshot {
            turn_id: Some("t-7".into()),
            state: RunState::Running,
            ..Default::default()
        };
        let mut view = ChatViewState::default();
        let mut draft = "my note".to_string();
        apply_ask_agent(&mut draft, "[Memory] About pid 40 0x401000\nQuestion: ");
        let size = Vec2::new(1152.0, 760.0);
        page_frame(
            &ctx,
            size,
            &chat,
            Some(&run),
            &mut view,
            &mut draft,
            true,
            vec![],
        );
        page_frame(
            &ctx,
            size,
            &chat,
            Some(&run),
            &mut view,
            &mut draft,
            false,
            vec![],
        );
        assert!(ctx.memory(|m| m.has_focus(composer::draft_id())));
        let st = egui::text_edit::TextEditState::load(&ctx, composer::draft_id()).expect("state");
        let caret = st.cursor.char_range().expect("caret").primary.index;
        assert_eq!(caret, draft.chars().count(), "caret at end of the prefill");
        page_frame(
            &ctx,
            size,
            &chat,
            Some(&run),
            &mut view,
            &mut draft,
            false,
            vec![
                egui::Event::Text("why 42?".into()),
                key(egui::Key::Enter, egui::Modifiers::NONE),
            ],
        );
        assert!(
            draft.is_empty(),
            "Enter while busy queued the prefilled prompt"
        );
        assert_eq!(view.queue.len(), 1);
    }

    #[test]
    fn slash_clear_from_the_popover_empties_the_queue_without_sending() {
        let ctx = egui::Context::default();
        let chat = ready_chat(true);
        let mut view = ChatViewState::default();
        view.queue.push("one");
        view.queue.push("two");
        let mut draft = String::new();
        let size = Vec2::new(1152.0, 760.0);
        page_frame(&ctx, size, &chat, None, &mut view, &mut draft, true, vec![]);
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![egui::Event::Text("/cle".into())],
        );
        assert!(view.composer.popover.is_open());
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(view.queue.is_empty());
        assert!(draft.is_empty(), "the command token is removed");
        assert!(view.notice.is_none());
        assert!(chat_help_text().contains("Ctrl+Enter"));
    }

    #[test]
    fn at_mention_inserts_a_live_target_reference_at_the_caret() {
        let ctx = egui::Context::default();
        let chat = ready_chat(false);
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        let size = Vec2::new(1152.0, 760.0);
        page_frame(&ctx, size, &chat, None, &mut view, &mut draft, true, vec![]);
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![egui::Event::Text("inspect @pid".into())],
        );
        assert_eq!(
            view.composer.popover.kind(),
            Some(popover::PopoverKind::Mention)
        );
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![key(egui::Key::Tab, egui::Modifiers::NONE)],
        );
        assert_eq!(draft, "inspect [target pid 40 hello] ");
        assert!(ctx.memory(|m| m.has_focus(composer::draft_id())));
        assert!(!view.composer.popover.is_open());
    }

    #[test]
    fn popover_keys_navigate_and_esc_closes_without_blurring_the_composer() {
        let ctx = egui::Context::default();
        let chat = ready_chat(false);
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        let size = Vec2::new(1152.0, 760.0);
        let focused = |ctx: &egui::Context| ctx.memory(|m| m.has_focus(composer::draft_id()));
        page_frame(&ctx, size, &chat, None, &mut view, &mut draft, true, vec![]);
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![egui::Event::Text("/".into())],
        );
        assert!(view.composer.popover.is_open());
        for (k, want) in [
            (egui::Key::ArrowDown, 1),
            (egui::Key::ArrowDown, 2),
            (egui::Key::ArrowUp, 1),
        ] {
            page_frame(
                &ctx,
                size,
                &chat,
                None,
                &mut view,
                &mut draft,
                false,
                vec![key(k, egui::Modifiers::NONE)],
            );
            assert_eq!(view.composer.popover.selected, want);
            assert!(focused(&ctx), "arrow keys must not move focus");
        }
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(!view.composer.popover.is_open());
        assert!(focused(&ctx), "Esc closes the popover first");
        assert_eq!(draft, "/");

        view.composer.context_menu_open = true;
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![],
        );
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(!view.composer.context_menu_open);
        assert!(focused(&ctx), "Esc closes the context window menu first");

        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        page_frame(
            &ctx,
            size,
            &chat,
            None,
            &mut view,
            &mut draft,
            false,
            vec![],
        );
        assert!(!focused(&ctx), "a later Esc leaves the composer");
    }

    #[test]
    fn empty_transcript_shows_the_welcome_view() {
        let mut greeting = client::ChatMessage::local(
            "system",
            "Project sandbox (proj-2) ready at /workspace/projects/proj-2. Send a message to run a model provider tool loop.",
        );
        greeting.status = Some("system".into());
        welcome_painted_for(Vec::new());
        welcome_painted_for(vec![greeting.clone()]);
        let mut chat = ready_chat(false);
        chat.messages = vec![greeting];
        assert!(!chat.has_conversation(), "the host greeting alone is empty");
        chat.messages
            .push(client::ChatMessage::local("user", "hello"));
        assert!(chat.has_conversation());
    }

    fn welcome_painted_for(messages: Vec<client::ChatMessage>) {
        let ctx = egui::Context::default();
        let mut chat = ready_chat(false);
        chat.messages = messages;
        let t = Tokens::default();
        let slot = Arc::new(Mutex::new(chat.clone()));
        let mut view = ChatViewState::default();
        let mut draft = String::new();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1152.0, 760.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let page = ChatPage {
                        chat: &chat,
                        run: None,
                        mode_enabled: true,
                        mode_tooltip: String::new(),
                        stop_enabled: true,
                        model_label: "grok-4".into(),
                        model_tooltip: String::new(),
                        target_label: None,
                        controls: composer::ComposerControls::default(),
                        mentions: Vec::new(),
                    };
                    draw_agents_page(ui, &t, &page, &mut view, &mut draft, &slot, false);
                });
            },
        );
        let painted = format!("{:?}", out.shapes);
        assert!(painted.contains("Map & Audit Memory"));
        assert!(painted.contains("grok-4"));
        assert!(!painted.contains("No target attached yet"));
        assert!(!painted.contains("Ready. No target"));
        assert!(!painted.contains("ready at /workspace"));
    }

    #[test]
    fn composer_footer_has_no_target_status_at_686_and_375() {
        for size in [Vec2::new(686.0, 700.0), Vec2::new(375.0, 533.0)] {
            let ctx = egui::Context::default();
            let mut chat = ready_chat(false);
            chat.messages.clear();
            let slot = Arc::new(Mutex::new(chat.clone()));
            let mut view = ChatViewState::default();
            let mut draft = String::new();
            let t = Tokens::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let page = ChatPage {
                            chat: &chat,
                            run: None,
                            mode_enabled: true,
                            mode_tooltip: String::new(),
                            stop_enabled: true,
                            model_label: "grok-4".into(),
                            model_tooltip: String::new(),
                            target_label: Some("pid 40 hello".into()),
                            controls: composer::ComposerControls::default(),
                            mentions: Vec::new(),
                        };
                        draw_agents_page(ui, &t, &page, &mut view, &mut draft, &slot, false);
                    });
                },
            );
            let painted = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(painted.contains("grok-4"), "{size:?}: {painted}");
            assert!(!painted.contains("No target attached yet"), "{size:?}");
            assert!(!painted.contains("Ready. No target"), "{size:?}");
            assert!(painted.contains("Map & Audit Memory"), "{size:?}");
        }
    }

    #[test]
    fn saved_project_ready_line_is_never_painted() {
        let mut greeting = client::ChatMessage::local(
            "system",
            "Project sandbox (proj-2) ready at /workspace/projects/proj-2. Send a message to run a model provider tool loop.",
        );
        greeting.status = Some("system".into());
        let t = Tokens::default();
        for size in [Vec2::new(1152.0, 760.0), Vec2::new(336.0, 533.0)] {
            let mut chat = ready_chat(false);
            chat.messages.insert(0, greeting.clone());
            let ctx = egui::Context::default();
            let slot = Arc::new(Mutex::new(chat.clone()));
            let mut view = ChatViewState::default();
            let mut draft = String::new();
            let mut painted = String::new();
            for _ in 0..2 {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let page = ChatPage {
                                chat: &chat,
                                run: None,
                                mode_enabled: true,
                                mode_tooltip: String::new(),
                                stop_enabled: true,
                                model_label: "grok-4".into(),
                                model_tooltip: String::new(),
                                target_label: None,
                                controls: composer::ComposerControls::default(),
                                mentions: Vec::new(),
                            };
                            draw_agents_page(ui, &t, &page, &mut view, &mut draft, &slot, false);
                        });
                    },
                );
                painted = out
                    .shapes
                    .iter()
                    .filter_map(|c| match &c.shape {
                        egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            assert!(painted.contains("why did it stop?"), "{size:?}: {painted}");
            assert!(!painted.contains("ready at /workspace"), "{size:?}");
        }
    }

    #[test]
    fn page_paints_one_borderless_island_and_no_divider_lines() {
        let t = Tokens::default();
        let cases = [
            (Vec2::new(1152.0, 760.0), ready_chat(false), false),
            (Vec2::new(1152.0, 760.0), ready_chat(true), true),
            (Vec2::new(686.0, 700.0), ready_chat(true), false),
            (Vec2::new(375.0, 533.0), ready_chat(false), true),
        ];
        for (size, chat, focus) in cases {
            let ctx = egui::Context::default();
            let slot = Arc::new(Mutex::new(chat.clone()));
            let mut view = ChatViewState {
                notice: Some("Conversation copied as Markdown.".into()),
                ..Default::default()
            };
            let mut draft = String::new();
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| {
                                let page = ChatPage {
                                    chat: &chat,
                                    run: None,
                                    mode_enabled: true,
                                    mode_tooltip: String::new(),
                                    stop_enabled: true,
                                    model_label: "grok-4".into(),
                                    model_tooltip: String::new(),
                                    target_label: Some("pid 40 hello".into()),
                                    controls: composer::ComposerControls::default(),
                                    mentions: Vec::new(),
                                };
                                draw_agents_page(
                                    ui, &t, &page, &mut view, &mut draft, &slot, focus,
                                );
                            });
                    },
                ));
            }
            let shapes: Vec<egui::Shape> =
                out.unwrap().shapes.into_iter().map(|c| c.shape).collect();

            let islands: Vec<egui::Rect> = shapes
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Rect(r)
                        if r.fill == palette::WELL_BG
                            && r.rect.height() > 100.0
                            && r.corner_radius == palette::R_ISLAND =>
                    {
                        Some(r.rect)
                    }
                    _ => None,
                })
                .collect();
            assert!(
                !shapes.iter().any(|s| matches!(
                    s,
                    egui::Shape::Rect(r)
                        if r.rect.height() > 100.0
                            && r.corner_radius == palette::R_ISLAND
                            && r.stroke.width > 0.0
                )),
                "{size:?}: workspace island is borderless"
            );
            assert!(
                !shapes.iter().any(|s| match s {
                    egui::Shape::Mesh(m) =>
                        !m.vertices.is_empty()
                            && m.vertices.iter().all(|v| v.color == palette::SHELL_BG),
                    _ => false,
                }),
                "{size:?}: no opaque corner masks painted over the page backdrop"
            );
            let pad = layout::PAGE_PAD;
            let expected_well = egui::Rect::from_min_max(
                egui::Pos2::new(pad, pad),
                egui::Pos2::new(size.x - pad, size.y - pad),
            );
            assert_eq!(
                palette::R_ISLAND,
                egui::CornerRadius::same(crate::shell::ISLAND_RADIUS),
                "the chat island shares the other islands' corners"
            );
            assert_eq!(
                islands,
                vec![expected_well],
                "{size:?}: workspace island must have symmetric R_ISLAND corners on all four sides (no nw: 0 hack)"
            );
            if !focus {
                assert!(
                    !shapes.iter().any(|s| matches!(
                        s,
                        egui::Shape::Rect(r)
                            if r.corner_radius == egui::CornerRadius::same(12)
                                && r.stroke.color == t.border
                                && r.stroke.width > 0.0
                    )),
                    "idle composer box has no border"
                );
            }

            // No full-width hairline divider anywhere on the page.
            for s in &shapes {
                if let egui::Shape::LineSegment { points, .. } = s {
                    let horizontal = (points[0].y - points[1].y).abs() < 0.5;
                    let span = (points[0].x - points[1].x).abs();
                    assert!(
                        !(horizontal && span > size.x * 0.5),
                        "divider line painted at y={}",
                        points[0].y
                    );
                }
            }
        }
    }

    #[test]
    fn only_a_sent_stop_pauses_the_queue() {
        let run_busy = RunSnapshot {
            turn_id: Some("t-9".into()),
            state: RunState::Running,
            ..Default::default()
        };
        let run_idle = RunSnapshot::default();
        let size = Vec2::new(1152.0, 760.0);
        for confirmed in [false, true] {
            let ctx = egui::Context::default();
            let busy = ready_chat(true);
            let mut idle = ready_chat(false);
            // The host message still reads `final`: the sent Stop alone must pause.
            let mut done = client::ChatMessage::local("assistant", "done");
            done.status = Some("final".into());
            idle.messages.push(done);
            // Not ready, so a clean edge does not actually send in the test.
            idle.reachable = false;
            let mut view = ChatViewState::default();
            view.queue.push("next");
            let mut draft = String::new();
            page_frame(
                &ctx,
                size,
                &busy,
                Some(&run_busy),
                &mut view,
                &mut draft,
                false,
                vec![],
            );
            // The Stop popover opened (and was cancelled, or confirmed) while the turn ran.
            if confirmed {
                crate::transport::note_stop_dispatched(&ctx);
            }
            page_frame(
                &ctx,
                size,
                &busy,
                Some(&run_busy),
                &mut view,
                &mut draft,
                false,
                vec![],
            );
            assert!(view.queue.paused().is_none(), "nothing pauses mid-turn");
            page_frame(
                &ctx,
                size,
                &idle,
                Some(&run_idle),
                &mut view,
                &mut draft,
                false,
                vec![],
            );
            if confirmed {
                assert_eq!(view.queue.paused(), Some(queue::PauseCause::Stopped));
            } else {
                assert!(
                    view.queue.paused().is_none(),
                    "Cancel leaves the queue running"
                );
            }
        }
    }

    #[test]
    fn flat_obsidian_chat_renders_no_unrendered_unicode_icon_glyphs() {
        let mut chat = ready_chat(false);
        chat.messages[0].reply_to = Some(client::ChatReplyQuote {
            author: "Petard".into(),
            snippet: "Earlier explanation".into(),
            msg_id: None,
        });
        chat.messages[0].selection = Some(client::ChatSelectionAttachment {
            path: "crates/ui/src/chat/composer.rs".into(),
            start_line: 10,
            end_line: 14,
            code: "let x = 1;".into(),
        });
        chat.messages[1].text =
            "#### Editorial Heading\nUpdated **`foo`** in `crates/ui/src/chat/stream.rs:42`.\n\n- Bullet one\n- Bullet two"
                .into();
        chat.messages[1].rounds = Some(2);
        chat.messages[1].duration_ms = Some(12_400);
        chat.messages[1].usage = Some(client::TokenUsage {
            prompt_tokens: 18_000,
            completion_tokens: 1_240,
            total_tokens: 19_240,
            cached_tokens: None,
        });
        chat.messages[1].thinking = vec![client::ThinkingSegment {
            round: 1,
            text: "Checking layout".into(),
            duration_ms: Some(2_100),
        }];
        chat.messages[1].tool_steps = vec![
            client::ChatToolStep {
                id: Some("c1".into()),
                name: "workspace_read".into(),
                status: Some("ok".into()),
                duration_ms: Some(12),
                args_preview: Some(
                    r#"{"path":"crates/ui/src/chat/mod.rs","start_line":1,"max_lines":100}"#.into(),
                ),
                ..Default::default()
            },
            client::ChatToolStep {
                id: Some("c2".into()),
                name: "exec_build".into(),
                status: Some("ok".into()),
                duration_ms: Some(1_400),
                args_preview: Some(r#"{"package":"petard-ui"}"#.into()),
                ..Default::default()
            },
        ];

        let painted = painted_text(&chat);
        for forbidden in ['↩', '↳', '⌖', '⚡', '⌃', '⏎', '✕', '▶', '▼', '▲', '↓']
        {
            assert!(
                !painted.contains(forbidden),
                "unrendered Unicode glyph U+{:04X} ({forbidden}) found in painted text:\n{painted}",
                forbidden as u32
            );
        }
        assert!(painted.contains("19.2k tok"), "{painted}");
        assert!(painted.contains("12.4s"), "{painted}");
        assert!(painted.contains("Thought 2.1s"), "{painted}");
    }

    #[test]
    fn composer_chrome_height_has_no_double_counting_and_helpers_format_cleanly() {
        let mut st = composer::ComposerState::default();
        assert_eq!(composer::extra_chrome_height(&st), 0.0);
        st.reply_to = Some(client::ChatReplyQuote {
            author: "You".into(),
            snippet: "quoted".into(),
            msg_id: None,
        });
        assert!(composer::extra_chrome_height(&st) > 28.0);

        assert_eq!(
            stream::markdown::plain_snippet(
                "#### Heading\nFixed **`foo`** in `crates/ui/src/a.rs:12`."
            ),
            "Fixed foo in crates/ui/src/a.rs:12."
        );
        let step = client::ChatToolStep {
            name: "workspace_read".into(),
            args_preview: Some(
                r#"{"path":"crates/ui/src/shell.rs","start_line":1,"max_lines":240}"#.into(),
            ),
            ..Default::default()
        };
        assert_eq!(
            timeline::step_display_arg(&step).as_deref(),
            Some("crates/ui/src/shell.rs :1–240")
        );
    }

    #[test]
    fn composer_and_stream_share_exact_horizontal_edges_across_widths() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut chat = ready_chat(false);
        chat.messages = vec![
            client::ChatMessage {
                id: 1,
                role: "user".into(),
                text: "Check horizontal alignment across widths.".into(),
                ..Default::default()
            },
            client::ChatMessage {
                id: 2,
                role: "assistant".into(),
                text: "Verified aligned column geometry between stream and composer.".into(),
                tool_steps: vec![client::ChatToolStep {
                    name: "workspace_read".into(),
                    args_preview: Some(r#"{"path":"crates/ui/src/chat/layout.rs"}"#.into()),
                    status: Some("ok".into()),
                    duration_ms: Some(12),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];

        for width in [1280.0_f32, 900.0, 780.0, 580.0] {
            let mut view = ChatViewState::default();
            let mut draft = String::new();
            let size = Vec2::new(width, 760.0);
            let slot = Arc::new(Mutex::new(chat.clone()));
            let mut out = egui::FullOutput::default();
            for _ in 0..2 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                };
                out = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let page = ChatPage {
                                chat: &chat,
                                run: None,
                                target_label: None,
                                model_label: "grok-4".into(),
                                model_tooltip: String::new(),
                                mode_enabled: false,
                                mode_tooltip: String::new(),
                                stop_enabled: false,
                                controls: composer::ComposerControls::default(),
                                mentions: vec![],
                            };
                            draw_agents_page(ui, &t, &page, &mut view, &mut draft, &slot, false);
                        });
                });
            }
            let mut surface1_rects: Vec<egui::Rect> = Vec::new();
            for cs in &out.shapes {
                if let egui::Shape::Rect(r) = &cs.shape {
                    if r.fill == palette::SURFACE_1 && r.rect.width() > 200.0 {
                        surface1_rects.push(r.rect);
                    }
                }
            }
            let stream_card = surface1_rects
                .iter()
                .find(|r| r.center().y < 520.0)
                .unwrap_or_else(|| {
                    panic!("w={width}: expected stream tool-group card: {surface1_rects:?}")
                });
            let composer_box = surface1_rects
                .iter()
                .find(|r| r.center().y > 540.0)
                .unwrap_or_else(|| panic!("w={width}: expected composer box: {surface1_rects:?}"));
            assert!(
                (stream_card.left() - composer_box.left()).abs() < 1.5,
                "w={width}: stream left {} != composer left {}",
                stream_card.left(),
                composer_box.left()
            );
            assert!(
                (stream_card.right() - composer_box.right()).abs() < 1.5,
                "w={width}: stream right {} != composer right {}",
                stream_card.right(),
                composer_box.right()
            );
        }
    }
}
