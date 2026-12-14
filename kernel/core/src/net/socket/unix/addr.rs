// SPDX-License-Identifier: MPL-2.0

use keyable_arc::KeyableArc;

use super::ns::{self, AbstractHandle};
use crate::{
    fs::vfs::{inode::Inode, path::Path},
    net::socket::util::SocketAddr,
    prelude::*,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UnixSocketAddr {
    Unnamed,
    Path(Arc<CStr>),
    Abstract(Arc<[u8]>),
}

impl UnixSocketAddr {
    pub(super) fn bind(
        self,
        net_ns: &crate::net::net_ns::NetNamespace,
    ) -> Result<UnixSocketAddrBound> {
        let bound = match self {
            Self::Unnamed => {
                UnixSocketAddrBound::Abstract(net_ns.unix_abstract_names.alloc_ephemeral()?)
            }
            Self::Path(path_name) => {
                let path = ns::create_socket_file(&path_name.to_string_lossy())?;
                UnixSocketAddrBound::Path(path_name, path)
            }
            Self::Abstract(name) => {
                UnixSocketAddrBound::Abstract(net_ns.unix_abstract_names.create(name)?)
            }
        };

        Ok(bound)
    }

    pub(super) fn bind_unnamed(&self) -> Result<()> {
        if matches!(self, UnixSocketAddr::Unnamed) {
            Ok(())
        } else {
            Err(errno!(EINVAL, "the socket is already bound"))
        }
    }

    pub(super) fn connect(
        &self,
        net_ns: &crate::net::net_ns::NetNamespace,
    ) -> Result<UnixSocketAddrKey> {
        let bound = match self {
            Self::Unnamed => {
                return Err(errno!(
                    EINVAL,
                    "the unnamed UNIX domain socket address is not valid for connecting"
                ));
            }
            Self::Path(path) => UnixSocketAddrKey::Path(KeyableArc::from(
                ns::lookup_socket_file(&path.to_string_lossy())?
                    .inode()
                    .clone(),
            )),
            Self::Abstract(name) => UnixSocketAddrKey::Abstract(KeyableArc::from(
                net_ns.unix_abstract_names.lookup(name)?,
            )),
        };

        Ok(bound)
    }
}

impl TryFrom<SocketAddr> for UnixSocketAddr {
    type Error = Error;

    fn try_from(value: SocketAddr) -> Result<Self> {
        match value {
            SocketAddr::Unix(unix_socket_addr) => Ok(unix_socket_addr),
            _ => Err(errno!(
                EINVAL,
                "the socket address is not a valid UNIX domain socket address"
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum UnixSocketAddrBound {
    Path(Arc<CStr>, Path),
    Abstract(Arc<AbstractHandle>),
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum UnixSocketAddrKey {
    Path(KeyableArc<dyn Inode>),
    Abstract(KeyableArc<AbstractHandle>),
}

impl UnixSocketAddrBound {
    pub(super) fn to_key(&self) -> UnixSocketAddrKey {
        match self {
            Self::Path(_, path) => UnixSocketAddrKey::Path(KeyableArc::from(path.inode().clone())),
            Self::Abstract(handle) => UnixSocketAddrKey::Abstract(KeyableArc::from(handle.clone())),
        }
    }
}

impl From<UnixSocketAddrBound> for UnixSocketAddr {
    fn from(value: UnixSocketAddrBound) -> Self {
        match value {
            UnixSocketAddrBound::Path(path, _) => Self::Path(path),
            UnixSocketAddrBound::Abstract(name) => Self::Abstract(name.name()),
        }
    }
}

impl From<Option<UnixSocketAddrBound>> for UnixSocketAddr {
    fn from(value: Option<UnixSocketAddrBound>) -> Self {
        match value {
            Some(addr) => addr.into(),
            None => Self::Unnamed,
        }
    }
}

impl<T: Into<UnixSocketAddr>> From<T> for SocketAddr {
    fn from(value: T) -> Self {
        SocketAddr::Unix(value.into())
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;
    use crate::{net::net_ns::NetNamespace, process::UserNamespace};

    fn child() -> Arc<NetNamespace> {
        crate::time::clocks::init_for_ktest();
        NetNamespace::new_child(UserNamespace::get_init_singleton().clone())
    }

    #[ktest]
    fn abstract_addresses_are_local_to_the_network_namespace() {
        let first = child();
        let second = child();
        let addr = UnixSocketAddr::Abstract(Arc::from(&b"editor\0test"[..]));
        let bound = addr.clone().bind(&first).unwrap();
        assert_eq!(
            addr.connect(&second).unwrap_err().error(),
            Errno::ECONNREFUSED
        );
        assert_eq!(
            addr.clone().bind(&first).unwrap_err().error(),
            Errno::EADDRINUSE
        );
        let other = addr.clone().bind(&second).unwrap();

        assert_eq!(addr.connect(&first).unwrap(), bound.to_key());
        assert_eq!(addr.connect(&second).unwrap(), other.to_key());
        assert_ne!(bound.to_key(), other.to_key());

        drop(bound);
        assert_eq!(
            addr.connect(&first).unwrap_err().error(),
            Errno::ECONNREFUSED
        );
        let rebound = addr.clone().bind(&first).unwrap();
        assert_ne!(rebound.to_key(), other.to_key());
        assert_eq!(addr.connect(&second).unwrap(), other.to_key());
    }

    #[ktest]
    fn autobound_addresses_do_not_keep_the_name_table_alive() {
        let first = child();
        let second = child();
        let weak_first = Arc::downgrade(&first.unix_abstract_names);
        let bound = UnixSocketAddr::Unnamed.bind(&first).unwrap();
        let address = UnixSocketAddr::from(bound.clone());
        assert_eq!(address.connect(&first).unwrap(), bound.to_key());
        assert_eq!(
            address.connect(&second).unwrap_err().error(),
            Errno::ECONNREFUSED
        );
        let other = address.clone().bind(&second).unwrap();
        drop(first);
        assert!(weak_first.upgrade().is_none());
        drop(bound);
        assert_eq!(address.connect(&second).unwrap(), other.to_key());
    }
}
