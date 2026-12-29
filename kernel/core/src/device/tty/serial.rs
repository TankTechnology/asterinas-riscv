// SPDX-License-Identifier: MPL-2.0

use alloc::format;
use core::{
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use aster_console::AnyConsoleDevice;
use device_id::{MajorId, MinorId};
use ostd::{
    mm::Infallible,
    power::{self, ExitCode},
};
use spin::Once;

use super::{Tty, TtyDriver};
use crate::{
    device::{
        registry::char,
        tty::{file::TtyFile, termio::CTermios},
    },
    fs::{devtmpfs::DevtmpfsNodeMeta, file::PerOpenFileOps},
    prelude::*,
};

/// The driver for serial devices.
#[derive(Clone)]
pub(super) struct SerialDriver {
    console: Arc<dyn AnyConsoleDevice>,
}

impl SerialDriver {
    const MINOR_ID_BASE: u32 = 64;
}

impl TtyDriver for SerialDriver {
    // Reference: <https://elixir.bootlin.com/linux/v6.17/source/include/uapi/linux/major.h#L18>.
    const DEVICE_MAJOR_ID: u32 = 4;

    fn devtmpfs_meta(&self, index: u32) -> Option<DevtmpfsNodeMeta> {
        Some(DevtmpfsNodeMeta::new(format!("ttyS{}", index - Self::MINOR_ID_BASE)).unwrap())
    }

    fn open(tty: Arc<Tty<Self>>) -> Result<Box<dyn PerOpenFileOps>> {
        Ok(Box::new(TtyFile::new(tty)))
    }

    fn push_output(&self, chs: &[u8]) -> Result<usize> {
        self.console.send(chs);
        Ok(chs.len())
    }

    fn echo_callback(&self) -> impl FnMut(&[u8]) + '_ {
        |chs| self.console.send(chs)
    }

    fn can_push(&self) -> bool {
        true
    }

    fn notify_input(&self) {}

    fn on_termios_change(&self, _old_termios: &CTermios, _new_termios: &CTermios) {}
}

static SERIAL0: Once<Arc<Tty<SerialDriver>>> = Once::new();
static SERIAL_SYSRQ_ENABLED: AtomicBool = AtomicBool::new(false);
static SERIAL_SYSRQ_STATE: AtomicU8 = AtomicU8::new(0);

aster_cmdline::define_kv_param!("asterinas.serial_sysrq", SERIAL_SYSRQ_ENABLED);

const SYSRQ_IDLE: u8 = 0;
const SYSRQ_SAW_BREAK: u8 = 1;
const SYSRQ_ARMED: u8 = 2;

fn advance_serial_sysrq(state: &AtomicU8, ch: u8) -> Option<ExitCode> {
    let current = state.load(Ordering::Relaxed);
    match (current, ch) {
        (_, 0x00) => {
            state.store(SYSRQ_SAW_BREAK, Ordering::Relaxed);
            None
        }
        (SYSRQ_SAW_BREAK, 0x0f) => {
            state.store(SYSRQ_ARMED, Ordering::Relaxed);
            None
        }
        (SYSRQ_ARMED, b'b') => {
            state.store(SYSRQ_IDLE, Ordering::Relaxed);
            Some(ExitCode::Success)
        }
        _ => {
            if current != SYSRQ_IDLE {
                state.store(SYSRQ_IDLE, Ordering::Relaxed);
            }
            None
        }
    }
}

/// Returns the `ttyS0` device.
///
/// Returns `None` if the device is not found nor initialized.
pub(super) fn serial0_device() -> Option<&'static Arc<Tty<SerialDriver>>> {
    SERIAL0.get()
}

pub(super) fn init_in_first_process() -> Result<()> {
    let devices = aster_console::all_devices();

    // Initialize the `ttyS0` device if the serial console is available.

    let serial_console = devices
        .iter()
        .find(|(name, _)| name.as_str() == aster_console::UART_CONSOLE_NAME)
        .map(|(_, device)| device.clone());

    if let Some(serial_console) = serial_console {
        let driver = SerialDriver {
            console: serial_console.clone(),
        };
        let serial0 = Tty::new(SerialDriver::MINOR_ID_BASE, driver);

        SERIAL0.call_once(|| serial0.clone());
        // The reservation is held for the lifetime of the kernel.
        let _region = ManuallyDrop::new(char::acquire_device_id(
            MajorId::new(SerialDriver::DEVICE_MAJOR_ID as u16),
            MinorId::new(SerialDriver::MINOR_ID_BASE),
            "ttyS",
        )?);
        char::register(serial0.clone())?;

        serial_console.register_callback(Box::leak(Box::new(
            move |mut reader: VmReader<Infallible>| {
                // Use a fixed stack buffer so `serial_sysrq` never depends on
                // the global heap allocator lock inside the UART IRQ path.
                let mut stack_buf = [0u8; 64];
                while reader.has_remain() {
                    let chunk_len = reader.remain().min(stack_buf.len());
                    reader.read(&mut VmWriter::from(&mut stack_buf[..chunk_len]));
                    if SERIAL_SYSRQ_ENABLED.load(Ordering::Relaxed) {
                        for &ch in &stack_buf[..chunk_len] {
                            if let Some(exit_code) = advance_serial_sysrq(&SERIAL_SYSRQ_STATE, ch) {
                                ostd::early_println!("ASTERINAS_SERIAL_SYSRQ_REBOOT");
                                power::emergency_restart(exit_code);
                            }
                        }
                    }
                    let _ = serial0.push_input(&stack_buf[..chunk_len]);
                }
            },
        )));
    }

    Ok(())
}
