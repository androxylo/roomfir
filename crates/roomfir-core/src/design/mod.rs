// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! FIR room-correction filter design: cepstral null guard (C4), Kirkeby regularized inversion (C3),
//! and (in Step 8) L/R alignment (C6) and direct 352.8 / 384 kHz synthesis (C7).

pub mod kirkeby;
pub mod null_guard;
