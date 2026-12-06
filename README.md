<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <img src="assets/logo.svg" alt="miapd" width="250" height="90">
  </picture>
</p>

<p align="center">The IA_PD that's <em>Missing In Arista</em>: DHCPv6 prefix delegation for EOS</p>

<p align="center">
  <a href="https://github.com/ajf/miapd/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/ajf/miapd/ci.yml?branch=master&style=flat-square&label=ci" alt="CI status"></a>
  <a href="https://github.com/ajf/miapd/tags"><img src="https://img.shields.io/github/v/tag/ajf/miapd?style=flat-square&label=version&cacheSeconds=3600" alt="Latest version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat-square" alt="License: GPL-3.0-or-later"></a>
</p>

A DHCPv6 Prefix Delegation client daemon for Arista EOS. Point it at an
upstream that delegates IPv6 prefixes and your switch renumbers itself:
miapd acquires a delegation, hands out smaller allocations to your
downstream interfaces, and keeps addressing and router advertisements in
sync so hosts autoconfigure — even when the upstream delegation changes.

Design doc: [`docs/design.md`](docs/design.md). Manual page:
[`docs/miapd.8`](docs/miapd.8) (`just man`).

## Features

- Acquires a delegated prefix via DHCPv6 (IA_PD) and keeps it renewed
- Allocates a smaller prefix from the delegation to each configured
  downstream interface
- Drives EOS's native router advertisements so downstream hosts
  autoconfigure
- Migrates gracefully when the delegation changes: new prefix installed
  first, old one deprecated through a drain window, then withdrawn
- Survives restarts — resumes its persisted lease without re-soliciting
- Reports live status in `show daemon miapd`: client state, delegated
  prefix, per-interface allocations, last renewal, last error
- Applies config changes at runtime, no restart needed
- Ships as a standard SWIX extension

## Layout

```
crates/
  miapd/           binary crate — daemon entrypoint, config, wiring
  miapd-core/      domain types, PrefixPlanner, LeaseStore, EosControl trait
  miapd-dhcp/      DHCPv6 IA_PD client state machine
  miapd-eos/       real EosControl impl: SDK backend + eAPI backend
  miapd-eos-sys/   cxx bridge + C++ shim to the EOS SDK
```

## Requirements

Needed before the first build:

- Rust >= 1.100.0
- [`just`](https://github.com/casey/just) for the build recipes
- For SDK-enabled builds and SWIX packaging: `podman`, plus the EOS SDK
  headers and the switch's `libeos` — see
  [`crates/miapd-eos-sys/README.md`](crates/miapd-eos-sys/README.md) for
  the build-container recipe

Or, with Nix: `nix develop` (or `direnv allow`).

Known working hardware:

- Arista DCS-7050SX3-48YC12-F, EOS 4.33.0F, EosSdk 2.23.1

## Building

Local development (no EOS SDK required — builds `miapd-eos-sys` as a stub):

```
just build
just test
just clippy
```

## Packaging

```
just package-swix   # → target/swix/miapd-<version>.x86_64.swix
```

`package-swix` builds the release binary in the build container, wraps it in an
RPM installing `/usr/bin/miapd`, and produces the SWIX. Install it like any
extension:

```
copy scp:.../miapd-0.1.0-1.x86_64.swix extension:
extension miapd-0.1.0-1.x86_64.swix
copy installed-extensions boot-extensions
```

### First time: making `package-swix` possible

The SWIX binary links against the EOS SDK of the switch it will run on, and
the switch has no compiler, so it is built off-box in a container whose glibc
matches EOS.

Three things have to exist first:

1. **An SDK directory** with this layout:

   ```
   eos_sdk_dir/
     include/eos/*.h     # headers from the matching EosSdk tag
     lib/libeos.so*      # the switch's own runtime library
   ```

   Find the switch's SDK version with `show version detail | include EosSdk`
   (e.g. `2.23.1`), then:

   ```
   mkdir -p eos_sdk_dir/include eos_sdk_dir/lib
   git clone --depth 1 --branch v2.23.1 https://github.com/aristanetworks/EosSdk
   cp -r EosSdk/eos eos_sdk_dir/include/
   scp admin@switch:/usr/lib64/libeos.so.2.23.1 eos_sdk_dir/lib/
   ln -s libeos.so.2.23.1 eos_sdk_dir/lib/libeos.so
   ```

   Copy the library off the switch rather than building one.

2. **The build container**, a long-running `miapd-build` with the repo at
   `/workspace/miapd` and the SDK directory at `/workspace/eos_sdk_dir`.
   AlmaLinux 9 carries glibc 2.34, the same as EOS (4.33 and 4.36 alike);
   check `ldd --version` on both if you target another release.

   ```
   podman run -d --name miapd-build \
     -v "$PWD":/workspace/miapd \
     -v /path/to/eos_sdk_dir:/workspace/eos_sdk_dir:ro \
     almalinux:9.3 sleep infinity
   podman exec miapd-build dnf install -y gcc-c++ make rpm-build zip
   podman exec miapd-build sh -c \
     'curl -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable'
   ```

Then you should be able to run `just package-swix` to build the swix package.

## Running on a switch

The daemon needs eAPI's local unix-socket endpoint enabled:

```
management api http-commands
   protocol unix-socket
   no shutdown
```

Then register it as an EOS daemon:

The following configures Vlan100 as the upstream, which is toward the provider
giving you the prefix, and downstreams of Ethernet1 and Ethernet2.  Ethernet1's
subnet will be offset 0 with a switch address of `::1`, and Ethernet2 will be
offset of 1 with a switch address of `::beef`

```
daemon miapd
   exec /usr/bin/miapd
   option upstream-interface value Vlan100
   option prefix-hint-length value 56
   option downstream value Ethernet1:0:1,Ethernet2:1:beef
   option max-drain-seconds value 60
   no shutdown
```

## License

GPLv3. See [`LICENSE`](LICENSE). The EOS SDK (BSD-3-Clause) and bundled
SQLite (public domain) are permissive dependencies compatible with GPLv3.
