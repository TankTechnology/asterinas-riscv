#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Phase B: Declarative `aster-box.toml` Domain-Level Zero-Trust Policy Compiler.

Compiles human-friendly domain policies:
  allow_domains = ["api.deepseek.com", "github.com", "registry.npmjs.org"]
  deny_paths    = ["/etc/shadow", "/root/.ssh"]
  ro_paths      = ["/work/repo/.git"]
into Asterinas Safe-Rust native Agent-LSM kernel manifests (`PR_ASTER_AGENT_POLICY`),
resolving domain allowlists via trusted host DNS into live IPv4 kernel rules.
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
import tomllib
from pathlib import Path


def resolve_domains_ipv4(domains: list[str]) -> dict[str, list[str]]:
    resolved: dict[str, list[str]] = {}
    for dom in domains:
        ips: list[str] = []
        try:
            for fam, _, _, _, sockaddr in socket.getaddrinfo(dom, 443, socket.AF_INET, socket.SOCK_STREAM):
                if fam == socket.AF_INET and sockaddr[0] not in ips:
                    ips.append(sockaddr[0])
        except OSError:
            pass
        resolved[dom] = ips
    return resolved


def compile_manifest(toml_path: Path, extra_ipv4: list[str] | None = None) -> tuple[str, dict]:
    cfg = tomllib.loads(toml_path.read_text())
    deny_paths = cfg.get("deny_paths", [])
    ro_paths = cfg.get("ro_paths", [])
    allow_domains = cfg.get("allow_domains", [])
    allow_ipv4 = list(cfg.get("allow_ipv4", []))
    if extra_ipv4:
        allow_ipv4.extend(extra_ipv4)

    dns_map = resolve_domains_ipv4(allow_domains)
    all_ips: list[str] = []
    for ip in ["127.0.0.1"] + allow_ipv4:
        if ip not in all_ips:
            all_ips.append(ip)
    for ips in dns_map.values():
        for ip in ips:
            if ip not in all_ips:
                all_ips.append(ip)

    lines = ["# Compiled by aster_policy_dns.py for Asterinas Safe-Rust Agent-LSM"]
    for p in deny_paths:
        lines.append(f"deny_path={p}")
    for p in ro_paths:
        lines.append(f"ro_path={p}")
    if allow_domains or allow_ipv4:
        for ip in all_ips:
            lines.append(f"allow_ipv4={ip}")

    meta = {
        "allow_domains": dns_map,
        "compiled_ipv4_count": len(all_ips),
        "deny_paths": deny_paths,
        "ro_paths": ro_paths,
    }
    return "\n".join(lines) + "\n", meta


def main() -> int:
    ap = argparse.ArgumentParser(prog="aster-policy-dns")
    ap.add_argument("toml", type=Path)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()
    manifest, meta = compile_manifest(args.toml)
    args.out.write_text(manifest)
    print(json.dumps(meta, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
