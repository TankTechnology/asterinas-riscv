// SPDX-License-Identifier: MPL-2.0

//! Safe-Rust Linux Landlock LSM implementation (ABI v1–v4).
//!
//! Supports filesystem path-beneath rules (`LANDLOCK_RULE_PATH_BENEATH`) and
//! TCP port rules (`LANDLOCK_RULE_NET_PORT`), stackable immutable domains
//! inherited across `fork()`/`execve()`, and lock-free RCU fast-path checks.

use alloc::{string::String, vec::Vec};

use crate::{net::socket::util::SocketAddr, prelude::*};

/// Highest supported Landlock ABI version (v4: FS + TCP net port rules).
pub(crate) const LANDLOCK_ABI_VERSION: usize = 4;

// --- `landlock_create_ruleset` flags ---
pub(crate) const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;

// --- `landlock_add_rule` rule types ---
pub(crate) const LANDLOCK_RULE_PATH_BENEATH: u64 = 1;
pub(crate) const LANDLOCK_RULE_NET_PORT: u64 = 2;

// --- Filesystem access rights (ABI v1–v3) ---
pub(crate) const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub(crate) const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub(crate) const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub(crate) const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub(crate) const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub(crate) const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub(crate) const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub(crate) const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub(crate) const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub(crate) const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub(crate) const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub(crate) const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub(crate) const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub(crate) const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
pub(crate) const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

pub(crate) const LANDLOCK_ACCESS_FS_MASK: u64 = (1 << 15) - 1;

// --- Network access rights (ABI v4) ---
pub(crate) const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1 << 0;
pub(crate) const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;
pub(crate) const LANDLOCK_ACCESS_NET_MASK: u64 = (1 << 2) - 1;

const MAX_RULES_PER_LAYER: usize = 256;
const MAX_STACKED_LAYERS: usize = 16;

/// Mutable ruleset builder backed by a `LandlockRulesetFile` descriptor.
#[derive(Clone, Debug)]
pub(crate) struct LandlockRulesetData {
    pub(crate) handled_access_fs: u64,
    pub(crate) handled_access_net: u64,
    pub(crate) path_rules: Vec<(String, u64)>,
    pub(crate) net_rules: Vec<(u16, u64)>,
}

impl LandlockRulesetData {
    pub(crate) fn new(handled_access_fs: u64, handled_access_net: u64) -> Result<Self> {
        if (handled_access_fs & !LANDLOCK_ACCESS_FS_MASK) != 0
            || (handled_access_net & !LANDLOCK_ACCESS_NET_MASK) != 0
        {
            return Err(errno!(EINVAL, "unsupported Landlock access rights"));
        }
        if handled_access_fs == 0 && handled_access_net == 0 {
            return Err(errno!(
                ENOMSG,
                "Landlock ruleset must handle at least one access right"
            ));
        }
        Ok(Self {
            handled_access_fs,
            handled_access_net,
            path_rules: Vec::new(),
            net_rules: Vec::new(),
        })
    }

    pub(crate) fn add_path_rule(&mut self, abs_path: String, allowed_access: u64) -> Result<()> {
        if allowed_access == 0 {
            return Err(errno!(
                ENOMSG,
                "Landlock rule allowed_access must be non-zero"
            ));
        }
        if (allowed_access & !self.handled_access_fs) != 0 {
            return Err(errno!(
                EINVAL,
                "Landlock rule allowed_access exceeds ruleset handled_access_fs"
            ));
        }
        if self.path_rules.len() >= MAX_RULES_PER_LAYER {
            return Err(errno!(E2BIG, "too many Landlock path rules"));
        }
        let normalized = normalize_prefix(&abs_path);
        if let Some((_, existing)) = self.path_rules.iter_mut().find(|(p, _)| *p == normalized) {
            *existing |= allowed_access;
        } else {
            self.path_rules.push((normalized, allowed_access));
        }
        Ok(())
    }

    pub(crate) fn add_net_port_rule(&mut self, port: u16, allowed_access: u64) -> Result<()> {
        if allowed_access == 0 {
            return Err(errno!(
                ENOMSG,
                "Landlock net rule allowed_access must be non-zero"
            ));
        }
        if (allowed_access & !self.handled_access_net) != 0 {
            return Err(errno!(
                EINVAL,
                "Landlock net rule allowed_access exceeds handled_access_net"
            ));
        }
        if self.net_rules.len() >= MAX_RULES_PER_LAYER {
            return Err(errno!(E2BIG, "too many Landlock net rules"));
        }
        if let Some((_, existing)) = self.net_rules.iter_mut().find(|(p, _)| *p == port) {
            *existing |= allowed_access;
        } else {
            self.net_rules.push((port, allowed_access));
        }
        Ok(())
    }
}

/// One immutable enforced Landlock ruleset layer.
#[derive(Clone, Debug)]
pub(crate) struct LandlockLayer {
    handled_access_fs: u64,
    handled_access_net: u64,
    path_rules: Vec<(String, u64)>,
    net_rules: Vec<(u16, u64)>,
}

impl From<LandlockRulesetData> for LandlockLayer {
    fn from(d: LandlockRulesetData) -> Self {
        Self {
            handled_access_fs: d.handled_access_fs,
            handled_access_net: d.handled_access_net,
            path_rules: d.path_rules,
            net_rules: d.net_rules,
        }
    }
}

impl LandlockLayer {
    fn check_fs(&self, abs_path: &str, requested: u64) -> bool {
        let required = requested & self.handled_access_fs;
        if required == 0 {
            return true;
        }
        let mut granted = 0u64;
        for (prefix, allowed) in &self.path_rules {
            if path_is_beneath(abs_path, prefix) {
                granted |= *allowed;
                if (required & !granted) == 0 {
                    return true;
                }
            }
        }
        (required & !granted) == 0
    }

    fn check_net_port(&self, port: u16, requested: u64) -> bool {
        let required = requested & self.handled_access_net;
        if required == 0 {
            return true;
        }
        let mut granted = 0u64;
        for (rule_port, allowed) in &self.net_rules {
            if *rule_port == port {
                granted |= *allowed;
                if (required & !granted) == 0 {
                    return true;
                }
            }
        }
        (required & !granted) == 0
    }
}

/// Immutable stacked Landlock domain attached to a process and inherited by children.
#[derive(Clone, Debug)]
pub(crate) struct LandlockDomain {
    layers: Vec<Arc<LandlockLayer>>,
}

impl LandlockDomain {
    pub(crate) fn push_layer(
        existing: Option<&Arc<Self>>,
        layer: LandlockLayer,
    ) -> Result<Arc<Self>> {
        let mut layers = existing.map_or_else(Vec::new, |d| d.layers.clone());
        if layers.len() >= MAX_STACKED_LAYERS {
            return Err(errno!(E2BIG, "Landlock domain stack limit exceeded"));
        }
        layers.push(Arc::new(layer));
        Ok(Arc::new(Self { layers }))
    }

    /// Checks whether `abs_path` is permitted for `requested` FS access bits across all stacked layers.
    pub(crate) fn check_fs(&self, abs_path: &str, requested: u64) -> Result<()> {
        for layer in &self.layers {
            if !layer.check_fs(abs_path, requested) {
                return Err(errno!(EACCES, "blocked by Asterinas Landlock FS policy"));
            }
        }
        Ok(())
    }

    /// Checks TCP `connect()` / `bind()` port rules across all stacked layers.
    pub(crate) fn check_net(&self, addr: &SocketAddr, requested: u64) -> Result<()> {
        let port = match addr {
            SocketAddr::IPv4(_, port) | SocketAddr::IPv6(_, port) => *port,
            _ => return Ok(()),
        };
        for layer in &self.layers {
            if !layer.check_net_port(port, requested) {
                return Err(errno!(EACCES, "blocked by Asterinas Landlock net policy"));
            }
        }
        Ok(())
    }
}

fn normalize_prefix(path: &str) -> String {
    if path == "/" {
        return String::from("/");
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        String::from("/")
    } else {
        String::from(trimmed)
    }
}

fn path_is_beneath(path: &str, prefix: &str) -> bool {
    if prefix == "/" {
        return path.starts_with('/');
    }
    path == prefix || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}
