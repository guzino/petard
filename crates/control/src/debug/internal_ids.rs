// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The ids of Petard's own breakpoints, kept in the slot's breakpoint map beside the
//! agent's: the ASan report breakpoints (#499) and the internal stop of `step_over`,
//! `step_out` and `run_to` (#493). They sit at the top of the id space, which
//! `set_breakpoint`'s counter never reaches. Every agent-facing list and action
//! (`breakpoint_limits`, the IR, `remove_breakpoint`, `shares_site_with`, `also_hit`,
//! `list_targets`, `disassemble`, exec re-resolution) leaves out [`is_internal_bp`];
//! behaviour specific to one kind asks [`is_sanitizer_bp`] or [`is_temp_bp`].

/// First (lowest) internal id: every id from here to `u64::MAX` is Petard's own.
pub(super) const INTERNAL_BP_FIRST: u64 = TEMP_BP_ID;

/// The ASan report breakpoints, `SANITIZER_BP_FIRST..=u64::MAX` (one per report
/// function, counted down from `u64::MAX`).
pub(super) const SANITIZER_BP_FIRST: u64 = u64::MAX - 7;

/// The internal stop of `step_over`, `step_out` and `run_to`: below the ASan range.
pub(super) const TEMP_BP_ID: u64 = SANITIZER_BP_FIRST - 1;

/// Whether `id` is one of Petard's own breakpoints (never shown to or removable by
/// the agent).
pub(super) fn is_internal_bp(id: u64) -> bool {
    id >= INTERNAL_BP_FIRST
}

/// Whether `id` is an internal ASan report breakpoint.
pub(super) fn is_sanitizer_bp(id: u64) -> bool {
    id >= SANITIZER_BP_FIRST
}

/// Whether `id` is the internal stop of a `step_over`, `step_out` or `run_to`.
pub(super) fn is_temp_bp(id: u64) -> bool {
    id == TEMP_BP_ID
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_ranges_are_disjoint_subsets() {
        assert!(is_temp_bp(TEMP_BP_ID) && !is_sanitizer_bp(TEMP_BP_ID));
        for k in 0..8 {
            let id = u64::MAX - k;
            assert!(is_sanitizer_bp(id) && is_internal_bp(id) && !is_temp_bp(id));
        }
        assert!(is_internal_bp(TEMP_BP_ID));
        assert!(!is_internal_bp(TEMP_BP_ID - 1));
        assert!(!is_internal_bp(1_000_000));
    }
}
