// SPDX-License-Identifier: MPL-2.0

//! ESWIN EIC7700 / EIC7700X CPU cluster OPP controller (`d0_cpu_opp_table`).
//!
//! Reads live `clk_pll_cpu` frequency and performs glitch-free frequency
//! transitions across Megrez's fixed-0.9V OPP table (`1.5 / 1.6 / 1.7 / 1.8 GHz`)
//! through `aster_core::eic7700_clk`.

use alloc::sync::Arc;

use aster_thermal::{OppController, ThermalError};

use crate::clk as eic7700_clk;

/// EIC7700X SiFive P550 cluster OPP controller.
#[derive(Debug)]
pub(crate) struct Eic7700CpuOpp;

impl Eic7700CpuOpp {
    /// Probes live `clk_pll_cpu` telemetry and returns an [`OppController`]
    /// if the EIC7700 CPU PLL is available.
    pub(crate) fn probe() -> Option<Arc<Self>> {
        let cur = eic7700_clk::current_cpu_freq_khz()?;
        let dynamic = eic7700_clk::supports_dynamic_0v9_opp();
        ostd::info!(
            "opp: registered cpu-cluster0 (cur={} kHz, dynamic_0v9={})",
            cur,
            dynamic
        );
        Some(Arc::new(Self))
    }
}

impl OppController for Eic7700CpuOpp {
    fn name(&self) -> &str {
        "cpu-cluster0"
    }

    fn available_freqs_khz(&self) -> &[u32] {
        eic7700_clk::MEGREZ_0V9_FREQS_KHZ
    }

    fn cur_freq_khz(&self) -> Option<u32> {
        eic7700_clk::current_cpu_freq_khz()
    }

    fn set_freq_khz(&self, freq_khz: u32) -> Result<(), ThermalError> {
        eic7700_clk::set_cpu_freq_khz(freq_khz).map_err(|err| match err {
            "unsupported_opp_freq" => ThermalError::InvalidArgument,
            "fixed_0v9_rail_not_confirmed" => ThermalError::Unsupported,
            "pll_lock_timeout" => ThermalError::Timeout,
            _ => ThermalError::IoError,
        })
    }

    fn supports_set_freq(&self) -> bool {
        eic7700_clk::supports_dynamic_0v9_opp()
    }
}
