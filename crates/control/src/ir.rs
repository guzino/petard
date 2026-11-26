// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Naive in-memory IR for Phase 0 (symbol table + runtime attachments).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrGraph {
    pub version: u32,
    pub updated_at_unix_ms: u64,
    pub process: Option<ProcessNode>,
    pub breakpoints: Vec<BreakpointNode>,
    pub memory_notes: Vec<MemoryNote>,
    pub provenance: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessNode {
    pub pid: i32,
    pub binary: String,
    pub args: Vec<String>,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BreakpointNode {
    pub id: u64,
    pub addr: u64,
    pub enabled: bool,
    pub hit_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryNote {
    pub addr: u64,
    pub len: usize,
    pub note: String,
}

impl IrGraph {
    pub fn new() -> Self {
        Self {
            version: 0,
            updated_at_unix_ms: now_ms(),
            process: None,
            breakpoints: Vec::new(),
            memory_notes: Vec::new(),
            provenance: BTreeMap::from([
                ("tool".into(), "petard-control".into()),
                ("phase".into(), "0".into()),
            ]),
        }
    }

    pub fn touch(&mut self) {
        self.version += 1;
        self.updated_at_unix_ms = now_ms();
    }
}

impl Default for IrGraph {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
