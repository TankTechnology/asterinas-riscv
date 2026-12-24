// SPDX-License-Identifier: MPL-2.0

//! Network statistics visible through `/proc/[pid]/net`.

use aster_bigtcp::wire::IpAddress;
use aster_util::printer::VmPrinter;

use super::TidDirOps;
use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::template::{
            ListedEntry, ProcDir, ProcDirOps, ProcFile, ProcFileOps, ReaddirEntry,
            visit_listed_entries,
        },
        vfs::inode::Inode,
    },
    prelude::*,
    process::posix_thread::AsPosixThread,
    thread::Thread,
};

/// The `/proc/[pid]/net` directory, also inherited by `/proc/[pid]/task/[tid]`.
pub(super) struct NetDirOps(TidDirOps);

impl NetDirOps {
    pub(super) fn new_inode(dir: &TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self(dir.clone()), parent, mkmod!(a+rx))
    }
}

impl ProcDirOps for NetDirOps {
    fn owner_thread(&self) -> Option<Arc<Thread>> {
        self.0.thread()
    }

    fn lookup_child(&self, this_dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        let parent = this_dir.this_weak().clone();
        match name {
            "dev" => Ok(DevFileOps::new_inode(self.0.clone(), parent)),
            "route" => Ok(RouteFileOps::new_inode(self.0.clone(), parent)),
            "snmp" => Ok(SummaryFileOps::new_inode(
                self.0.clone(),
                parent,
                Summary::Snmp,
            )),
            "sockstat" => Ok(SummaryFileOps::new_inode(
                self.0.clone(),
                parent,
                Summary::Ipv4,
            )),
            "sockstat6" => Ok(SummaryFileOps::new_inode(
                self.0.clone(),
                parent,
                Summary::Ipv6,
            )),
            "tcp" => Ok(TcpFileOps::new_inode(self.0.clone(), parent)),
            "udp" => Ok(UdpFileOps::new_inode(self.0.clone(), parent)),
            _ => Err(errno!(ENOENT, "the file does not exist")),
        }
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visit_fn: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(
            offset,
            [
                ListedEntry::new("dev", InodeType::File),
                ListedEntry::new("route", InodeType::File),
                ListedEntry::new("snmp", InodeType::File),
                ListedEntry::new("sockstat", InodeType::File),
                ListedEntry::new("sockstat6", InodeType::File),
                ListedEntry::new("tcp", InodeType::File),
                ListedEntry::new("udp", InodeType::File),
            ],
            visit_fn,
        )
    }
}

fn net_ns(dir: &TidDirOps) -> Result<Arc<crate::net::net_ns::NetNamespace>> {
    let thread = dir.thread().ok_or(Errno::ESRCH)?;
    let proxy = thread.as_posix_thread().unwrap().ns_proxy().lock();
    Ok(proxy.as_ref().ok_or(Errno::ESRCH)?.net_ns().clone())
}

struct DevFileOps(TidDirOps);

impl DevFileOps {
    fn new_inode(dir: TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for DevFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let ns = net_ns(&self.0)?;
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "Inter-|   Receive                                                |  Transmit"
        )?;
        writeln!(
            printer,
            " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed"
        )?;

        for (name, stats) in crate::net::iface_stats(&ns) {
            // Only packet and byte counters are tracked today. The other Linux
            // columns remain zero until their corresponding events are tracked.
            let fields = [
                stats.rx_bytes,
                stats.rx_packets,
                0,
                0,
                0,
                0,
                0,
                0,
                stats.tx_bytes,
                stats.tx_packets,
                0,
                0,
                0,
                0,
                0,
                0,
            ];
            write!(printer, "{:>6}:", name)?;
            for value in fields {
                write!(printer, " {:>8}", value)?;
            }
            writeln!(printer)?;
        }

        Ok(printer.bytes_written())
    }
}

struct RouteFileOps(TidDirOps);

impl RouteFileOps {
    fn new_inode(dir: TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for RouteFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let ns = net_ns(&self.0)?;
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "Iface\tDestination\tGateway\t\tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT"
        )?;

        for route in crate::net::ipv4_route_snapshots(&ns) {
            if route.table != 254 {
                continue;
            }
            let name = route.iface.name().as_str().unwrap_or("?");
            let destination = u32::from_le_bytes(route.dst.network().address().octets());
            let gateway = route
                .gateway
                .map(|address| u32::from_le_bytes(address.octets()))
                .unwrap_or(0);
            let mask = if route.dst.prefix_len() == 0 {
                0
            } else {
                u32::MAX << (32 - route.dst.prefix_len())
            };
            let flags = if route.gateway.is_some() {
                0x0003
            } else {
                0x0001
            };
            writeln!(
                printer,
                "{}\t{:08X}\t{:08X}\t{:04X}\t0\t0\t0\t{:08X}\t0\t0\t0",
                name, destination, gateway, flags, mask
            )?;
        }

        Ok(printer.bytes_written())
    }
}

struct TcpFileOps(TidDirOps);

impl TcpFileOps {
    fn new_inode(dir: TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for TcpFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let ns = net_ns(&self.0)?;
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
        )?;
        for (index, socket) in crate::net::tcp_socket_snapshots(&ns).iter().enumerate() {
            writeln!(
                printer,
                "{:4}: {:08X}:{:04X} {:08X}:{:04X} {:02X} 00000000:00000000 00:00000000 00000000 0 0 0",
                index,
                ipv4_hex(socket.local_address),
                socket.local_port,
                ipv4_hex(socket.remote_address),
                socket.remote_port,
                socket.state
            )?;
        }
        Ok(printer.bytes_written())
    }
}

struct UdpFileOps(TidDirOps);

impl UdpFileOps {
    fn new_inode(dir: TidDirOps, parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for UdpFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let ns = net_ns(&self.0)?;
        let mut printer = VmPrinter::new_skip(writer, offset);
        writeln!(
            printer,
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
        )?;
        for (index, socket) in crate::net::udp_socket_snapshots(&ns).iter().enumerate() {
            writeln!(
                printer,
                "{:4}: {:08X}:{:04X} {:08X}:{:04X} 07 00000000:00000000 00:00000000 00000000 0 0 0",
                index,
                ipv4_hex(socket.local_address),
                socket.local_port,
                ipv4_hex(socket.remote_address),
                socket.remote_port
            )?;
        }
        Ok(printer.bytes_written())
    }
}

fn ipv4_hex(address: IpAddress) -> u32 {
    match address {
        IpAddress::Ipv4(address) => u32::from_le_bytes(address.octets()),
        IpAddress::Ipv6(_) => 0,
    }
}

enum Summary {
    Snmp,
    Ipv4,
    Ipv6,
}

struct SummaryFileOps(TidDirOps, Summary);

impl SummaryFileOps {
    fn new_inode(dir: TidDirOps, parent: Weak<dyn Inode>, view: Summary) -> Arc<dyn Inode> {
        ProcFile::new(Self(dir, view), parent, mkmod!(a+r))
    }
}

impl ProcFileOps for SummaryFileOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let ns = net_ns(&self.0)?;
        let tcp = crate::net::tcp_socket_snapshots(&ns);
        let mut out = VmPrinter::new_skip(writer, offset);
        if matches!(self.1, Summary::Snmp) {
            // CurrEstab includes ESTABLISHED and CLOSE_WAIT. Publish only the
            // gauge we measure, with the matching SNMP column name.
            let established = tcp
                .iter()
                .filter(|s| matches!(s.state, 0x01 | 0x08))
                .count();
            writeln!(out, "Tcp: CurrEstab")?;
            writeln!(out, "Tcp: {established}")?;
            return Ok(out.bytes_written());
        }

        // The interface tables cover bound Internet sockets. Unbound and
        // non-Internet sockets are not visible in these totals.
        let udp = crate::net::udp_socket_snapshots(&ns);
        let tcp6 = tcp
            .iter()
            .filter(|s| matches!(s.local_address, IpAddress::Ipv6(_)) && s.state != 0x06)
            .count();
        let udp6 = udp
            .iter()
            .filter(|s| matches!(s.local_address, IpAddress::Ipv6(_)))
            .count();
        if matches!(self.1, Summary::Ipv6) {
            writeln!(out, "TCP6: inuse {tcp6}")?;
            writeln!(out, "UDP6: inuse {udp6}")?;
        } else {
            // Linux counts TIME_WAIT separately. alloc covers both families.
            let tw = tcp.iter().filter(|s| s.state == 0x06).count();
            let allocated = tcp.len() - tw;
            let orphan = tcp.iter().filter(|s| s.orphaned && s.state != 0x06).count();
            writeln!(out, "sockets: used {}", allocated + udp.len() - orphan)?;
            writeln!(
                out,
                "TCP: inuse {} orphan {orphan} tw {tw} alloc {allocated}",
                allocated - tcp6
            )?;
            writeln!(out, "UDP: inuse {}", udp.len() - udp6)?;
        }
        Ok(out.bytes_written())
    }
}
