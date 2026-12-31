// SPDX-License-Identifier: MPL-2.0

mod common;
#[expect(clippy::module_inception)]
mod iface;
mod packet_slice;
mod phy;
mod poll;
mod poll_iface;
mod port;
mod sched;
mod stats;
mod time;
mod wire;

const IFNAMESIZE: usize = 16;
pub type InterfaceName = aster_util::fixed_str::FixedCStr<IFNAMESIZE>;

pub use common::{
    BoundPort, BoundTcpPort, BoundUdpPort, InterfaceFlags, InterfaceType, SocketBindings,
};
pub use iface::Iface;
pub(crate) use packet_slice::PacketSlice;
pub use phy::{EtherIface, IpIface};
pub use poll::{Ipv4ForwardHook, register_ipv4_forward_hook, set_ipv4_forward_enabled};
pub(crate) use poll_iface::{PollKey, PollableIfaceMut};
pub use port::BindPortConfig;
pub use sched::ScheduleNextPoll;
pub(crate) use stats::IfaceStats;
pub use stats::IfaceStatsSnapshot;
