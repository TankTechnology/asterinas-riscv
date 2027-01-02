// SPDX-License-Identifier: MPL-2.0

//! EIC7700 / Milk-V Megrez Real-Time Clock drivers:
//! - Battery-backed NXP `PCF8563` (`0x51` on `d0_aon_i2c0`, matching RockOS `rtc-pcf8563.c`)
//! - On-chip ESWIN `die0_rtc` (`0x5181_8000`, matching RockOS `rtc-eswin.c`)

use alloc::sync::Arc;
use core::fmt;

use aster_i2c::{I2cBus, find_bus};
use aster_time::{
    PlatformRtc, RtcDateTime, RtcError, bcd_to_bin, bin_to_bcd, register_platform_rtc,
};
use ostd::{arch::boot::DEVICE_TREE, io::IoMem, mm::VmIoOnce, sync::Mutex};

use crate::{
    dw_i2c::BUS_ID_AON_I2C0,
    platform::{delay_us, fdt_node_is_okay, platform},
};

// NXP PCF8563 registers (`rtc-pcf8563.c`)
const PCF8563_ADDR: u16 = 0x51;
const PCF8563_REG_ST1: u8 = 0x00;
const PCF8563_REG_SC: u8 = 0x02;
const PCF8563_SC_LV: u8 = 0x80; // Low-voltage / clock integrity compromised
const PCF8563_MO_C: u8 = 0x80; // Century bit (0 => 20xx, 1 => 19xx)

// ST M41T11 / DS1307-compatible battery-backed RTC registers (`rtc-ds1307.c`)
const M41T11_ADDR: u16 = 0x68;
const M41T11_REG_SECS: u8 = 0x00;
const M41T11_BIT_ST: u8 = 0x80; // Stop oscillator bit in seconds register

// ESWIN on-chip `die0_rtc` registers (`rtc-eswin.c`)
const DIE0_RTC_DEFAULT_BASE: usize = 0x5181_8000;
const DIE0_RTC_MMIO_WINDOW: usize = 0x100;
const DIE0_RTC_DEFAULT_CLK_FREQ: u32 = 15_625;
const RTC_CCVR: usize = 0x00;
const RTC_CLR: usize = 0x08;
const RTC_CCR: usize = 0x0c;
const RTC_CPSR: usize = 0x20;
const RTC_CCR_EN: u32 = 1 << 2;
const RTC_CCR_PEN: u32 = 1 << 4;

/// Minimum plausible epoch (`2020-01-01 00:00:00 UTC`) for `die0_rtc`.
const MIN_VALID_EPOCH: u64 = 1_577_836_800;

/// NXP PCF8563 battery-backed I2C RTC.
pub(crate) struct Pcf8563Rtc {
    bus: Arc<dyn I2cBus>,
    addr: u16,
    lock: Mutex<()>,
}

impl fmt::Debug for Pcf8563Rtc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pcf8563Rtc")
            .field("bus", &self.bus.name())
            .field("addr", &self.addr)
            .finish()
    }
}

impl PlatformRtc for Pcf8563Rtc {
    fn name(&self) -> &str {
        "rtc-pcf8563"
    }

    fn read_time(&self) -> Result<RtcDateTime, RtcError> {
        let _guard = self.lock.lock();
        let mut buf = [0u8; 9];
        self.bus
            .read_regs(self.addr, PCF8563_REG_ST1, &mut buf)
            .map_err(|_| RtcError::IoError)?;

        if buf[PCF8563_REG_SC as usize] & PCF8563_SC_LV != 0 {
            return Err(RtcError::InvalidTime);
        }

        let second = bcd_to_bin(buf[2] & 0x7f);
        let minute = bcd_to_bin(buf[3] & 0x7f);
        let hour = bcd_to_bin(buf[4] & 0x3f);
        let day = bcd_to_bin(buf[5] & 0x3f);
        let weekday = buf[6] & 0x07;
        let month = bcd_to_bin(buf[7] & 0x1f);
        let year_2d = bcd_to_bin(buf[8]);
        let year = 2000u16 + u16::from(year_2d);

        let dt = RtcDateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday,
        };
        if !dt.is_valid() {
            return Err(RtcError::InvalidTime);
        }
        Ok(dt)
    }

    fn set_time(&self, dt: &RtcDateTime) -> Result<(), RtcError> {
        if !dt.is_valid() || dt.year < 2000 || dt.year > 2099 {
            return Err(RtcError::InvalidArgument);
        }
        let _guard = self.lock.lock();

        // Ensure oscillator is running (clear ST1 STOP bit 5).
        self.bus
            .write_reg_u8(self.addr, PCF8563_REG_ST1, 0x00)
            .map_err(|_| RtcError::IoError)?;

        let regs = [
            bin_to_bcd(dt.second) & 0x7f, // clears VL bit 7
            bin_to_bcd(dt.minute),
            bin_to_bcd(dt.hour),
            bin_to_bcd(dt.day),
            dt.weekday & 0x07,
            bin_to_bcd(dt.month) & !PCF8563_MO_C, // 20xx century
            bin_to_bcd((dt.year - 2000) as u8),
        ];

        for (i, &val) in regs.iter().enumerate() {
            self.bus
                .write_reg_u8(self.addr, PCF8563_REG_SC + i as u8, val)
                .map_err(|_| RtcError::IoError)?;
        }
        Ok(())
    }
}

/// On-chip ESWIN `die0_rtc` (`0x5181_8000`) 32-bit Unix-epoch counter RTC.
pub(crate) struct EswinDie0Rtc {
    io: IoMem,
    lock: Mutex<()>,
}

impl fmt::Debug for EswinDie0Rtc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EswinDie0Rtc").finish()
    }
}

impl PlatformRtc for EswinDie0Rtc {
    fn name(&self) -> &str {
        "eswin-rtc"
    }

    fn read_time(&self) -> Result<RtcDateTime, RtcError> {
        let _guard = self.lock.lock();
        let secs = self
            .io
            .read_once::<u32>(RTC_CCVR)
            .map_err(|_| RtcError::IoError)?;
        if u64::from(secs) < MIN_VALID_EPOCH {
            return Err(RtcError::InvalidTime);
        }
        Ok(RtcDateTime::from_unix_secs(u64::from(secs)))
    }

    fn set_time(&self, dt: &RtcDateTime) -> Result<(), RtcError> {
        let secs = dt.to_unix_secs()?;
        let secs32 = u32::try_from(secs).map_err(|_| RtcError::InvalidArgument)?;
        let _guard = self.lock.lock();
        self.io
            .write_once(RTC_CLR, &secs32)
            .map_err(|_| RtcError::IoError)?;
        let _ = self.io.read_once::<u32>(RTC_CLR);
        // DW APB RTC latches `RTC_CLR` into `RTC_CCVR` on the next RTC clock
        // rising edge (~64 us at 15.625 kHz). Wait briefly so immediate
        // `RTC_SET_TIME` -> `RTC_RD_TIME` sees the new epoch.
        for _ in 0..40 {
            let cur = self.io.read_once::<u32>(RTC_CCVR).unwrap_or(0);
            if cur >= secs32.saturating_sub(1) && cur <= secs32.saturating_add(2) {
                break;
            }
            delay_us(50);
        }
        Ok(())
    }
}

/// ST M41T11 / DS1307-compatible battery-backed I2C RTC (`0x68` on `d0_aon_i2c0`).
pub(crate) struct M41t11Rtc {
    bus: Arc<dyn I2cBus>,
    addr: u16,
    lock: Mutex<()>,
}

impl fmt::Debug for M41t11Rtc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("M41t11Rtc")
            .field("bus", &self.bus.name())
            .field("addr", &self.addr)
            .finish()
    }
}

impl PlatformRtc for M41t11Rtc {
    fn name(&self) -> &str {
        "rtc-m41t11"
    }

    fn read_time(&self) -> Result<RtcDateTime, RtcError> {
        let _guard = self.lock.lock();
        let mut regs = [0u8; 7];
        self.bus
            .read_regs(self.addr, M41T11_REG_SECS, &mut regs)
            .map_err(|_| RtcError::IoError)?;

        if regs[0] & M41T11_BIT_ST != 0 {
            return Err(RtcError::InvalidTime);
        }

        let second = bcd_to_bin(regs[0] & 0x7f);
        let minute = bcd_to_bin(regs[1] & 0x7f);
        let hour = bcd_to_bin(regs[2] & 0x3f);
        let weekday = bcd_to_bin(regs[3] & 0x07).saturating_sub(1) % 7;
        let day = bcd_to_bin(regs[4] & 0x3f);
        let month = bcd_to_bin(regs[5] & 0x1f);
        let year = 2000u16 + u16::from(bcd_to_bin(regs[6]));

        let dt = RtcDateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday,
        };
        if !dt.is_valid() {
            return Err(RtcError::InvalidTime);
        }
        Ok(dt)
    }

    fn set_time(&self, dt: &RtcDateTime) -> Result<(), RtcError> {
        if !dt.is_valid() || dt.year < 2000 || dt.year > 2099 {
            return Err(RtcError::InvalidArgument);
        }
        let _guard = self.lock.lock();
        let payload = [
            M41T11_REG_SECS,
            bin_to_bcd(dt.second) & !M41T11_BIT_ST,
            bin_to_bcd(dt.minute),
            bin_to_bcd(dt.hour),
            bin_to_bcd((dt.weekday % 7) + 1),
            bin_to_bcd(dt.day),
            bin_to_bcd(dt.month),
            bin_to_bcd((dt.year - 2000) as u8),
        ];
        self.bus
            .write(self.addr, &payload)
            .map_err(|_| RtcError::IoError)?;
        Ok(())
    }
}

/// Probes and registers Megrez RTC devices (battery-backed `M41T11 @ 0x68` or
/// `PCF8563 @ 0x51` when actually present, plus on-chip `die0_rtc`).
pub(crate) fn probe_all() {
    if let Some(bus) = find_bus(BUS_ID_AON_I2C0) {
        // 1a. ST M41T11 battery-backed RTC on `d0_aon_i2c0` @ 0x68.
        let mut m41_buf = [0u8; 7];
        if bus
            .read_regs(M41T11_ADDR, M41T11_REG_SECS, &mut m41_buf)
            .is_ok()
            && !m41_buf.iter().all(|&b| b == 0xff)
        {
            let rtc = Arc::new(M41t11Rtc {
                bus: Arc::clone(&bus),
                addr: M41T11_ADDR,
                lock: Mutex::new(()),
            });
            let sample = rtc.read_time();
            let id = register_platform_rtc(rtc);
            ostd::info!(
                "rtc: probed rtc{} (rtc-m41t11 @ aon_i2c0:0x68, raw={:02x?}, time={:?})",
                id,
                m41_buf,
                sample
            );
        }

        // 1b. NXP PCF8563 battery-backed RTC on `d0_aon_i2c0` @ 0x51.
        // Skip if all 9 bytes read `0xff` (typical of a blank/write-protected
        // board EEPROM sharing address `0x51` when PCF8563 is unpopulated).
        let mut probe_buf = [0u8; 9];
        if bus
            .read_regs(PCF8563_ADDR, PCF8563_REG_ST1, &mut probe_buf)
            .is_ok()
        {
            if probe_buf.iter().all(|&b| b == 0xff) {
                ostd::info!("rtc: skipping aon_i2c0:0x51 (all 0xff -> board EEPROM, not PCF8563)");
            } else {
                let rtc = Arc::new(Pcf8563Rtc {
                    bus,
                    addr: PCF8563_ADDR,
                    lock: Mutex::new(()),
                });
                let sample = rtc.read_time();
                let id = register_platform_rtc(rtc);
                ostd::info!(
                    "rtc: probed rtc{} (rtc-pcf8563 @ aon_i2c0:0x51, raw={:02x?}, lv={}, time={:?})",
                    id,
                    probe_buf,
                    (probe_buf[2] & PCF8563_SC_LV) != 0,
                    sample
                );
            }
        }
    }

    // 2. On-chip ESWIN `die0_rtc` @ 0x5181_8000.
    let Some(tree) = DEVICE_TREE.get() else {
        return;
    };
    let Some(node) = tree.find_compatible(&["eswin,win2030-rtc"]) else {
        return;
    };
    if !fdt_node_is_okay(&node) {
        return;
    }
    let base = node
        .reg()
        .and_then(|mut r| r.next())
        .map(|r| r.starting_address as usize)
        .unwrap_or(DIE0_RTC_DEFAULT_BASE);
    let clk_freq = node
        .property("clock-frequency")
        .and_then(|p| p.as_usize())
        .map(|v| v as u32)
        .filter(|&v| v > 0)
        .unwrap_or(DIE0_RTC_DEFAULT_CLK_FREQ);

    let _ = platform().enable_die0_rtc();
    let Ok(io) = IoMem::acquire(base..base + DIE0_RTC_MMIO_WINDOW) else {
        ostd::warn!("rtc: failed to acquire die0_rtc MMIO @ {:#x}", base);
        return;
    };

    // Preserve running counter across warm reboots; only initialize if stopped.
    let ccr = io.read_once::<u32>(RTC_CCR).unwrap_or(0);
    if (ccr & (RTC_CCR_EN | RTC_CCR_PEN)) != (RTC_CCR_EN | RTC_CCR_PEN) {
        let _ = io.write_once(RTC_CPSR, &clk_freq);
        let _ = io.write_once(RTC_CCR, &(ccr | RTC_CCR_EN | RTC_CCR_PEN));
    }

    let ccvr = io.read_once::<u32>(RTC_CCVR).unwrap_or(0);
    let rtc = Arc::new(EswinDie0Rtc {
        io,
        lock: Mutex::new(()),
    });
    let id = register_platform_rtc(rtc);
    ostd::info!(
        "rtc: probed rtc{} (eswin-rtc @ {:#x}, ccvr={}, clk_freq={}Hz)",
        id,
        base,
        ccvr,
        clk_freq
    );
}
