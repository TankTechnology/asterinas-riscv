// SPDX-License-Identifier: MPL-2.0

use core::{
    num::Wrapping,
    sync::atomic::{AtomicBool, Ordering},
};

use spin::Once;

use crate::{
    events::IoEvents,
    fs::utils::{Endpoint, EndpointState},
    net::socket::{
        unix::{
            UnixSocketAddr,
            addr::UnixSocketAddrBound,
            cred::SocketCred,
            ctrl_msg::AuxiliaryData,
            scm_graph::{
                CommittedEdges, PermanentEdge, ReservationError, ReservedEdges, ScmGraphNode,
                StreamStorageNode,
            },
        },
        util::{ControlMessage, RecvFlags, RecvOutput, SockShutdownCmd},
    },
    prelude::*,
    process::signal::Pollee,
    util::{
        MultiRead, MultiWrite,
        ring_buffer::{ProducerU8Ext, RbConsumer, RbProducer, RingBuffer, RingBufferU8Ext},
    },
};

#[derive(Clone)]
pub(super) struct ConnectedHandle {
    inner: Endpoint<Inner>,
}

pub(super) struct Connected {
    // `addr` should be dropped as soon as the socket file is closed,
    // so it must not belong to `Inner`.
    addr: Option<UnixSocketAddrBound>,
    inner: Endpoint<Inner>,
    owner_edge: Option<PermanentEdge>,
}

impl Connected {
    pub(super) fn new_pair(
        addr: Option<UnixSocketAddrBound>,
        peer_addr: Option<UnixSocketAddrBound>,
        state: EndpointState,
        peer_state: EndpointState,
        cred: SocketCred,
        peer_cred: SocketCred,
    ) -> (Connected, Connected) {
        let (this_writer, peer_reader) = RingBuffer::new(UNIX_STREAM_DEFAULT_BUF_SIZE).split();
        let (peer_writer, this_reader) = RingBuffer::new(UNIX_STREAM_DEFAULT_BUF_SIZE).split();
        let storage_node = StreamStorageNode::new();

        let this_reader_rb = this_reader.rb_arc().clone();
        let this_writer_rb = this_writer.rb_arc().clone();
        let peer_reader_rb = peer_reader.rb_arc().clone();
        let peer_writer_rb = peer_writer.rb_arc().clone();

        let this_inner = Inner {
            addr: Once::new(),
            state,
            reader_rb: this_reader_rb,
            writer_rb: this_writer_rb,
            reader: Mutex::new(this_reader),
            writer: Mutex::new(this_writer),
            all_aux: Mutex::new(VecDeque::new()),
            has_aux: AtomicBool::new(false),
            is_pass_cred: AtomicBool::new(false),
            cred,
            storage_node: storage_node.clone(),
        };
        let peer_inner = Inner {
            addr: Once::new(),
            state: peer_state,
            reader_rb: peer_reader_rb,
            writer_rb: peer_writer_rb,
            reader: Mutex::new(peer_reader),
            writer: Mutex::new(peer_writer),
            all_aux: Mutex::new(VecDeque::new()),
            has_aux: AtomicBool::new(false),
            is_pass_cred: AtomicBool::new(false),
            cred: peer_cred,
            storage_node,
        };

        if let Some(addr) = addr.as_ref() {
            this_inner.addr.call_once(|| addr.clone().into());
        }
        if let Some(peer_addr) = peer_addr.as_ref() {
            peer_inner.addr.call_once(|| peer_addr.clone().into());
        }

        let (this_inner, peer_inner) = Endpoint::new_pair(this_inner, peer_inner);

        let this = Connected {
            addr,
            inner: this_inner,
            owner_edge: None,
        };
        let peer = Connected {
            addr: peer_addr,
            inner: peer_inner,
            owner_edge: None,
        };

        (this, peer)
    }

    /// Attaches this endpoint's shared storage to its first strong owner.
    pub(super) fn attach_owner(&mut self, owner: &impl ScmGraphNode) {
        debug_assert!(self.owner_edge.is_none());
        let edge = PermanentEdge::new(owner, &self.inner.this_end().storage_node)
            .expect("new stream storage cannot close an SCM ownership cycle");
        self.owner_edge = Some(edge);
    }

    pub(super) fn has_owner(&self) -> bool {
        self.owner_edge.is_some()
    }

    /// Transfers storage ownership without exposing a temporarily unowned connection.
    pub(super) fn replace_owner(&mut self, owner: &impl ScmGraphNode) {
        let new_edge = PermanentEdge::new(owner, &self.inner.this_end().storage_node)
            .expect("a fresh accepted socket cannot close an SCM ownership cycle");
        let old_edge = self.owner_edge.replace(new_edge);
        debug_assert!(old_edge.is_some());
        drop(old_edge);
    }

    pub(super) fn addr(&self) -> Option<&UnixSocketAddrBound> {
        self.addr.as_ref()
    }

    pub(super) fn peer_addr(&self) -> UnixSocketAddr {
        self.inner
            .peer_end()
            .addr
            .get()
            .cloned()
            .unwrap_or(UnixSocketAddr::Unnamed)
    }

    pub(super) fn bind(&mut self, addr_to_bind: UnixSocketAddr) -> Result<()> {
        if self.addr.is_some() {
            return addr_to_bind.bind_unnamed();
        }

        let bound_addr = addr_to_bind.bind()?;
        self.inner
            .this_end()
            .addr
            .call_once(|| bound_addr.clone().into());
        self.addr = Some(bound_addr);

        Ok(())
    }

    pub(super) fn handle(&self) -> ConnectedHandle {
        ConnectedHandle {
            inner: self.inner.clone(),
        }
    }

    pub(super) fn try_read(
        &self,
        writer: &mut dyn MultiWrite,
        is_seqpacket: bool,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, Vec<ControlMessage>)> {
        ConnectedHandle::try_read_endpoint(&self.inner, writer, is_seqpacket, flags)
    }
}

impl ConnectedHandle {
    pub(super) fn try_read(
        &self,
        writer: &mut dyn MultiWrite,
        is_seqpacket: bool,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, Vec<ControlMessage>)> {
        Self::try_read_endpoint(&self.inner, writer, is_seqpacket, flags)
    }

    pub(super) fn try_write(
        &self,
        reader: &mut dyn MultiRead,
        aux_data: &mut AuxiliaryData,
        is_seqpacket: bool,
    ) -> Result<usize> {
        Self::try_write_endpoint(&self.inner, reader, aux_data, is_seqpacket)
    }

    pub(super) fn check_full_io_events(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        let is_read_shutdown = self.inner.is_peer_shutdown();
        let is_write_shutdown = self.inner.is_shutdown();
        if is_read_shutdown {
            events |= IoEvents::RDHUP | IoEvents::IN;
            if is_write_shutdown {
                events |= IoEvents::HUP;
            }
        }
        if is_write_shutdown {
            events |= IoEvents::OUT;
        }
        let this_end = self.inner.this_end();
        if !this_end.reader_rb.is_empty() {
            events |= IoEvents::IN;
        }
        if !this_end.writer_rb.is_full() {
            events |= IoEvents::OUT;
        }
        events
    }

    fn try_read_endpoint(
        inner: &Endpoint<Inner>,
        writer: &mut dyn MultiWrite,
        is_seqpacket: bool,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, Vec<ControlMessage>)> {
        let is_empty = writer.is_empty();
        let this_end = inner.this_end();
        let peer_end = inner.peer_end();
        if is_empty && !is_seqpacket {
            if this_end.reader_rb.is_empty() {
                return_errno_with_message!(Errno::EAGAIN, "the channel is empty");
            }
            return Ok((RecvOutput::new_for_stream(0), Vec::new()));
        }

        let is_pass_cred = this_end.is_pass_cred.load(Ordering::Relaxed);
        // Lock-free empty fast fail before acquiring `this_end.reader` Mutex.
        if !peer_end.has_aux.load(Ordering::Acquire)
            && this_end.reader_rb.is_empty()
            && !inner.is_peer_shutdown()
        {
            return_errno_with_message!(Errno::EAGAIN, "the channel is empty");
        }

        let mut reader = this_end.reader.lock();
        // `reader.len()` is an `Acquire` operation. So it can guarantee that the `has_aux`
        // check below sees the up-to-date value.
        let no_aux_len = reader.len();

        let behavior = flags.receive_behavior();

        // Fast path: There are no auxiliary data to receive.
        if !peer_end.has_aux.load(Ordering::Relaxed) {
            if no_aux_len == 0 {
                drop(reader);
                let read_len = inner.read_with(|| Ok(0))?;
                let ctrl_msgs = if is_pass_cred {
                    AuxiliaryData::default().generate_control(behavior, is_pass_cred)
                } else {
                    Vec::new()
                };
                return Ok((RecvOutput::new_for_stream(read_len), ctrl_msgs));
            }
            let was_full = reader.is_full();
            let read_len = inner.read_with(|| {
                let head = reader.head();
                let copy_range = head..head + Wrapping(no_aux_len);
                reader.ring_buffer().pick_fallible(copy_range, writer)
            })?;
            if behavior.will_consume_data() {
                reader.commit_read(read_len);
                let became_empty = reader.is_empty();
                drop(reader);
                if read_len > 0 {
                    inner.notify_read_state(was_full, became_empty);
                }
            } else {
                drop(reader);
            }

            let ctrl_msgs = if is_pass_cred {
                AuxiliaryData::default().generate_control(behavior, is_pass_cred)
            } else {
                Vec::new()
            };
            return Ok((RecvOutput::new_for_stream(read_len), ctrl_msgs));
        }

        let mut all_aux = peer_end.all_aux.lock();
        let mut aux_pos = 0;

        let read_base = reader.head();
        let mut read_tot_len = 0;
        let mut trunc_len = 0;

        loop {
            let read_start = read_base + Wrapping(read_tot_len);
            let (aux_len, aux_front) = if let Some(front) = all_aux.get(aux_pos) {
                if front.start == read_start {
                    ((front.end - read_start).0, Some(front))
                } else {
                    ((front.start - read_start).0, None)
                }
            } else {
                ((reader.tail() - read_start).0, None)
            };

            // Unless the auxiliary data we have already received is a subset of the current
            // auxiliary data, we cannot receive additional bytes.
            if read_tot_len > 0 {
                let is_subset = match (aux_pos.checked_sub(1), aux_front.as_ref()) {
                    (Some(prev_pos), Some(front)) => {
                        let prev = all_aux.get(prev_pos).unwrap();
                        prev.data.is_subset_of(&front.data, is_pass_cred)
                    }
                    (Some(prev_pos), None) => {
                        let prev = all_aux.get(prev_pos).unwrap();
                        prev.data
                            .is_subset_of(&AuxiliaryData::default(), is_pass_cred)
                    }
                    (None, Some(front)) => {
                        AuxiliaryData::default().is_subset_of(&front.data, is_pass_cred)
                    }
                    (None, None) => true,
                };
                if !is_subset {
                    break;
                }
            }

            // Read the payload bytes of the current auxiliary data.
            let read_res = if !is_empty && (aux_len > 0 || aux_front.is_none()) {
                inner.read_with(|| {
                    let copy_range = read_start..read_start + Wrapping(aux_len);
                    reader.ring_buffer().pick_fallible(copy_range, writer)
                })
            } else {
                Ok(0)
            };
            let read_len = match read_res {
                Ok(read_len) => read_len,
                Err(_) if read_tot_len > 0 => break,
                Err(err) => return Err(err),
            };

            read_tot_len += read_len;
            if aux_front.is_some() {
                aux_pos += 1;
            }

            // Record the current auxiliary data. Break if the read is incomplete or this is a
            // `SOCK_SEQPACKET` socket.
            if is_seqpacket {
                if read_len < aux_len {
                    warn!("setting MSG_TRUNC is not supported");
                    trunc_len = aux_len - read_len;
                }
                break;
            } else if read_len < aux_len {
                break;
            }
        }

        // Consume the payload bytes that we've read.
        if behavior.will_consume_data() {
            let consume_tot_len = read_tot_len + trunc_len;
            reader.commit_read(consume_tot_len);
            if consume_tot_len > 0 {
                inner.notify_read();
            }
        }
        drop(reader);

        // Consume the auxiliary data that we've read. Any committed ownership edge is detached
        // while `all_aux` is still the queue linearization lock, but queued file arcs are moved
        // out and dropped only after the lock is released. `MSG_PEEK` clones the files and leaves
        // both the queue entry and its committed edges untouched.
        let mut drained_aux = VecDeque::new();
        let ctrl_msgs = if aux_pos >= 1 {
            let consumed_aux_pos = aux_pos - 1;
            let aux_data = all_aux.get_mut(consumed_aux_pos).unwrap();
            debug_assert!((aux_data.start - read_base).0 <= read_tot_len);

            if behavior.will_consume_data() {
                // The queue stops owning the passed files at this point. Detach the graph edge
                // before `generate_control` transfers those strong references to the receiver.
                aux_data.detach_committed_edges();
            }
            let ctrl_msgs = aux_data.data.generate_control(behavior, is_pass_cred);
            if behavior.will_consume_data() {
                for queued in all_aux.iter_mut().take(consumed_aux_pos) {
                    queued.detach_committed_edges();
                }
                drained_aux.extend(all_aux.drain(..consumed_aux_pos));

                let consume_len = read_tot_len + trunc_len;
                if (all_aux.front().unwrap().end - read_base).0 <= consume_len {
                    drained_aux.push_back(all_aux.pop_front().unwrap());
                } else {
                    all_aux.front_mut().unwrap().start = read_base + Wrapping(consume_len);
                }
                peer_end
                    .has_aux
                    .store(!all_aux.is_empty(), Ordering::Relaxed);
            }
            ctrl_msgs
        } else {
            let mut default_aux_data = AuxiliaryData::default();
            default_aux_data.generate_control(behavior, is_pass_cred)
        };
        drop(all_aux);
        drop(drained_aux);

        debug_assert!(is_seqpacket || read_tot_len != 0);
        let output = if is_seqpacket {
            let message_len = read_tot_len + trunc_len;
            RecvOutput::new_for_packet(flags, read_tot_len, message_len)
        } else {
            RecvOutput::new_for_stream(read_tot_len)
        };

        Ok((output, ctrl_msgs))
    }

    fn try_write_endpoint(
        inner: &Endpoint<Inner>,
        reader: &mut dyn MultiRead,
        aux_data: &mut AuxiliaryData,
        is_seqpacket: bool,
    ) -> Result<usize> {
        let is_empty = reader.is_empty();
        if is_empty {
            if inner.is_shutdown() {
                return_errno_with_message!(Errno::EPIPE, "the channel is shut down");
            }
            if !is_seqpacket {
                return Ok(0);
            }
        }

        if is_seqpacket && reader.sum_lens() >= UNIX_STREAM_DEFAULT_BUF_SIZE {
            return_errno_with_message!(Errno::EMSGSIZE, "the message is too large");
        }

        let this_end = inner.this_end();
        let need_pass_cred = this_end.is_pass_cred.load(Ordering::Relaxed)
            || inner.peer_end().is_pass_cred.load(Ordering::Relaxed);

        // Fast path: There are no auxiliary data to transmit.
        if aux_data.is_empty() && !is_seqpacket && !need_pass_cred {
            let mut became_full = false;
            let mut writer = this_end.writer.lock();
            let write_len = inner.write_with(|| {
                let res = writer.write_fallible(reader);
                became_full = writer.is_full();
                res
            })?;
            drop(writer);
            inner.notify_write_state(became_full);
            return Ok(write_len);
        }

        let mut all_aux = this_end.all_aux.lock();

        if aux_data.has_unsupported_file() {
            return_errno_with_message!(
                Errno::EPERM,
                "SCM_RIGHTS contains a file container unsupported by B1"
            );
        }
        if aux_data.has_datagram_socket_pending_slice6() {
            // Slice 3 models datagram socket-to-queue ownership, but datagram queues do not gain
            // committed queue-to-passed-socket edges until Slice 6. Accepting a datagram FD here
            // could therefore miss a cross-protocol cycle through an already queued SCM_RIGHTS
            // file. Keep this class closed until both protocol graphs are complete.
            return_errno_with_message!(
                Errno::EPERM,
                "SCM_RIGHTS datagram sockets require Slice 6 ownership tracking"
            );
        }
        let reserved_edges = if aux_data.passed_sockets().is_empty() {
            None
        } else {
            Some(
                ReservedEdges::try_new(&this_end.storage_node, aux_data.passed_sockets())
                    .map_err(map_reservation_error)?,
            )
        };

        // No matter we succeed later or not, set the flag first to ensure that the auxiliary
        // data are always visible to `try_recv`.
        this_end.has_aux.store(true, Ordering::Relaxed);

        // Write the payload bytes.
        let (write_start, write_res) = if !is_empty {
            let mut writer = this_end.writer.lock();
            let write_start = writer.tail();
            let write_res = inner.write_with(move || {
                if is_seqpacket && writer.free_len() < reader.sum_lens() {
                    return Ok(0);
                }
                writer.write_fallible(reader)
            });
            (write_start, write_res)
        } else {
            (this_end.writer.lock().tail(), Ok(0))
        };
        let allow_zero_len = is_empty && is_seqpacket;
        let (write_len, committed_edges) =
            match finalize_scm_write(reserved_edges, write_res, allow_zero_len) {
                Ok(result) => result,
                Err(err) => {
                    this_end
                        .has_aux
                        .store(!all_aux.is_empty(), Ordering::Relaxed);
                    return Err(err);
                }
            };

        if need_pass_cred {
            aux_data.fill_cred();
        }

        // Store the auxiliary data.
        let aux_range = RangedAuxiliaryData {
            committed_edges,
            data: core::mem::take(aux_data),
            start: write_start,
            end: write_start + Wrapping(write_len),
        };
        all_aux.push_back(aux_range);

        inner.notify_write();

        Ok(write_len)
    }
}

impl Connected {
    pub(super) fn try_write(
        &self,
        reader: &mut dyn MultiRead,
        aux_data: &mut AuxiliaryData,
        is_seqpacket: bool,
    ) -> Result<usize> {
        ConnectedHandle::try_write_endpoint(&self.inner, reader, aux_data, is_seqpacket)
    }

    pub(super) fn shutdown(&self, cmd: SockShutdownCmd) {
        if cmd.shut_read() {
            self.inner.peer_shutdown();
        }

        if cmd.shut_write() {
            self.inner.shutdown();
        }
    }

    pub(super) fn is_read_shutdown(&self) -> bool {
        self.inner.is_peer_shutdown()
    }

    pub(super) fn is_write_shutdown(&self) -> bool {
        self.inner.is_shutdown()
    }

    pub(super) fn set_pass_cred(&self, is_pass_cred: bool) {
        self.inner
            .this_end()
            .is_pass_cred
            .store(is_pass_cred, Ordering::Relaxed);
    }

    pub(super) fn is_pass_cred(&self) -> bool {
        self.inner.this_end().is_pass_cred.load(Ordering::Relaxed)
    }

    pub(super) fn check_io_events(&self) -> IoEvents {
        let this_end = self.inner.this_end();
        let mut events = IoEvents::empty();

        if !this_end.reader_rb.is_empty() {
            events |= IoEvents::IN;
        }

        if !this_end.writer_rb.is_full() {
            events |= IoEvents::OUT;
        }

        events
    }

    pub(super) fn cloned_pollee(&self) -> Pollee {
        self.inner.this_end().state.cloned_pollee()
    }

    pub(super) fn peer_cred(&self) -> &SocketCred {
        &self.inner.peer_end().cred
    }

    #[cfg(ktest)]
    pub(super) fn storage_node(&self) -> StreamStorageNode {
        self.inner.this_end().storage_node.clone()
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        // Auxiliary data sent by the peer is owned by `peer_end().all_aux`. Drain it before the
        // endpoint and its graph ownership edge disappear, and never run file destructors while
        // holding the queue's spin lock.
        let queued_aux = {
            let peer_end = self.inner.peer_end();
            let mut all_aux = peer_end.all_aux.lock();
            peer_end.has_aux.store(false, Ordering::Relaxed);
            for aux in all_aux.iter_mut() {
                // Keep `all_aux -> scm_graph` as the close linearization order. Detaching after
                // taking the queue would expose a false-cycle window to concurrent reservations.
                aux.detach_committed_edges();
            }
            core::mem::take(&mut *all_aux)
        };
        drop(queued_aux);

        self.inner.shutdown();
        self.inner.peer_shutdown();
        drop(self.owner_edge.take());
    }
}

struct Inner {
    addr: Once<UnixSocketAddr>,
    state: EndpointState,
    reader_rb: Arc<RingBuffer<u8>>,
    writer_rb: Arc<RingBuffer<u8>>,
    // Lock order: `reader` -> `all_aux` & `all_aux` -> `writer`
    reader: Mutex<RbConsumer<u8>>,
    writer: Mutex<RbProducer<u8>>,
    all_aux: Mutex<VecDeque<RangedAuxiliaryData>>,
    has_aux: AtomicBool,
    is_pass_cred: AtomicBool,
    cred: SocketCred,
    storage_node: StreamStorageNode,
}

impl AsRef<EndpointState> for Inner {
    fn as_ref(&self) -> &EndpointState {
        &self.state
    }
}

struct RangedAuxiliaryData {
    committed_edges: Option<CommittedEdges>,
    data: AuxiliaryData,
    start: Wrapping<usize>, // inclusive
    end: Wrapping<usize>,   // exclusive
}

impl RangedAuxiliaryData {
    fn detach_committed_edges(&mut self) {
        if let Some(edges) = self.committed_edges.take() {
            edges.detach();
        }
    }
}

fn finalize_scm_write(
    reserved_edges: Option<ReservedEdges>,
    write_res: Result<usize>,
    allow_zero_len: bool,
) -> Result<(usize, Option<CommittedEdges>)> {
    let write_len = write_res?;
    if write_len == 0 && !allow_zero_len {
        return_errno_with_message!(Errno::EAGAIN, "the channel has no space for this packet");
    }
    let committed_edges = reserved_edges.map(ReservedEdges::commit);
    Ok((write_len, committed_edges))
}

fn map_reservation_error(error: ReservationError) -> Error {
    match error {
        ReservationError::Cycle => {
            Error::with_message(Errno::EPERM, "SCM_RIGHTS would create an ownership cycle")
        }
        ReservationError::MultiplicityOverflow => Error::with_message(
            Errno::EPERM,
            "SCM_RIGHTS ownership multiplicity cannot be represented",
        ),
    }
}

pub(in crate::net) const UNIX_STREAM_DEFAULT_BUF_SIZE: usize = 262_144;

#[cfg(ktest)]
mod test {
    use aster_rights::ReadDupOp;
    use ostd::prelude::ktest;

    use super::*;
    use crate::net::socket::unix::scm_graph::{
        DatagramQueueNode, SocketNode, StreamBacklogNode, committed_edge_count,
        permanent_edge_count, reserved_edge_count,
    };

    #[ktest]
    fn stream_scm_commit_peek_consume_and_duplicate_multiplicity() {
        let (first, second) = new_pair();
        let storage = first.storage_node();
        let passed = SocketNode::new();
        let mut aux = AuxiliaryData::new_test_scm(vec![passed.clone(), passed.clone()], false);
        let mut payload = VmReader::from(b"x".as_slice()).to_fallible();

        assert_eq!(first.try_write(&mut payload, &mut aux, false).unwrap(), 1);
        assert_eq!(committed_edge_count(&storage, &passed), 2);

        let mut peek_byte = [0u8; 1];
        let mut peek_writer = VmWriter::from(peek_byte.as_mut_slice()).to_fallible();
        second
            .try_read(&mut peek_writer, false, RecvFlags::MSG_PEEK)
            .unwrap();
        assert_eq!(committed_edge_count(&storage, &passed), 2);

        let mut recv_byte = [0u8; 1];
        let mut recv_writer = VmWriter::from(recv_byte.as_mut_slice()).to_fallible();
        second
            .try_read(&mut recv_writer, false, RecvFlags::empty())
            .unwrap();
        assert_eq!(recv_byte, *b"x");
        assert_eq!(committed_edge_count(&storage, &passed), 0);
    }

    #[ktest]
    fn stream_scm_full_buffer_rolls_back_then_retry_commits() {
        let (first, second) = new_pair();
        let storage = first.storage_node();
        let passed = SocketNode::new();

        let full_payload = vec![0u8; UNIX_STREAM_DEFAULT_BUF_SIZE];
        let mut full_reader = VmReader::from(full_payload.as_slice()).to_fallible();
        assert_eq!(
            first
                .try_write(&mut full_reader, &mut AuxiliaryData::default(), false)
                .unwrap(),
            UNIX_STREAM_DEFAULT_BUF_SIZE
        );

        let mut aux = AuxiliaryData::new_test_scm(vec![passed.clone()], false);
        let mut blocked_payload = VmReader::from(b"b".as_slice()).to_fallible();
        let error = first
            .try_write(&mut blocked_payload, &mut aux, false)
            .err()
            .unwrap();
        assert_eq!(error.error(), Errno::EAGAIN);
        assert_eq!(reserved_edge_count(&storage, &passed), 0);
        assert_eq!(committed_edge_count(&storage, &passed), 0);
        assert_eq!(aux.passed_sockets().len(), 1);

        let mut released_byte = [0u8; 1];
        let mut release_writer = VmWriter::from(released_byte.as_mut_slice()).to_fallible();
        second
            .try_read(&mut release_writer, false, RecvFlags::empty())
            .unwrap();

        assert_eq!(
            first
                .try_write(&mut blocked_payload, &mut aux, false)
                .unwrap(),
            1
        );
        assert_eq!(reserved_edge_count(&storage, &passed), 0);
        assert_eq!(committed_edge_count(&storage, &passed), 1);

        // The stream retry filled the one byte that the receiver released. A non-empty
        // seqpacket must now roll its reservation back and report EAGAIN, not commit a zero-range
        // control message.
        let mut seqpacket_aux = AuxiliaryData::new_test_scm(vec![passed.clone()], false);
        let mut seqpacket_payload = VmReader::from(b"s".as_slice()).to_fallible();
        let error = first
            .try_write(&mut seqpacket_payload, &mut seqpacket_aux, true)
            .err()
            .unwrap();
        assert_eq!(error.error(), Errno::EAGAIN);
        assert_eq!(reserved_edge_count(&storage, &passed), 0);
        assert_eq!(committed_edge_count(&storage, &passed), 1);
        assert_eq!(seqpacket_aux.passed_sockets().len(), 1);

        drop(second);
        assert_eq!(committed_edge_count(&storage, &passed), 0);
    }

    #[ktest]
    fn stream_scm_efault_rolls_back_and_empty_stream_does_not_reserve() {
        let (first, _second) = new_pair();
        let storage = first.storage_node();
        let passed = SocketNode::new();

        let reservation = ReservedEdges::try_new(&storage, &[passed.clone()]).unwrap();
        assert_eq!(reserved_edge_count(&storage, &passed), 1);
        let error = finalize_scm_write(
            Some(reservation),
            Err(Error::with_message(
                Errno::EFAULT,
                "synthetic user-copy fault",
            )),
            false,
        )
        .err()
        .unwrap();
        assert_eq!(error.error(), Errno::EFAULT);
        assert_eq!(reserved_edge_count(&storage, &passed), 0);
        assert_eq!(committed_edge_count(&storage, &passed), 0);

        let mut aux = AuxiliaryData::new_test_scm(vec![passed.clone()], false);
        let mut empty = VmReader::from(b"".as_slice()).to_fallible();
        assert_eq!(first.try_write(&mut empty, &mut aux, false).unwrap(), 0);
        assert_eq!(reserved_edge_count(&storage, &passed), 0);
        assert_eq!(committed_edge_count(&storage, &passed), 0);
        assert_eq!(aux.passed_sockets().len(), 1);

        assert_eq!(first.try_write(&mut empty, &mut aux, true).unwrap(), 0);
        assert_eq!(reserved_edge_count(&storage, &passed), 0);
        assert_eq!(committed_edge_count(&storage, &passed), 1);
        drop(_second);
        assert_eq!(committed_edge_count(&storage, &passed), 0);
    }

    #[ktest]
    fn stream_scm_rejects_cycles_and_unsupported_containers() {
        let (mut first, _second) = new_pair();
        let storage = first.storage_node();
        let passed = SocketNode::new();
        first.attach_owner(&passed);

        let mut cyclic_aux = AuxiliaryData::new_test_scm(vec![passed.clone()], false);
        let mut payload = VmReader::from(b"c".as_slice()).to_fallible();
        let error = first
            .try_write(&mut payload, &mut cyclic_aux, false)
            .err()
            .unwrap();
        assert_eq!(error.error(), Errno::EPERM);
        assert_eq!(reserved_edge_count(&storage, &passed), 0);

        // Slice 3 records `datagram_socket -> queue`, but the queue's existing SCM ownership of
        // this stream socket is intentionally untracked until Slice 6. Consequently the raw
        // graph cannot see the real T -> D -> Q --missing--> S -> T cycle and would accept T -> D.
        // Slice 5 closes that incompleteness at the stream protocol policy instead.
        let datagram = SocketNode::new();
        let datagram_queue = DatagramQueueNode::new();
        let _datagram_owner = PermanentEdge::new(&datagram, &datagram_queue).unwrap();
        let incomplete_graph_reservation =
            ReservedEdges::try_new(&storage, &[datagram.clone()]).unwrap();
        incomplete_graph_reservation.rollback();

        let mut datagram_aux = AuxiliaryData::new_test_datagram_scm(datagram.clone());
        let mut payload = VmReader::from(b"d".as_slice()).to_fallible();
        let error = first
            .try_write(&mut payload, &mut datagram_aux, false)
            .err()
            .unwrap();
        assert_eq!(error.error(), Errno::EPERM);
        assert_eq!(reserved_edge_count(&storage, &datagram), 0);

        let mut unsupported = AuxiliaryData::new_test_scm(Vec::new(), true);
        let mut payload = VmReader::from(b"u".as_slice()).to_fallible();
        let error = first
            .try_write(&mut payload, &mut unsupported, false)
            .err()
            .unwrap();
        assert_eq!(error.error(), Errno::EPERM);
    }

    #[ktest]
    fn socketpair_storage_has_exact_owners_and_releases_them() {
        let (mut first, mut second) = new_pair();
        let first_socket = SocketNode::new();
        let second_socket = SocketNode::new();
        let storage = first.storage_node();
        let weak_storage = storage.downgrade();

        first.attach_owner(&first_socket);
        second.attach_owner(&second_socket);
        assert_eq!(permanent_edge_count(&first_socket, &storage), 1);
        assert_eq!(permanent_edge_count(&second_socket, &storage), 1);

        drop(first);
        assert_eq!(permanent_edge_count(&first_socket, &storage), 0);
        assert_eq!(permanent_edge_count(&second_socket, &storage), 1);
        drop(second);
        assert_eq!(permanent_edge_count(&second_socket, &storage), 0);

        assert!(weak_storage.is_alive());
        drop(storage);
        assert!(!weak_storage.is_alive());
    }

    #[ktest]
    fn accept_owner_transfer_adds_before_removing_backlog_edge() {
        let (mut client, mut server) = new_pair();
        let client_socket = SocketNode::new();
        let backlog = StreamBacklogNode::new();
        let accepted_socket = SocketNode::new();
        let storage = server.storage_node();

        client.attach_owner(&client_socket);
        server.attach_owner(&backlog);
        assert_eq!(permanent_edge_count(&backlog, &storage), 1);

        server.replace_owner(&accepted_socket);
        assert_eq!(permanent_edge_count(&backlog, &storage), 0);
        assert_eq!(permanent_edge_count(&accepted_socket, &storage), 1);
        drop(server);
        assert_eq!(permanent_edge_count(&accepted_socket, &storage), 0);
        drop(client);
    }

    #[ktest]
    fn dropping_one_endpoint_drains_only_its_receive_direction() {
        let (first, second) = new_pair();
        push_empty_aux(first.inner.peer_end());
        push_empty_aux(first.inner.this_end());
        assert_eq!(second.inner.this_end().all_aux.lock().len(), 1);
        assert_eq!(second.inner.peer_end().all_aux.lock().len(), 1);

        drop(first);
        assert!(second.inner.this_end().all_aux.lock().is_empty());
        assert_eq!(second.inner.peer_end().all_aux.lock().len(), 1);
        drop(second);
    }

    fn new_pair() -> (Connected, Connected) {
        let cred = SocketCred::<ReadDupOp>::new_test_root();
        Connected::new_pair(
            None,
            None,
            EndpointState::default(),
            EndpointState::default(),
            cred.dup().restrict(),
            cred.restrict(),
        )
    }

    fn push_empty_aux(inner: &Inner) {
        inner.all_aux.lock().push_back(RangedAuxiliaryData {
            committed_edges: None,
            data: AuxiliaryData::default(),
            start: Wrapping(0),
            end: Wrapping(0),
        });
        inner.has_aux.store(true, Ordering::Relaxed);
    }
}
