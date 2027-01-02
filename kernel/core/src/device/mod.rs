// SPDX-License-Identifier: MPL-2.0

mod cpu_sysfs;
pub mod dmabuf;
#[cfg(target_arch = "riscv64")]
mod dri;
mod evdev;
mod fb;
pub(crate) mod kmsg;
pub(crate) mod loopback;
mod mem;
pub(crate) mod misc;
mod model;
pub(crate) mod pty;
mod ramdisk;
pub mod registry;
pub mod rtc;
pub(crate) mod shm;
mod snd;
pub mod sync_file;
pub mod thermal;
pub(crate) mod tty;

use device_id::DeviceId;
pub(crate) use mem::{getrandom, geturandom};
pub use misc::sound::{
    AudioCardMetadata, PrimaryAudioSink, SecondaryAudioSink, register_primary_audio_sink,
    register_secondary_audio_sink,
};
pub(crate) use pty::{PtyDriver, PtyMaster, PtySlave, new_pty_pair};
pub(crate) use registry::lookup;

use crate::{
    fs::{devtmpfs::DevtmpfsNodeMeta, file::PerOpenFileOps},
    prelude::*,
};

/// The abstraction of a device.
pub trait Device: Send + Sync + 'static {
    /// Returns the device type.
    fn type_(&self) -> DeviceType;

    /// Returns the device ID.
    fn id(&self) -> DeviceId;

    /// Returns the metadata that specifies a device inode to be created in devtmpfs, if any.
    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta>;

    /// Opens the device, returning a file-like object that the userspace can interact with by
    /// doing I/O.
    fn open(&self) -> Result<Box<dyn PerOpenFileOps>>;
}

impl Debug for dyn Device {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("Device")
            .field("type", &self.type_())
            .field("id", &self.id())
            .field("devtmpfs_meta", &self.devtmpfs_meta())
            .finish_non_exhaustive()
    }
}

/// Device type
#[derive(Debug)]
pub enum DeviceType {
    Char,
    Block,
}

pub(crate) fn dma_snapshot_line() -> String {
    dmabuf::dma_snapshot_line()
}

pub(crate) fn drm_scanout_snapshot_line() -> Option<String> {
    #[cfg(target_arch = "riscv64")]
    {
        dri::firmware_snapshot_line()
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        None
    }
}

/// Temporary Phase 3 bridge exposing the shared DW-HDMI MMIO window to
/// `aster-soc-eic7700`'s I2S0 audio driver until `eic7700_hdmi` moves into
/// `aster-display-eic7700` in Phase 4.
#[cfg(target_arch = "riscv64")]
pub fn shared_hdmi_regs() -> Option<&'static ostd::sync::Mutex<ostd::io::IoMem>> {
    dri::eic7700_hdmi::shared_hdmi_regs()
}

pub(crate) fn init_in_first_kthread() {
    model::init_in_first_kthread();
    cpu_sysfs::init_in_first_kthread();
    crate::perf::init_in_first_kthread();
    crate::trace::init();
    ramdisk::init_in_first_kthread();
    #[cfg(target_arch = "riscv64")]
    aster_usb::init_pci_xhci();
    registry::init_in_first_kthread();
    dmabuf::init_in_first_kthread();
    thermal::init_in_first_kthread();
    rtc::init_in_first_kthread();
    loopback::init();
    kmsg::init_in_first_kthread();
    mem::init_in_first_kthread();
    misc::init_in_first_kthread();
    evdev::init_in_first_kthread();
    #[cfg(target_arch = "riscv64")]
    dri::init_in_first_kthread();
    // TODO: Transfer ownership of the boot framebuffer to DRM and skip registering the
    // legacy framebuffer device once DRM has initialized successfully.
    fb::init_in_first_kthread();
}

/// Initializes device state after mounting rootfs.
pub(crate) fn init_in_first_process() -> Result<()> {
    tty::init_in_first_process()?;
    registry::init_in_first_process()?;
    rtc::sync_rtc_devices_and_seed_clock();
    thermal::sync_sysfs_and_start_governor();

    Ok(())
}
