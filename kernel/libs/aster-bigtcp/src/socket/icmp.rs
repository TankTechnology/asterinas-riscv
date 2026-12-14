// SPDX-License-Identifier: MPL-2.0

//! IPv4 ping datagrams. Identifiers are shared across the network namespace,
//! while outbound packets follow the route selected for each destination.

use alloc::{collections::VecDeque, sync::Arc, vec::Vec};

use aster_softirq::BottomHalfDisabled;
use ostd::sync::SpinLock;
use smoltcp::wire::{Icmpv4Message, Icmpv4Packet, Ipv4Address};

use super::{SocketEventObserver, SocketEvents};
use crate::{errors::BindError, ext::Ext, iface::Iface};

pub(crate) const MAX_PENDING: usize = 16;
pub(crate) type Echo = (Ipv4Address, Vec<u8>);

pub struct IcmpSocket<E: Ext> {
    owner: Arc<dyn Iface<E>>,
    inner: Arc<Receiver<E>>,
}

pub(crate) struct Receiver<E: Ext> {
    ident: u16,
    observer: E::UdpEventObserver,
    peer: SpinLock<Option<Ipv4Address>, BottomHalfDisabled>,
    queue: SpinLock<VecDeque<Echo>, BottomHalfDisabled>,
}

impl<E: Ext> Receiver<E> {
    pub(crate) fn deliver(&self, reply: Echo) {
        if self.peer.lock().is_some_and(|peer| peer != reply.0) {
            return;
        }
        let mut queue = self.queue.lock();
        if queue.len() < MAX_PENDING {
            queue.push_back(reply);
            drop(queue);
            self.observer.on_events(SocketEvents::CAN_RECV);
        }
    }
}

impl<E: Ext> IcmpSocket<E> {
    pub fn bind(
        owner: Arc<dyn Iface<E>>,
        ident: u16,
        observer: E::UdpEventObserver,
    ) -> Result<Self, BindError> {
        let mut table = owner.common().bindings.pings.lock();
        if table.contains_key(&ident) {
            return Err(BindError::InUse);
        }
        let inner = Arc::new(Receiver {
            ident,
            observer,
            peer: SpinLock::new(None),
            queue: SpinLock::new(VecDeque::new()),
        });
        table.insert(ident, inner.clone());
        drop(table);
        Ok(Self { owner, inner })
    }

    pub fn connect(&self, peer: Ipv4Address) {
        *self.inner.peer.lock() = Some(peer);
    }
    pub fn peer(&self) -> Option<Ipv4Address> {
        *self.inner.peer.lock()
    }
    pub fn ident(&self) -> u16 {
        self.inner.ident
    }

    /// Only complete echo requests may be queued. The caller has validated
    /// the message type and code and selected the route.
    pub fn send(&self, iface: &Arc<dyn Iface<E>>, dst: Ipv4Address, mut data: Vec<u8>) -> bool {
        if !Arc::ptr_eq(&self.owner.common().bindings, &iface.common().bindings) {
            return false;
        }
        let Ok(mut packet) = Icmpv4Packet::new_checked(&mut data[..]) else {
            return false;
        };
        if packet.msg_type() != Icmpv4Message::EchoRequest || packet.msg_code() != 0 {
            return false;
        }
        packet.set_echo_ident(self.ident());
        packet.fill_checksum();
        let mut queue = iface.common().echo_tx.lock();
        if queue.len() >= MAX_PENDING {
            return false;
        }
        queue.push_back((dst, data));
        drop(queue);
        iface.poll();
        true
    }

    pub fn can_recv(&self) -> bool {
        !self.inner.queue.lock().is_empty()
    }

    pub fn recv(&self, peek: bool) -> Option<Echo> {
        let mut queue = self.inner.queue.lock();
        if peek {
            queue.front().cloned()
        } else {
            queue.pop_front()
        }
    }
}

impl<E: Ext> Drop for IcmpSocket<E> {
    fn drop(&mut self) {
        self.owner
            .common()
            .bindings
            .pings
            .lock()
            .remove(&self.ident());
    }
}
