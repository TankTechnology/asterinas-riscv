# smoltcp for Asterinas

This directory contains the library from [asterinas/smoltcp at 56ab837](https://github.com/asterinas/smoltcp/tree/56ab83798451a91dad5faa3314e5dc592c675d94)
under the original 0BSD license.
It includes `src/`, `build.rs`, and the manifest up to the example targets.
The workspace uses a path dependency so the OSDK-generated kernel crate
resolves the same library as the host tests.
