// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Code petard-control, petard-host and petard-ui share byte for byte: signed human-only
//! requests ([`human_sig`]), the sandbox command environment policy ([`sandbox_env`]) and
//! op event text redaction ([`text_guard`]).

pub mod human_sig;
pub mod sandbox_env;
pub mod text_guard;
