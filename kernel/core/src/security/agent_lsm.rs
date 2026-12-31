// SPDX-License-Identifier: MPL-2.0

//! Safe-Rust Native Agent-LSM Zero-Trust Policy Engine.
//!
//! Enforces immutable, fork-inherited filesystem path boundaries and outbound IPv4
//! allowlists directly inside the Asterinas kernel with lock-free RCU fast paths.

use alloc::{string::String, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::{net::socket::util::SocketAddr, prelude::*};

const MAX_POLICY_BYTES: usize = 8192;
const MAX_RULES: usize = 128;

/// Immutable, monotonically latched per-sandbox security policy.
pub(crate) struct AgentPolicy {
    deny_paths: Vec<String>,
    ro_paths: Vec<String>,
    allow_ipv4: Vec<[u8; 4]>,
    blocked_fs_ops: AtomicU64,
    blocked_net_ops: AtomicU64,
}

impl AgentPolicy {
    /// Parses a newline-delimited manifest:
    /// - `deny_path=/etc/shadow`
    /// - `ro_path=/work/readonly`
    /// - `allow_ipv4=127.0.0.1`
    pub(crate) fn parse(manifest: &str) -> Result<Arc<Self>> {
        if manifest.len() > MAX_POLICY_BYTES {
            return Err(errno!(E2BIG, "agent policy manifest too large"));
        }

        let mut deny_paths = Vec::new();
        let mut ro_paths = Vec::new();
        let mut allow_ipv4 = Vec::new();
        let mut total_rules = 0usize;

        for raw_line in manifest.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            total_rules += 1;
            if total_rules > MAX_RULES {
                return Err(errno!(E2BIG, "too many agent policy rules"));
            }
            let Some((key, val)) = line.split_once('=') else {
                return Err(errno!(EINVAL, "invalid agent policy line"));
            };
            let val = val.trim();
            match key.trim() {
                "deny_path" => {
                    if !val.starts_with('/') {
                        return Err(errno!(EINVAL, "deny_path must be absolute"));
                    }
                    deny_paths.push(String::from(val.trim_end_matches('/')));
                }
                "ro_path" => {
                    if !val.starts_with('/') {
                        return Err(errno!(EINVAL, "ro_path must be absolute"));
                    }
                    ro_paths.push(String::from(val.trim_end_matches('/')));
                }
                "allow_ipv4" => {
                    let octets = parse_ipv4(val)
                        .ok_or_else(|| errno!(EINVAL, "invalid allow_ipv4 address"))?;
                    allow_ipv4.push(octets);
                }
                _ => return Err(errno!(EINVAL, "unknown agent policy directive")),
            }
        }

        Ok(Arc::new(Self {
            deny_paths,
            ro_paths,
            allow_ipv4,
            blocked_fs_ops: AtomicU64::new(0),
            blocked_net_ops: AtomicU64::new(0),
        }))
    }

    pub(crate) fn check_open(&self, abs_path: &str, is_write: bool) -> Result<()> {
        for prefix in &self.deny_paths {
            if path_matches_prefix(abs_path, prefix) {
                self.blocked_fs_ops.fetch_add(1, Ordering::Relaxed);
                return Err(errno!(EACCES, "blocked by Asterinas Agent-LSM deny_path"));
            }
        }
        if is_write {
            for prefix in &self.ro_paths {
                if path_matches_prefix(abs_path, prefix) {
                    self.blocked_fs_ops.fetch_add(1, Ordering::Relaxed);
                    return Err(errno!(EACCES, "blocked by Asterinas Agent-LSM ro_path"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check_connect(&self, addr: &SocketAddr) -> Result<()> {
        if self.allow_ipv4.is_empty() {
            return Ok(());
        }
        if let SocketAddr::IPv4(ip, _) = addr {
            let octets = ip.octets();
            if !self.allow_ipv4.contains(&octets) {
                self.blocked_net_ops.fetch_add(1, Ordering::Relaxed);
                return Err(errno!(EACCES, "blocked by Asterinas Agent-LSM allow_ipv4"));
            }
        }
        Ok(())
    }

    pub(crate) fn stats(&self) -> [u64; 2] {
        [
            self.blocked_fs_ops.load(Ordering::Relaxed),
            self.blocked_net_ops.load(Ordering::Relaxed),
        ]
    }
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return path.starts_with('/');
    }
    path == prefix
        || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut parts = s.split('.');
    let a = parts.next()?.parse::<u8>().ok()?;
    let b = parts.next()?.parse::<u8>().ok()?;
    let c = parts.next()?.parse::<u8>().ok()?;
    let d = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some([a, b, c, d])
}
