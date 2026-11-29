// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Closed-loop acoustic measurement primitives: Farina Exponential Sine Sweep (ESS) generation,
//! linear & harmonic-separating deconvolution, and (Phase 3) synchronized playback/capture sessions.

pub mod deconv;
pub mod plan;
pub mod session;
pub mod sweep;
