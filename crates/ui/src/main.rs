// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

//! Petard desktop app entry point. The app lives in the `petard_ui` library so the e2e test
//! target (`tests/e2e`) can drive the same `PetardApp` headless (#980).

fn main() -> eframe::Result<()> {
    petard_ui::run()
}
