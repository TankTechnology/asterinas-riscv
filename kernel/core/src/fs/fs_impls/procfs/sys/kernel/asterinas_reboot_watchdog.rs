// SPDX-License-Identifier: MPL-2.0

use aster_util::printer::VmPrinter;

use crate::{
    fs::{
        file::mkmod,
        procfs::template::{self, ProcFile, ProcFileOps},
        vfs::inode::Inode,
    },
    prelude::*,
    process::{UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread},
    security::lsm::hooks as lsm_hooks,
};

/// The one-way boot recovery watchdog control at
/// `/proc/sys/kernel/asterinas_reboot_watchdog`.
pub(super) struct AsterinasRebootWatchdogFileOps;

impl AsterinasRebootWatchdogFileOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

fn validate_write_offset(offset: usize) -> Result<()> {
    if offset != 0 {
        return Err(errno!(EINVAL, "sysctl writes must start at offset zero"));
    }
    Ok(())
}

fn validate_disarm_value(value: i32) -> Result<()> {
    if value != 0 {
        return Err(errno!(
            EINVAL,
            "asterinas_reboot_watchdog accepts only the disarm value zero"
        ));
    }
    Ok(())
}

impl ProcFileOps for AsterinasRebootWatchdogFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut printer = VmPrinter::new_skip(writer, offset);
        #[cfg(target_arch = "riscv64")]
        let armed = u8::from(crate::boot_reboot::is_armed());
        #[cfg(not(target_arch = "riscv64"))]
        let armed = 0u8;
        writeln!(printer, "{}", armed)?;
        Ok(printer.bytes_written())
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::SYS_ADMIN,
        ))?;
        validate_write_offset(offset)?;
        let (value, count) = template::read_i32_from(reader)?;
        validate_disarm_value(value)?;
        #[cfg(target_arch = "riscv64")]
        crate::boot_reboot::disarm();
        Ok(count)
    }
}
