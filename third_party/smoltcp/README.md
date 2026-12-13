# smoltcp for Asterinas

This directory contains the library from [asterinas/smoltcp at 56ab837](https://github.com/asterinas/smoltcp/tree/56ab83798451a91dad5faa3314e5dc592c675d94)
under the original 0BSD license.
It includes `src/`, `build.rs`, and the manifest up to the example targets.
The workspace uses a path dependency so the OSDK-generated kernel crate
resolves the same library as the host tests.

## Local changes

- Clamp the remaining advertised receive window at zero in
  `Socket::last_scaled_window`. Keep sequence-number arithmetic unchanged elsewhere.
- Pass the separate payload to the test socket and use slices in ring buffer tests.
  Document the exported IPv6 module and keep its test helpers crate-private.

Run the library tests from this directory in the project container.
The interface tests also need multicast support.

```sh
cargo test --lib --no-default-features --features std,log,medium-ethernet,medium-ip,proto-ipv4,proto-ipv6,socket-udp,socket-tcp,multicast
```
