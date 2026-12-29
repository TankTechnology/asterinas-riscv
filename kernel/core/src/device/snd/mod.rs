// SPDX-License-Identifier: MPL-2.0

//! ALSA control and interleaved playback ABI (LP64).

pub(crate) mod control;
#[cfg(target_arch = "riscv64")]
pub(crate) mod eic7700_i2s;
pub(crate) mod pcm;
