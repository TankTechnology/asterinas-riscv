// SPDX-License-Identifier: MPL-2.0

//! Misc devices.
//!
//! Character device with major number 10.

use device_id::MajorId;
use spin::Once;

use super::registry::char::{MajorIdOwner, acquire_major};

mod hwrng;
#[cfg(target_arch = "riscv64")]
mod kvm;
pub(crate) mod sound;
#[cfg(all(target_arch = "x86_64", feature = "cvm_guest"))]
pub(crate) mod tdxguest;
pub(crate) mod tun;

static MISC_MAJOR: Once<MajorIdOwner> = Once::new();

pub(super) fn init_in_first_kthread() {
    MISC_MAJOR.call_once(|| acquire_major(MajorId::new(10), "misc").unwrap());

    hwrng::init_in_first_kthread();
    #[cfg(target_arch = "riscv64")]
    kvm::init_in_first_kthread();
    crate::fs::fuse::register_device(MISC_MAJOR.get().unwrap().get());
    sound::init_in_first_kthread();
    tun::init_in_first_kthread();

    #[cfg(target_arch = "x86_64")]
    ostd::if_tdx_enabled!({
        tdxguest::init().unwrap();
    });
}
