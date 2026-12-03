// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Minimal file logger for the desktop shell.
//!
//! The release build is a GUI-subsystem binary with no console, so without this, warnings
//! from eframe and wgpu (dropped frames, lost surfaces, adapter selection) disappear. Each launch
//! writes `logs/petard-ui.log` and moves the previous session to `petard-ui.old.log`, so the log
//! of a session that had to be restarted is still there afterwards.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Stop writing after this many bytes so a per-frame warning cannot fill the disk.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

const OWN_TARGET: &str = "petard_ui";

struct FileLogger {
    sink: Mutex<Sink>,
}

struct Sink {
    file: File,
    written: u64,
    capped: bool,
}

/// Our own crate logs at `Info`; dependencies (eframe, egui-wgpu, wgpu) only at `Warn`.
fn enabled_for(target: &str, level: log::Level) -> bool {
    let own = target == OWN_TARGET || target.starts_with("petard_ui::");
    let floor = if own {
        log::Level::Info
    } else {
        log::Level::Warn
    };
    level <= floor
}

fn format_line(unix_ms: u128, level: log::Level, target: &str, message: &str) -> String {
    format!(
        "{}.{:03} {level:<5} {target}: {message}\n",
        unix_ms / 1000,
        unix_ms % 1000
    )
}

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        enabled_for(metadata.target(), metadata.level())
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let Ok(mut sink) = self.sink.lock() else {
            return;
        };
        if sink.capped {
            return;
        }
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut line = format_line(
            unix_ms,
            record.level(),
            record.target(),
            &record.args().to_string(),
        );
        if sink.written + line.len() as u64 > MAX_BYTES {
            line = "log size limit reached; further messages dropped\n".to_owned();
            sink.capped = true;
        }
        if sink.file.write_all(line.as_bytes()).is_ok() {
            sink.written += line.len() as u64;
            let _ = sink.file.flush();
        }
    }

    fn flush(&self) {
        if let Ok(mut sink) = self.sink.lock() {
            let _ = sink.file.flush();
        }
    }
}

fn open_log(dir: &Path) -> std::io::Result<File> {
    fs::create_dir_all(dir)?;
    let current = dir.join("petard-ui.log");
    if current.exists() {
        let _ = fs::rename(&current, dir.join("petard-ui.old.log"));
    }
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(current)
}

/// Installs the file logger under `dir`. Logging is best-effort: any failure leaves the app
/// running without a logger.
pub fn init(dir: Option<PathBuf>) {
    let Some(dir) = dir else {
        return;
    };
    let Ok(file) = open_log(&dir) else {
        return;
    };
    let logger = FileLogger {
        sink: Mutex::new(Sink {
            file,
            written: 0,
            capped: false,
        }),
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_crate_logs_info_dependencies_only_warnings() {
        assert!(enabled_for("petard_ui", log::Level::Info));
        assert!(enabled_for("petard_ui::chat", log::Level::Info));
        assert!(!enabled_for("petard_ui", log::Level::Debug));
        assert!(enabled_for("egui_wgpu::winit", log::Level::Warn));
        assert!(!enabled_for("wgpu_core::device", log::Level::Info));
        assert!(!enabled_for("petard_uix", log::Level::Info));
    }

    #[test]
    fn lines_carry_millisecond_timestamp_level_and_target() {
        let line = format_line(1_796_294_304_868, log::Level::Warn, "egui_wgpu", "lost");
        assert_eq!(line, "1796294304.868 WARN  egui_wgpu: lost\n");
    }

    #[test]
    fn opening_moves_the_previous_session_aside() {
        let dir = std::env::temp_dir().join(format!("petard-ui-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("petard-ui.log"), "previous session\n").unwrap();
        let file = open_log(&dir).unwrap();
        drop(file);
        assert_eq!(
            fs::read_to_string(dir.join("petard-ui.old.log")).unwrap(),
            "previous session\n"
        );
        assert_eq!(fs::read_to_string(dir.join("petard-ui.log")).unwrap(), "");
        let _ = fs::remove_dir_all(&dir);
    }
}
