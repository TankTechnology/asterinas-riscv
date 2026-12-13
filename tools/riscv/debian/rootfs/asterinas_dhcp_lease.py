#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Maintain the existing DHCPv4 configuration handed over by Megrez firmware."""

import argparse
from dataclasses import dataclass
from ipaddress import IPv4Address, IPv4Network
import json
import os
import socket
import struct
import subprocess
import sys
import time


COOKIE = bytes.fromhex("63825363")
BROADCAST = "255.255.255.255"
INFINITE_LEASE = 0xFFFFFFFF


class LeaseError(RuntimeError):
    pass


@dataclass(frozen=True)
class Configuration:
    address: IPv4Address
    netmask: IPv4Address
    gateway: IPv4Address
    mac: bytes


@dataclass(frozen=True)
class Lease:
    server: IPv4Address
    duration: int
    renew_at: float
    rebind_at: float
    expires_at: float


def read_configuration(interface):
    def ip_json(*args):
        return json.loads(subprocess.check_output(["ip", "-j", *args], timeout=5))

    interfaces = ip_json("-4", "address", "show", "dev", interface)
    links = ip_json("link", "show", "dev", interface)
    # Read the route table without netlink dump filters.
    routes = [route for route in ip_json("-4", "route", "show")
              if route.get("dst") == "default" and route.get("dev") == interface]
    if len(interfaces) != 1 or len(links) != 1 or len(routes) != 1:
        raise LeaseError("expected one interface and one default route")
    addresses = [entry for entry in interfaces[0]["addr_info"] if entry["family"] == "inet"]
    if len(addresses) != 1:
        raise LeaseError("expected one existing IPv4 address")
    address = IPv4Address(addresses[0]["local"])
    network = IPv4Network((address, addresses[0]["prefixlen"]), strict=False)
    gateway = IPv4Address(routes[0]["gateway"])
    mac = bytes.fromhex(links[0]["address"].replace(":", ""))
    if len(mac) != 6 or gateway not in network:
        raise LeaseError("invalid Ethernet address or default route")
    return Configuration(address, network.netmask, gateway, mac)


def make_request(config, transaction, broadcast):
    header = struct.pack(
        "!BBBB4sHH4s", 1, 1, 6, 0, transaction, 0,
        0x8000 if broadcast else 0, config.address.packed,
    )
    options = bytes((53, 1, 3, 55, 6, 1, 3, 51, 54, 58, 59, 255))
    return (header + bytes(12) + config.mac.ljust(16, b"\0") + bytes(192)
            + COOKIE + options).ljust(300, b"\0")


def read_options(packet):
    index = 240
    options = {}
    while index < len(packet):
        code = packet[index]
        index += 1
        if code == 255:
            return options
        if code == 0:
            continue
        if index >= len(packet):
            return None
        length = packet[index]
        index += 1
        if index + length > len(packet):
            return None
        options[code] = packet[index:index + length]
        index += length
    return None


def parse_reply(packet, config, transaction, expected_server, now):
    if (len(packet) < 240 or packet[:3] != b"\x02\x01\x06"
            or packet[4:8] != transaction or packet[28:34] != config.mac
            or packet[236:240] != COOKIE):
        return None
    options = read_options(packet)
    if options is None or len(options.get(54, b"")) != 4:
        return None
    server = IPv4Address(options[54])
    if server.is_unspecified or server.is_multicast or server == IPv4Address(BROADCAST):
        return None
    if expected_server is not None and server != expected_server:
        return None
    kind = options.get(53)
    if kind == b"\x06":
        raise LeaseError(f"DHCP server {server} rejected the configured address")
    if kind != b"\x05" or len(options.get(51, b"")) != 4:
        return None
    if IPv4Address(packet[16:20]) != config.address:
        raise LeaseError("DHCP ACK changed the address of the firmware handoff")
    if 1 in options and options[1] != config.netmask.packed:
        raise LeaseError("DHCP ACK changed the netmask of the firmware handoff")
    if 3 in options and options[3][:4] != config.gateway.packed:
        raise LeaseError("DHCP ACK changed the gateway of the firmware handoff")
    duration = int.from_bytes(options[51], "big")
    if duration == 0:
        return None
    renewal = int.from_bytes(options[58], "big") if len(options.get(58, b"")) == 4 else duration / 2
    rebinding = int.from_bytes(options[59], "big") if len(options.get(59, b"")) == 4 else duration * 7 / 8
    if not 0 < renewal < rebinding < duration:
        renewal, rebinding = duration / 2, duration * 7 / 8
    return Lease(server, duration, now + renewal, now + rebinding, now + duration)


def exchange(client, config, server, deadline):
    if time.monotonic() >= deadline:
        return None
    transaction = os.urandom(4)
    request = make_request(config, transaction, server is None)
    client.sendto(request, (str(server) if server else BROADCAST, 67))
    while (remaining := deadline - time.monotonic()) > 0:
        client.settimeout(remaining)
        try:
            response, peer = client.recvfrom(1500)
        except TimeoutError:
            return None
        if peer[1] == 67:
            lease = parse_reply(response, config, transaction, server, time.monotonic())
            if lease is not None:
                return lease
    return None


def acquire_handoff(client, config):
    for attempt in range(3):
        if attempt:
            time.sleep(5)
        lease = exchange(client, config, None, time.monotonic() + 5)
        if lease is not None:
            return lease
    raise LeaseError("no DHCP ACK for the firmware handoff")


def report_lease(config, lease, phase):
    print(f"DHCP_LEASE_ACK phase={phase} address={config.address} server={lease.server} "
          f"lease_seconds={lease.duration}", flush=True)


def maintain(client, config, lease):
    while lease.duration != INFINITE_LEASE:
        retry_at = lease.renew_at
        while True:
            time.sleep(max(0, retry_at - time.monotonic()))
            now = time.monotonic()
            if now >= lease.expires_at:
                raise LeaseError("the confirmed DHCP lease expired")
            rebind = now >= lease.rebind_at
            deadline = lease.expires_at if rebind else lease.rebind_at
            server = None if rebind else lease.server
            updated = exchange(client, config, server, min(deadline, now + 5))
            if updated is not None:
                lease = updated
                report_lease(config, lease, "rebind" if rebind else "renew")
                break
            now = time.monotonic()
            retry_at = min(deadline, now + max(60, (deadline - now) / 2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("interface")
    args = parser.parse_args()
    try:
        config = read_configuration(args.interface)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
            client.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
            client.bind(("0.0.0.0", 68))
            lease = acquire_handoff(client, config)
            report_lease(config, lease, "handoff")
            maintain(client, config, lease)
    except (LeaseError, OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"DHCP_LEASE_ERROR {error}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
