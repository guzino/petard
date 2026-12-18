// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The seam the e2e target (`crates/ui/tests/e2e`, #980) drives the real app through.
//!
//! [`E2eApp`] is `PetardApp` built the way `main` builds it, except that nothing machine-local
//! is read or written: settings stay in memory, recents are not loaded or saved, and model
//! keys never touch the OS secret store. The surface URL goes into those in-memory settings,
//! the same place Settings > Connection writes it, so the app talks to the scenario's
//! in-process fake host and never to a real one. The read-only accessors report app state that
//! AccessKit does not carry; scenarios act only through input, never through these.
//!
//! Not part of the app's API: hidden from docs and used only by the test target.

use crate::app_state::LaunchIntent;
use crate::endpoints::{self, Endpoints};
use crate::settings::SettingsStore;
use crate::{readiness, Boot, PetardApp};
use eframe::egui;
use std::sync::Mutex;

/// Surfaces the scenario's own fake hosts are listening on, as `http://127.0.0.1:<port>`.
static FAKE_HOSTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The ports of a real stack (`petard-control`, `petard-host`); never an e2e surface.
const REAL_STACK_PORTS: [u16; 2] = [7410, 7420];

/// Records `surface` as a fake host this test process started, so [`E2eApp::new`] accepts
/// it. The fake host calls this with the address it bound.
pub fn register_fake_host(surface: &str) {
    if let Ok(mut hosts) = FAKE_HOSTS.lock() {
        let s = surface.trim_end_matches('/').to_string();
        if !hosts.contains(&s) {
            hosts.push(s);
        }
    }
}

/// Where the app's pollers are pointed once a scenario's app or host is gone: a surface the
/// test target holds for the life of the process, so they never reach a released port.
static PARKING: Mutex<Option<String>> = Mutex::new(None);

/// Sets the process-lifetime parking surface (see [`PARKING`]); the test target calls this
/// with a port it holds until the process exits.
pub fn set_parking_surface(surface: &str) {
    if let Ok(mut p) = PARKING.lock() {
        *p = Some(surface.trim_end_matches('/').to_string());
    }
}

/// Points the process-wide endpoints at the parking surface, if one is set, then waits for
/// every request that read the old endpoints to end. The app's background pollers outlive
/// the harness and read the endpoints on every request; one that read them just before the
/// switch (a status poll's second request, say) would otherwise still connect to the old
/// port after the caller released it.
fn park_endpoints() {
    let parking = PARKING.lock().ok().and_then(|p| p.clone());
    if let Some(parking) = parking {
        endpoints::configure(Endpoints::new(&parking, None));
        if !endpoints::wait_for_earlier_requests(PARK_WAIT) {
            eprintln!("[e2e] requests on the old surface still running after {PARK_WAIT:?}");
        }
    }
}

/// Longest a park waits for the requests already running: longer than any poller's request
/// timeout against a host that answers or closes at once.
const PARK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Forgets `surface`: the fake host behind it is going away, and its port may then belong to
/// anything. If the endpoints still point at it, they move to the parking surface first. The
/// fake host calls this when it is dropped, before it stops answering on the port.
pub fn unregister_fake_host(surface: &str) {
    let s = surface.trim_end_matches('/');
    if let Ok(mut hosts) = FAKE_HOSTS.lock() {
        hosts.retain(|h| h != s);
    }
    if endpoints::current().surface_base() == s {
        park_endpoints();
    }
}

/// Why `surface` may not be an e2e surface, or `Ok` for a registered fake host on a
/// loopback IP literal away from the real stack's ports.
fn check_surface(surface: &str, fake_hosts: &[String]) -> Result<(), String> {
    let wanted = Endpoints::new(surface, None);
    let base = surface.trim_end_matches('/');
    if wanted.surface_base() != base {
        return Err(format!("{surface:?} is not a valid surface URL"));
    }
    let authority = wanted.surface_authority();
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| format!("{surface:?} has no port"))?;
    let port: u16 = port
        .parse()
        .map_err(|_| format!("{surface:?} has no numeric port"))?;
    if REAL_STACK_PORTS.contains(&port) {
        return Err(format!("{surface:?} is a real Petard stack port"));
    }
    if !matches!(host, "127.0.0.1" | "[::1]") {
        return Err(format!("{surface:?} is not a loopback IP literal"));
    }
    if !fake_hosts.iter().any(|h| h == base) {
        return Err(format!("{surface:?} is not a fake host this test started"));
    }
    Ok(())
}

/// Process-wide isolation every scenario gets: the GitHub CLI calls go to a program that does
/// not exist, so the GitHub sheet sees "gh not installed" instead of the developer's own `gh`
/// login, repositories and token.
fn isolate_process() {
    let missing = std::env::temp_dir().join(format!("petard-e2e-no-gh-{}", std::process::id()));
    crate::github::set_gh_program(Some(missing.into_os_string()));
}

/// Gives the app an in-memory signing key (#986), so a scenario can check that what it sends
/// to a human-only route is signed. Returns the public key, the same on every call.
pub fn install_signing_key() -> String {
    crate::human_key::init_ephemeral();
    crate::human_key::public_key().expect("a signing key is loaded")
}

/// Checks a request the fake host recorded the way petard-control does: signed by
/// `public_key` over `method`, `target` and exactly `body`. `header` looks up a header by
/// lowercase name.
pub fn verify_signed(
    public_key: &str,
    method: &str,
    target: &str,
    body: &[u8],
    header: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    crate::human_sig::Verifier::new(Some(public_key))
        .verify(
            method,
            &[target.to_string()],
            body,
            header,
            crate::human_sig::now_secs(),
        )
        .map_err(|r| format!("{} {}: {}", r.status, r.error, r.detail))
}

/// Loads or creates the app's signing key in `dir` (a temporary folder of the test) and
/// returns its public key, for the stack's `PETARD_HUMAN_PUBKEY`. The key is process-wide
/// and set once: a second call with another folder changes nothing and returns the first
/// key's public half. Never point `dir` at the user's config folder.
pub fn stack_signing_key(dir: &std::path::Path) -> Result<String, String> {
    crate::human_key::init(Some(dir));
    crate::human_key::status().public_key
}

/// Moves the app's pollers off `surface` (to the parking surface) when they point at it:
/// the stack behind it is about to go away. Same as [`unregister_fake_host`] for a stack,
/// which was never registered.
pub fn release_surface(surface: &str) {
    unregister_fake_host(surface);
}

/// The app under test.
pub struct E2eApp {
    app: PetardApp,
}

impl E2eApp {
    /// The app talking to `surface` (`http://127.0.0.1:<port>`), with no direct-host fallback.
    ///
    /// # Panics
    /// Unless `surface` is a fake host registered with [`register_fake_host`], on a loopback
    /// IP literal and off the real stack's ports 7410 and 7420: an invalid URL would fall back
    /// to `127.0.0.1:7410`, which may be a real, running stack.
    pub fn new(cc: &eframe::CreationContext<'_>, surface: &str) -> Self {
        let fake_hosts = FAKE_HOSTS.lock().map(|h| h.clone()).unwrap_or_default();
        if let Err(why) = check_surface(surface, &fake_hosts) {
            panic!("refusing e2e surface: {why}");
        }
        Self::build(cc, surface)
    }

    /// The app talking to a real stack the test started (`e2e_stack`, Layer 2): a sandbox
    /// container whose surface is mapped to `surface` (`http://127.0.0.1:<port>`). Only that
    /// one address is accepted, on a loopback IP literal and never on 7410 or 7420, so a
    /// scenario can never reach the developer's own stack. Human-only actions are signed with
    /// the key [`stack_signing_key`] set up, whose public key the container was given.
    ///
    /// # Panics
    /// As [`E2eApp::new`], for any other surface.
    pub fn for_stack(cc: &eframe::CreationContext<'_>, surface: &str) -> Self {
        let only = [surface.trim_end_matches('/').to_string()];
        if let Err(why) = check_surface(surface, &only) {
            panic!("refusing e2e stack surface: {why}");
        }
        Self::build(cc, surface)
    }

    fn build(cc: &eframe::CreationContext<'_>, surface: &str) -> Self {
        isolate_process();
        let wanted = Endpoints::new(surface, None);
        let (mut settings, notice) = SettingsStore::open(None);
        settings.update(|s| {
            s.connection.surface_url = surface.to_string();
            s.connection.direct_host_fallback = false;
        });
        // The pollers start inside `PetardApp::new`, before it applies the settings: point
        // them at the fake host first so not even their first request goes elsewhere.
        endpoints::configure(wanted);
        let boot = Boot {
            recents_path: None,
            key_store: None,
            // Pinned, so Open Project reads the same on every machine and in snapshots.
            workspace_root: None,
        };
        Self {
            app: PetardApp::with_boot(cc, settings, notice, LaunchIntent::default(), boot),
        }
    }

    /// The Entry (start) screen is showing.
    pub fn on_entry_screen(&self) -> bool {
        matches!(self.app.state.screen, crate::app_state::Screen::Entry)
    }

    /// A project workspace is showing.
    pub fn in_workspace(&self) -> bool {
        self.app.state.is_workspace()
    }

    /// The sandbox status line, as the titlebar and Entry show it.
    pub fn readiness(&self) -> String {
        readiness::classify(&self.app.snapshot(), &self.app.ir_snapshot()).full
    }

    /// Ids of the `+ Agent` tabs, in order.
    pub fn extra_agent_tabs(&self) -> Vec<String> {
        self.app
            .workspace
            .as_ref()
            .map(|ws| {
                ws.chat_view
                    .extra_tabs
                    .iter()
                    .map(|t| t.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The selected agent tab's id (`primary` or an extra tab).
    pub fn active_agent_tab(&self) -> Option<String> {
        self.app
            .workspace
            .as_ref()
            .map(|ws| ws.chat_view.active_tab_id.clone())
    }

    /// The review projection the feed holds: (revision, changed lines in it).
    pub fn review_loaded(&self) -> Option<(u32, usize)> {
        let feed = self.app.review_feed.lock().ok()?;
        let p = feed.projection.as_ref()?;
        let lines = p
            .files
            .iter()
            .flat_map(|f| f.hunks.iter())
            .map(|h| h.lines.len())
            .sum();
        Some((p.revision, lines))
    }

    /// The checked change ids in the Review pane (#986), sorted.
    pub fn review_selection(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.app.review_view.selection.ids.iter().cloned().collect();
        ids.sort();
        ids
    }

    /// Why the last discard was refused or not sent, as the Review pane shows it (#986).
    pub fn review_discard_error(&self) -> Option<String> {
        self.app.review_view.discard_error.clone()
    }

    /// A Review action is in flight (#986).
    pub fn review_busy(&self) -> bool {
        self.app.review_view.action_in_flight
    }

    /// The Review side dock is open (not collapsed to its rail).
    pub fn review_open(&self) -> bool {
        self.app.review_view.dock.is_open()
    }

    /// The diff shows old and new side by side (else unified).
    pub fn review_split(&self) -> bool {
        self.app.review_view.resolved_split
    }

    /// The part of the diff in view, as fractions of its height: `(top, bottom)`.
    pub fn review_viewport(&self) -> (f32, f32) {
        self.app.review_view.cache.last_viewport_frac
    }

    /// How far the split diff's code columns are scrolled sideways, in points.
    pub fn review_h_scroll(&self) -> f32 {
        self.app.review_view.cache.split_h_scroll
    }

    /// How far the unified diff's code column is scrolled sideways, in points.
    pub fn review_unified_h_scroll(&self) -> f32 {
        self.app.review_view.cache.unified_h_scroll
    }

    /// Long lines wrap in the unified diff (else they scroll sideways).
    pub fn review_wrap(&self) -> bool {
        self.app.review_view.wrap_lines
    }

    /// The last code column the diff drew its text in (its clip rect), and the measured
    /// width of its widest line.
    pub fn review_code_column(&self) -> (Option<egui::Rect>, f32) {
        let cache = &self.app.review_view.cache;
        (cache.code_clip, cache.max_code_px)
    }

    /// The review feed's error, as the banner shows it.
    pub fn review_feed_error(&self) -> Option<String> {
        let feed = self.app.review_feed.lock().ok()?;
        feed.error_to_show().map(str::to_string)
    }

    /// Opens the report's rationale and resolution sections.
    pub fn review_open_report(&mut self) {
        self.app.review_view.rationale_open = true;
        self.app.review_view.resolution_open = true;
    }

    /// The IR canvas: its rect, each card's on-screen rect by id (cards off the canvas
    /// included), and the focus card's id. `None` until the canvas has drawn a graph.
    #[allow(clippy::type_complexity)]
    pub fn ir_canvas(&self) -> Option<(egui::Rect, Vec<(String, egui::Rect)>, Option<String>)> {
        let ws = self.app.workspace.as_ref()?;
        crate::ir_graph::canvas_snapshot(&ws.ir_view)
    }
}

impl Drop for E2eApp {
    /// The pollers keep running after the app is dropped: send them to the parking surface
    /// before the scenario releases its host's port.
    fn drop(&mut self) {
        park_endpoints();
    }
}

impl eframe::App for E2eApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.app.raw_input_hook(ctx, raw_input);
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.app.update(ctx, frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_registered_loopback_fake_host_off_the_stack_ports_is_accepted() {
        let fakes = vec![
            "http://127.0.0.1:51234".to_string(),
            "http://[::1]:51235".to_string(),
        ];
        assert!(check_surface("http://127.0.0.1:51234", &fakes).is_ok());
        assert!(check_surface("http://127.0.0.1:51234/", &fakes).is_ok());
        assert!(check_surface("http://[::1]:51235", &fakes).is_ok());
        for refused in [
            "http://127.0.0.1:7410",
            "http://127.0.0.1:7420",
            "http://localhost:7410",
            "http://localhost:7420",
            "http://[::1]:7410",
            "http://[::1]:7420",
            "http://localhost:51234",
            "http://127.0.0.1:51299",
            "http://10.0.0.5:51234",
            "http://example.com:51234",
            "not a url",
            "",
        ] {
            assert!(
                check_surface(refused, &fakes).is_err(),
                "{refused} accepted"
            );
        }
        // The real stack's ports stay refused even if someone registers them.
        let bad = vec!["http://127.0.0.1:7410".to_string()];
        assert!(check_surface("http://127.0.0.1:7410", &bad).is_err());
    }

    /// A stack surface is accepted only as itself: on loopback, off 7410 and 7420.
    #[test]
    fn a_stack_surface_is_checked_as_the_only_registered_one() {
        let only = |s: &str| vec![s.trim_end_matches('/').to_string()];
        assert!(check_surface("http://127.0.0.1:51300", &only("http://127.0.0.1:51300")).is_ok());
        for refused in [
            "http://127.0.0.1:7410",
            "http://127.0.0.1:7420",
            "http://localhost:51300",
            "http://10.0.0.5:51300",
        ] {
            assert!(check_surface(refused, &only(refused)).is_err(), "{refused}");
        }
    }

    #[test]
    fn scenarios_never_run_the_real_gh() {
        isolate_process();
        assert_eq!(
            crate::github::check_gh_auth_status(),
            crate::github::GhAuthStatus::GhNotInstalled
        );
        crate::github::set_gh_program(None);
    }
}
