// SPDX-License-Identifier: MPL-2.0

use crate::{
    bpf::Program,
    prelude::*,
    util::bpf::{SockFilter, run_filter},
};

#[derive(Clone)]
enum Filter {
    Classic(Arc<[SockFilter]>),
    Extended(Arc<Program>),
}

/// A receiver owns its filter independently of the program descriptor.
pub(crate) struct SocketFilter {
    program: RwLock<Option<Filter>>,
}

impl Default for SocketFilter {
    fn default() -> Self {
        Self {
            program: RwLock::new(None),
        }
    }
}

impl SocketFilter {
    pub(crate) fn attach_classic(&self, insns: Vec<SockFilter>) {
        self.replace(Filter::Classic(insns.into()));
    }

    pub(crate) fn attach(&self, program: Arc<Program>) {
        self.replace(Filter::Extended(program));
    }

    fn replace(&self, program: Filter) {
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
        let limit = match program {
            Filter::Classic(insns) => run_filter(&insns, packet, true)?,
            Filter::Extended(program) => program.run_on_packet(packet)? as u32,
        } as usize;
        (limit != 0).then_some(limit.min(packet.len()))
    }
}
