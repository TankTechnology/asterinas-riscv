// SPDX-License-Identifier: MPL-2.0

//! Hardware virtualization support for RISC-V.

mod context;
mod csr;
mod exit;
mod gstage;
pub(crate) mod guest_mode;
mod run;
mod timer;

pub use context::{
    GuestContext, VcpuArchState, VcpuConfig, VcpuCsrs, VcpuRegs, VcpuStatus, VcpuSuppState,
};
pub use exit::GuestExitInfo;
pub use gstage::{GSTAGE_MAX_GPA, GStageSpace};
pub use run::{
    DEFAULT_HEDELEG, DEFAULT_HIDELEG, DEFAULT_HSTATUS, DEFAULT_SSTATUS, RiscvVcpu, is_supported,
    kick_cpu, read_time,
};
pub use timer::{read_timer_cmp, write_timer_cmp};
