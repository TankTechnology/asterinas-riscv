#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Board-local SRUN portal login using credentials from a root-only env file."""

import http.client
import importlib.util
import ipaddress
import re
import shlex
import socket
import ssl
import subprocess
import sys
import urllib.parse
from pathlib import Path

ENV_FILE = Path("/etc/asterinas/srun-portal.env")
BOARD_LIB = Path("/usr/lib/asterinas/srun_board.py")
PORTAL_HOST = "auth.zgclab.edu.cn"
FALLBACK_PORTAL_IP = "58.206.248.10"
ACCEPT_OK = {"ok", "login_ok", "ip_already_online_error"}


class PinnedHTTPSConnection(http.client.HTTPSConnection):
    """HTTPS connection to a fixed IPv4 with normal SNI and CA verification."""

    def __init__(self, host, portal_ip, timeout=8):
        super().__init__(host, timeout=timeout, context=ssl.create_default_context())
        self._portal_ip = portal_ip

    def connect(self):
        sock = socket.create_connection(
            (self._portal_ip, self.port), self.timeout, self.source_address
        )
        self.sock = self._context.wrap_socket(sock, server_hostname=self.host)


def load_creds():
    fields = {}
    for raw_line in ENV_FILE.read_text().splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
            parts = shlex.split(value, comments=False)
            if len(parts) == 1:
                value = parts[0]
        fields[key] = value
    if not fields.get("SRUN_USER") or not fields.get("SRUN_PASS"):
        raise RuntimeError("missing SRUN_USER or SRUN_PASS")
    return fields["SRUN_USER"], fields["SRUN_PASS"]


def board_ipv4():
    out = subprocess.check_output(
        ["ip", "-4", "-o", "addr", "show", "eth0", "scope", "global"],
        text=True, timeout=5,
    )
    match = re.search(r"\binet\s+(\d+\.\d+\.\d+\.\d+)/", out)
    if not match:
        raise RuntimeError("eth0 has no IPv4 address")
    return str(ipaddress.IPv4Address(match.group(1)))


def resolve_portal_ip():
    try:
        infos = socket.getaddrinfo(PORTAL_HOST, 443, socket.AF_INET, socket.SOCK_STREAM)
        if infos:
            return str(ipaddress.IPv4Address(infos[0][4][0]))
    except OSError:
        pass
    return FALLBACK_PORTAL_IP


def make_fetch(portal_ip):
    """Fetch portal HTTPS pinned to `portal_ip` instead of intercepted DNS/proxy."""

    def fetch(url):
        dest = urllib.parse.urlsplit(url)
        if (dest.scheme, dest.hostname, dest.port) != ("https", PORTAL_HOST, None):
            raise ValueError("unexpected portal destination")
        conn = PinnedHTTPSConnection(dest.hostname, portal_ip)
        try:
            path = dest.path + ("?" + dest.query if dest.query else "")
            conn.request("GET", path)
            response = conn.getresponse()
            if response.status != 200:
                raise OSError(f"portal HTTP {response.status}")
            return response.read(65536).decode()
        finally:
            conn.close()

    return fetch


def load_portal_module():
    spec = importlib.util.spec_from_file_location("srun_board", str(BOARD_LIB))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def sync_clock():
    try:
        subprocess.run(
            ["/usr/lib/asterinas/asterinas-clock-http"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=25,
        )
    except Exception:
        pass


def main():
    board_ip = board_ipv4()
    portal_ip = resolve_portal_ip()
    fetch = make_fetch(portal_ip)
    user, password = load_creds()
    module = load_portal_module()
    sync_clock()
    result = module.login(user, password, board_ip, "1", fetch=fetch)
    if result not in ACCEPT_OK and result in {"challenge_expire_error", "sign_error"}:
        sync_clock()
        result = module.login(user, password, board_ip, "1", fetch=fetch)
    safe = result if re.fullmatch(r"[a-zA-Z0-9_]{1,40}", str(result)) else "other"
    if result in ACCEPT_OK:
        print(f"PORTAL_LOGIN_OK result={safe} ip={board_ip}", flush=True)
        return 0
    print(f"PORTAL_LOGIN_FAIL result={safe}", flush=True)
    return 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        print(f"PORTAL_LOGIN_ERROR type={type(error).__name__}", flush=True)
        sys.exit(2)
