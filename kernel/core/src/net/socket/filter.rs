// SPDX-License-Identifier: MPL-2.0

use crate::{bpf::Program, prelude::*};

/// A receiver owns its filter independently of the program descriptor.
pub(crate) struct SocketFilter {
    program: RwLock<Option<Arc<Program>>>,
}

impl Default for SocketFilter {
    fn default() -> Self {
        Self {
            program: RwLock::new(None),
        }
    }
}
impl SocketFilter {
    pub(crate) fn is_attached(&self) -> bool {
        self.program.read().is_some()
    }

    pub(crate) fn attach(&self, program: Arc<Program>) {
        let previous = self.program.write().replace(program);
        drop(previous);
    }

    pub(crate) fn detach(&self) -> Result<()> {
        let previous = self.program.write().take();
        previous.ok_or_else(|| errno!(ENOENT, "no attached socket filter"))?;
        Ok(())
    }

    /// None discards the datagram. An empty datagram can still be accepted.
    pub(crate) fn accepted_len(&self, packet: &[u8]) -> Option<usize> {
        let program = self.program.read().clone();
        let Some(program) = program else {
            return Some(packet.len());
        };
        let limit = program.run_on_packet(packet)? as u32 as usize;
        (limit != 0).then_some(limit.min(packet.len()))
    }
}
