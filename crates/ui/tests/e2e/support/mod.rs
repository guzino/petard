// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Shared harness for the e2e scenarios: window sizes, the app under test, frame stepping,
//! and snapshots that skip loudly when there is no wgpu adapter.

pub mod fake_host;
pub mod fixtures;

use egui_kittest::kittest::Queryable;
use egui_kittest::{Harness, SnapshotError, SnapshotOptions};
use petard_ui::e2e_support::E2eApp;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// A window size in physical pixels and its scale; egui works in points (`px / scale`).
#[derive(Debug, Clone, Copy)]
pub struct WindowSize {
    pub width_px: f32,
    pub height_px: f32,
    pub scale: f32,
}

impl WindowSize {
    pub const fn new(width_px: f32, height_px: f32, scale: f32) -> Self {
        Self {
            width_px,
            height_px,
            scale,
        }
    }

    pub fn points(self) -> egui::Vec2 {
        egui::vec2(self.width_px / self.scale, self.height_px / self.scale)
    }

    /// `1024x640`, `2560x1440-2x`: used in snapshot names and messages.
    pub fn tag(self) -> String {
        if self.scale == 1.0 {
            format!("{}x{}", self.width_px, self.height_px)
        } else {
            format!("{}x{}-{}x", self.width_px, self.height_px, self.scale)
        }
    }
}

/// The three sizes every scenario runs at (#980).
pub const SMALL: WindowSize = WindowSize::new(1024.0, 640.0, 1.0);
pub const MEDIUM: WindowSize = WindowSize::new(1440.0, 900.0, 1.0);
pub const LARGE_HIDPI: WindowSize = WindowSize::new(2560.0, 1440.0, 2.0);

/// The app's endpoints and some of its stores are process-wide, so scenarios run one at a
/// time. A failed scenario poisons nothing: the guard is taken back from the poison.
pub fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Builds the real app at `size`, talking to `surface`. With a wgpu adapter the harness
/// renders through it (so the app sees a render state, as in production) and can snapshot.
pub fn app_at(size: WindowSize, surface: &str) -> Harness<'static, E2eApp> {
    let mut builder = Harness::builder()
        .with_size(size.points())
        .with_pixels_per_point(size.scale)
        .with_step_dt(1.0 / 30.0);
    if adapter().is_some() {
        builder = builder.renderer(egui_kittest::wgpu::WgpuTestRenderer::new());
    }
    fake_host::park_pollers();
    let surface = surface.to_string();
    builder.build_eframe(move |cc| E2eApp::new(cc, &surface))
}

/// Steps frames, in real time so the app's pollers run, until `done` holds or `timeout`.
pub fn step_until(
    h: &mut Harness<'_, E2eApp>,
    timeout: Duration,
    what: &str,
    done: impl Fn(&Harness<'_, E2eApp>) -> bool,
) {
    let start = Instant::now();
    loop {
        h.step();
        if done(h) {
            return;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out after {timeout:?} waiting for: {what}"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Steps `n` frames with no input, letting animations settle.
pub fn settle(h: &mut Harness<'_, E2eApp>, n: usize) {
    for _ in 0..n {
        h.step();
    }
}

/// The visible name of an AccessKit node: its label, else its value (egui puts a plain
/// label's text in `value`).
pub fn name(n: &egui_kittest::kittest::Node<'_>) -> String {
    n.label().or(n.value()).unwrap_or_default().to_string()
}

/// Every named AccessKit node as `Role:name`, for failure messages.
pub fn labels(h: &Harness<'_, E2eApp>) -> Vec<String> {
    h.query_all_by(|_| true)
        .filter(|n| format!("{:?}", n.role()) != "TextRun")
        .map(|n| format!("{:?}:{}", n.role(), name(&n)))
        .filter(|s| !s.ends_with(':'))
        .collect()
}

/// Bounds (points) of the first node named exactly `label`, if it is in the tree.
pub fn bounds_of(h: &Harness<'_, E2eApp>, label: &str) -> Option<egui::Rect> {
    let label = label.to_string();
    h.query_all_by(move |n| name(n) == label && format!("{:?}", n.role()) != "TextRun")
        .find_map(|n| n.raw_bounds())
        .map(rect)
}

/// Bounds (points) of the button named exactly `label`, if it is in the tree.
pub fn button_bounds(h: &Harness<'_, E2eApp>, label: &str) -> Option<egui::Rect> {
    let label = label.to_string();
    h.query_all_by(move |n| name(n) == label && format!("{:?}", n.role()) == "Button")
        .find_map(|n| n.raw_bounds())
        .map(rect)
}

pub fn rect(r: egui::accesskit::Rect) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(r.x0 as f32, r.y0 as f32),
        egui::pos2(r.x1 as f32, r.y1 as f32),
    )
}

/// Moves the pointer to `at` and turns the wheel by `delta` points (Shift held when
/// `shift`), then steps a few frames so egui's smoothed scrolling lands.
pub fn wheel(h: &mut Harness<'_, E2eApp>, at: egui::Pos2, delta: egui::Vec2, shift: bool) {
    let modifiers = if shift {
        egui::Modifiers::SHIFT
    } else {
        egui::Modifiers::NONE
    };
    let input = h.input_mut();
    input.modifiers = modifiers;
    input.events.push(egui::Event::PointerMoved(at));
    input.events.push(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta,
        modifiers,
    });
    h.step();
    h.input_mut().modifiers = modifiers;
    settle(h, 8);
    h.input_mut().modifiers = egui::Modifiers::NONE;
}

/// Moves the pointer to `at`, clicks the secondary (right) button there, and lets a few
/// frames run, so a context menu opened by the click is laid out.
pub fn right_click(h: &mut Harness<'_, E2eApp>, at: egui::Pos2) {
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Secondary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    h.input_mut().events.push(egui::Event::PointerMoved(at));
    h.step();
    h.input_mut().events.push(button(true));
    h.step();
    h.input_mut().events.push(button(false));
    h.step();
    settle(h, 6);
}

/// Moves the pointer to `at`, presses and releases `key`, and lets a few frames run.
pub fn key_at(h: &mut Harness<'_, E2eApp>, at: egui::Pos2, key: egui::Key) {
    h.input_mut().events.push(egui::Event::PointerMoved(at));
    h.step();
    h.press_key(key);
    settle(h, 4);
}

/// Painted text shapes whose text contains `needle`: `(text, text rect, clip rect)`, in
/// points, from the last frame.
pub fn painted(h: &Harness<'_, E2eApp>, needle: &str) -> Vec<(String, egui::Rect, egui::Rect)> {
    fn walk(
        shape: &egui::epaint::Shape,
        clip: egui::Rect,
        needle: &str,
        out: &mut Vec<(String, egui::Rect, egui::Rect)>,
    ) {
        match shape {
            egui::epaint::Shape::Text(ts) if ts.galley.text().contains(needle) => out.push((
                ts.galley.text().to_string(),
                ts.galley.rect.translate(ts.pos.to_vec2()),
                clip,
            )),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, needle, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for c in &h.output().shapes {
        walk(&c.shape, c.clip_rect, needle, &mut out);
    }
    out
}

/// `needle` is painted whole (not cut by its clip) inside `area`.
pub fn painted_whole_in(h: &Harness<'_, E2eApp>, needle: &str, area: egui::Rect) -> bool {
    painted(h, needle).iter().any(|(_, r, clip)| {
        area.expand(0.5).contains_rect(*r) && clip.expand(0.5).contains_rect(*r)
    })
}

/// Pairs of painted text rows inside `area` whose visible ink (each row's glyphs, cut by its
/// clip) overlaps by more than a pixel each way. Unlike [`overlaps`], text scrolled out of
/// view inside a scroll area does not count. A text painted twice in place (a glow) does not
/// count either.
pub fn painted_overlaps(h: &Harness<'_, E2eApp>, area: egui::Rect) -> Vec<String> {
    fn rows(shape: &egui::epaint::Shape, clip: egui::Rect, out: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::epaint::Shape::Text(ts) => {
                for row in &ts.galley.rows {
                    let ink: Vec<&egui::epaint::text::Glyph> = row
                        .glyphs
                        .iter()
                        .filter(|g| !g.chr.is_whitespace())
                        .collect();
                    let (Some(first), Some(last)) = (ink.first(), ink.last()) else {
                        continue;
                    };
                    let r = egui::Rect::from_min_max(
                        egui::pos2(first.pos.x, row.rect.top()),
                        egui::pos2(last.pos.x + last.advance_width, row.rect.bottom()),
                    )
                    .translate(ts.pos.to_vec2())
                    .intersect(clip);
                    let text: String = row.glyphs.iter().map(|g| g.chr).collect();
                    out.push((text, r));
                }
            }
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| rows(s, clip, out)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for c in &h.output().shapes {
        rows(&c.shape, c.clip_rect, &mut texts);
    }
    texts.retain(|(_, r)| r.width() > 1.0 && r.height() > 1.0 && area.contains_rect(*r));
    let mut out = Vec::new();
    for (i, (a, ra)) in texts.iter().enumerate() {
        for (b, rb) in &texts[i + 1..] {
            let x = ra.intersect(*rb);
            let glow = a == b && (ra.center() - rb.center()).length() < 2.0;
            if !glow && x.width() > 1.0 && x.height() > 1.0 {
                out.push(format!("{a:?} {ra:?} overlaps {b:?} {rb:?}"));
            }
        }
    }
    out
}

/// Pairs of named Label / Button nodes inside `area` whose boxes overlap by more than a
/// pixel each way. Nested nodes (one inside the other) do not count.
pub fn overlaps(h: &Harness<'_, E2eApp>, area: egui::Rect) -> Vec<String> {
    let nodes: Vec<(String, egui::Rect)> = h
        .query_all_by(|_| true)
        .filter(|n| {
            matches!(
                format!("{:?}", n.role()).as_str(),
                "Label" | "Button" | "CheckBox" | "RadioButton"
            )
        })
        .filter_map(|n| {
            let r = rect(n.raw_bounds()?);
            let label = name(&n);
            (!label.trim().is_empty() && area.contains_rect(r)).then_some((label, r))
        })
        .collect();
    let mut out = Vec::new();
    for (i, (a, ra)) in nodes.iter().enumerate() {
        for (b, rb) in &nodes[i + 1..] {
            let x = ra.intersect(*rb);
            let nested = ra.contains_rect(*rb) || rb.contains_rect(*ra);
            if !nested && x.width() > 1.0 && x.height() > 1.0 {
                out.push(format!("{a:?} {ra:?} overlaps {b:?} {rb:?}"));
            }
        }
    }
    out
}

/// The software (or any) wgpu adapter snapshots render with, probed once per process.
/// `None` when wgpu finds no adapter; the reason is printed once.
pub fn adapter() -> Option<&'static str> {
    static PROBE: OnceLock<Option<String>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            if std::env::var_os("PETARD_E2E_NO_WGPU").is_some() {
                eprintln!("[e2e] wgpu: disabled by PETARD_E2E_NO_WGPU");
                return None;
            }
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(|_| {}));
            let probe = std::panic::catch_unwind(|| {
                let setup = egui_kittest::wgpu::default_wgpu_setup();
                let state = egui_kittest::wgpu::create_render_state(setup);
                let info = state.adapter.get_info();
                format!(
                    "{} ({:?}, {:?}, driver {} {})",
                    info.name, info.backend, info.device_type, info.driver, info.driver_info
                )
            });
            std::panic::set_hook(prev);
            match probe {
                Ok(name) => {
                    eprintln!("[e2e] wgpu adapter: {name}");
                    Some(name)
                }
                Err(e) => {
                    let why = e
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "unknown".into());
                    announce(&format!(
                        "[e2e] wgpu: no adapter ({why}); snapshot steps will be skipped"
                    ));
                    None
                }
            }
        })
        .as_deref()
}

/// Differing pixels a snapshot may have (dify's per-pixel threshold already ignores
/// anti-aliasing noise): 0.05% of the image.
const MAX_DIFF_FRACTION: f64 = 0.0005;

/// `UPDATE_SNAPSHOTS` as kittest reads it: set, and not `false`, `0`, `no` or `off`.
fn updating_snapshots() -> bool {
    std::env::var("UPDATE_SNAPSHOTS")
        .is_ok_and(|v| !matches!(v.as_str(), "false" | "0" | "no" | "off"))
}

/// Snapshots the window as `<name>-<size>-<os>.png` under `crates/ui/tests/snapshots/`.
/// Software rasterizers differ between OSes, so each OS has its own images.
///
/// Writes `line` straight to the process's stderr. libtest captures `eprintln!` output of
/// passing tests, so a skip printed that way only showed with `--nocapture`; a direct write
/// is not captured and shows on every run.
pub fn announce(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// Prints a `SNAPSHOT SKIPPED` line instead, never a silent pass, when there is no wgpu
/// adapter or no image for this OS yet. `UPDATE_SNAPSHOTS=1` writes new images.
pub fn snapshot(h: &mut Harness<'_, E2eApp>, name: &str, size: WindowSize) {
    let full = format!("{name}-{}-{}", size.tag(), std::env::consts::OS);
    if adapter().is_none() {
        announce(&format!(
            "[e2e] SNAPSHOT SKIPPED {full}: no wgpu adapter on this machine"
        ));
        return;
    }
    let dir = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").into()),
    )
    .join("tests")
    .join("snapshots");
    if !updating_snapshots() && !dir.join(format!("{full}.png")).is_file() {
        announce(&format!(
            "[e2e] SNAPSHOT SKIPPED {full}: no image for {} yet; UPDATE_SNAPSHOTS=1 writes it",
            std::env::consts::OS
        ));
        return;
    }
    let options = SnapshotOptions::new().output_path(dir.clone());
    // kittest saves every render as `<name>.new.png`; keep it only when it differs, so a
    // passing run leaves the tree clean.
    let rendered = dir.join(format!("{full}.new.png"));
    match h.try_snapshot_options(&full, &options) {
        Ok(()) => {
            let _ = std::fs::remove_file(&rendered);
            eprintln!("[e2e] snapshot {full}: match");
        }
        Err(SnapshotError::Diff {
            diff, diff_path, ..
        }) => {
            let total = (size.width_px * size.height_px) as f64;
            let allowed = (total * MAX_DIFF_FRACTION) as i32;
            assert!(
                diff <= allowed,
                "snapshot {full}: {diff} pixels differ (allowed {allowed}); see {}",
                diff_path.display()
            );
            let _ = std::fs::remove_file(&rendered);
            let _ = std::fs::remove_file(&diff_path);
            eprintln!("[e2e] snapshot {full}: {diff} pixels differ, within {allowed}");
        }
        Err(e) => panic!("snapshot {full}: {e}"),
    }
}
