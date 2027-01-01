// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700X `d0_mbox2` (Mailbox 4 U84->NPU0 & Mailbox 5 NPU0->U84) driver.

use ostd::{io::IoMem, mm::VmIoOnce, sync::Mutex};
use spin::Once;

// Physical bases (`eswin-win2030-die0-soc.dtsi`: `d0_mbox2: mbox@50a40000`)
const CRG_LSP_CLK_EN1: usize = 0x5182_8204;
const CRG_MBOX_RST_CTRL: usize = 0x5182_8430;
const MBOX_USED_MASK: u32 = 0xff00 | (1 << 4) | (1 << 5);
const MBOX_TX_BASE: usize = 0x50a4_0000; // Mailbox 4: U84/DSP -> NPU0
const MBOX_RX_BASE: usize = 0x50a5_0000; // Mailbox 5: NPU0 -> U84
const MBOX_DSP_BASES: [usize; 4] = [0x50a8_0000, 0x50aa_0000, 0x50ac_0000, 0x50ae_0000]; // Mailboxes 8,10,12,14: E31 -> DSP0..3
const MBOX_APERTURE_SIZE: usize = 0x100;

// Mailbox register offsets (`mailbox_regs.h`)
const MBOX_WR_DATA0: usize = 0x00;
const MBOX_WR_DATA1: usize = 0x04;
const MBOX_RD_DATA0: usize = 0x08;
const MBOX_RD_DATA1: usize = 0x0c;
const MBOX_FIFO_STATUS: usize = 0x10;
const MBOX_INT_CTRL: usize = 0x18;
const MBOX_WR_LOCK: usize = 0x1c;

const MBOX_FIFO_FULL_BIT: u32 = 1 << 0;
const MBOX_FIFO_EMPTY_BIT: u32 = 1 << 1;
const MBOX_WRITE_FIFO_BIT: u32 = 1 << 31;

// `d0_mbox2`: U84 lock bit = 1<<0, NPU0 IRQ bit = 1<<3, NPU lock bit = 1<<3
const MBOX_TX_LOCK_BIT: u32 = 1 << 0;
const MBOX_TX_IRQ_BIT: u32 = 1 << 3;
const MBOX_RX_LOCK_BIT: u32 = 1 << 3;

#[derive(Clone, Copy, Debug)]
pub(super) struct MsgPayload {
    pub(super) msg_type: u8,
    pub(super) param: u8,
    pub(super) lparam: u16,
}

impl MsgPayload {
    pub(super) fn to_u32(self) -> u32 {
        (self.msg_type as u32) | ((self.param as u32) << 8) | ((self.lparam as u32) << 16)
    }

    pub(super) fn from_u32(w: u32) -> Self {
        Self {
            msg_type: (w & 0xff) as u8,
            param: ((w >> 8) & 0xff) as u8,
            lparam: ((w >> 16) & 0xffff) as u16,
        }
    }
}

pub(super) struct NpuMailbox {
    tx: IoMem,
    rx: IoMem,
    dsp_rx: Mutex<[Option<IoMem>; 4]>,
    tx_lock: Mutex<()>,
}

static NPU_MAILBOX: Once<core::result::Result<NpuMailbox, &'static str>> = Once::new();

fn init_mailbox_once() -> core::result::Result<NpuMailbox, &'static str> {
    // Ensure clocks & resets for Mailboxes 4, 5, 8, 9, 10, 12, 14 are enabled/deasserted.
    if let Ok(clk) = IoMem::acquire(CRG_LSP_CLK_EN1..CRG_LSP_CLK_EN1 + 4) {
        let cur = clk.read_once::<u32>(0).unwrap_or(0);
        let _ = clk.write_once(0, &(cur | MBOX_USED_MASK));
    }
    if let Ok(rst) = IoMem::acquire(CRG_MBOX_RST_CTRL..CRG_MBOX_RST_CTRL + 4) {
        let cur = rst.read_once::<u32>(0).unwrap_or(0);
        let _ = rst.write_once(0, &(cur | MBOX_USED_MASK));
    }
    for _ in 0..1_000 {
        core::hint::spin_loop();
    }

    let tx = IoMem::acquire(MBOX_TX_BASE..MBOX_TX_BASE + MBOX_APERTURE_SIZE)
        .map_err(|_| "mbox_tx_unavailable")?;
    let rx = IoMem::acquire(MBOX_RX_BASE..MBOX_RX_BASE + MBOX_APERTURE_SIZE)
        .map_err(|_| "mbox_rx_unavailable")?;

    // Drain any stale RX entry (`npu_main.c::mbx_irq_handler`: data1 != 0 means valid; write 0 to ack).
    for _ in 0..16 {
        let _ = rx.read_once::<u32>(MBOX_RD_DATA0);
        let d1 = rx.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0);
        if d1 == 0 {
            break;
        }
        let _ = rx.write_once(MBOX_RD_DATA1, &0u32);
    }
    let _ = rx.write_once(MBOX_INT_CTRL, &0x1u32);
    let _ = rx.write_once(MBOX_WR_LOCK, &MBOX_RX_LOCK_BIT);

    // When hardware Vision DSP is enabled (`asterinas.dsp=1|hw|auto`), leave
    // Mailboxes 8/10/12/14 unacquired so `device::dsp::hw` owns TX and host
    // software polling never steals E31 -> DSP messages.
    let acquire_sw_dsp = !crate::device::dsp::is_hw_dsp_enabled();
    let dsp_rx: [Option<IoMem>; 4] = core::array::from_fn(|i| {
        if !acquire_sw_dsp {
            return None;
        }
        acquire_sw_dsp_mbox(i)
    });

    aster_logger::println!(
        "ASTERINAS_NPU_MBOX status=ready tx={:#x} rx={:#x} dsp_rx={} hw_dsp={}",
        MBOX_TX_BASE,
        MBOX_RX_BASE,
        dsp_rx.iter().filter(|x| x.is_some()).count(),
        !acquire_sw_dsp,
    );
    Ok(NpuMailbox {
        tx,
        rx,
        dsp_rx: Mutex::new(dsp_rx),
        tx_lock: Mutex::new(()),
    })
}

fn acquire_sw_dsp_mbox(i: usize) -> Option<IoMem> {
    let base = *MBOX_DSP_BASES.get(i)?;
    let io = IoMem::acquire(base..base + MBOX_APERTURE_SIZE).ok()?;
    for _ in 0..8 {
        let _ = io.read_once::<u32>(MBOX_RD_DATA0);
        if io.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0) == 0 {
            break;
        }
        let _ = io.write_once(MBOX_RD_DATA1, &0u32);
    }
    Some(io)
}

pub(super) fn mailbox() -> core::result::Result<&'static NpuMailbox, &'static str> {
    NPU_MAILBOX
        .call_once(init_mailbox_once)
        .as_ref()
        .map_err(|e| *e)
}

impl NpuMailbox {
    pub(super) fn send_to_e31(
        &self,
        payload: MsgPayload,
    ) -> core::result::Result<(), &'static str> {
        let _guard = self.tx_lock.lock();
        let mut locked = false;
        for _ in 0..64 {
            let _ = self.tx.write_once(MBOX_WR_LOCK, &MBOX_TX_LOCK_BIT);
            let cur_lock = self.tx.read_once::<u32>(MBOX_WR_LOCK).unwrap_or(0);
            let fifo = self
                .tx
                .read_once::<u32>(MBOX_FIFO_STATUS)
                .unwrap_or(MBOX_FIFO_FULL_BIT);
            if cur_lock == MBOX_TX_LOCK_BIT && (fifo & MBOX_FIFO_FULL_BIT) == 0 {
                locked = true;
                break;
            }
            for _ in 0..1_000 {
                core::hint::spin_loop();
            }
        }
        if !locked {
            return Err("mbox_tx_busy");
        }

        let _ = self.tx.write_once(MBOX_WR_DATA0, &payload.to_u32());
        let _ = self.tx.write_once(MBOX_WR_DATA1, &MBOX_WRITE_FIFO_BIT);
        let _ = self.tx.write_once(MBOX_INT_CTRL, &MBOX_TX_IRQ_BIT);
        let _ = self.tx.write_once(MBOX_WR_LOCK, &0u32);
        Ok(())
    }

    pub(super) fn try_recv_from_e31(&self) -> Option<(u32, u32)> {
        let d0 = self.rx.read_once::<u32>(MBOX_RD_DATA0).unwrap_or(0);
        let d1 = self.rx.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0);
        if d1 == 0 {
            return None;
        }
        // Clear bit 63 (`MBOX_RD_DATA1 = 0`) to acknowledge retrieval to E31.
        let _ = self.rx.write_once(MBOX_RD_DATA1, &0u32);
        Some((d0, d1))
    }

    /// Lazily acquires E31 -> DSP mailbox `dsp_idx` for software-DSP fallback mode
    /// (used only when `asterinas.dsp=auto` fell back to `ops_dsp`).
    pub(super) fn ensure_sw_dsp_proxy(&self, dsp_idx: usize) {
        let mut slots = self.dsp_rx.lock();
        if let Some(slot) = slots.get_mut(dsp_idx)
            && slot.is_none()
        {
            *slot = acquire_sw_dsp_mbox(dsp_idx);
        }
    }

    /// Poll E31 -> DSP mailbox (`0x50a8_0000` + `dsp_idx * 0x2_0000`) for a DSP op request.
    pub(super) fn try_recv_dsp_from_e31(&self, dsp_idx: usize) -> Option<(u32, u32)> {
        let slots = self.dsp_rx.lock();
        let io = slots.get(dsp_idx)?.as_ref()?;
        let d0 = io.read_once::<u32>(MBOX_RD_DATA0).unwrap_or(0);
        let d1 = io.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0);
        if d1 == 0 {
            return None;
        }
        let _ = io.write_once(MBOX_RD_DATA1, &0u32);
        Some((d0, d1))
    }

    pub(super) fn debug_status(&self) -> (u32, u32, u32, u32) {
        let tx_fifo = self.tx.read_once::<u32>(MBOX_FIFO_STATUS).unwrap_or(0);
        let tx_d1 = self.tx.read_once::<u32>(MBOX_RD_DATA1).unwrap_or(0);
        let rx_fifo = self.rx.read_once::<u32>(MBOX_FIFO_STATUS).unwrap_or(0);
        let dsp0_fifo = self.dsp_rx.lock()[0]
            .as_ref()
            .and_then(|io| io.read_once::<u32>(MBOX_FIFO_STATUS).ok())
            .unwrap_or(0);
        (tx_fifo, tx_d1, rx_fifo, dsp0_fifo)
    }
}
