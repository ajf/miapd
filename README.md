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
- For SDK-enabled builds and SWIX packaging: `podman` (see
  [Building it locally](#building-it-locally))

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

CI builds the SWIX on every push, and version tags attach it to the GitHub
release. There is one per EosSdk series, named
`miapd-<version>-1.sdk<series>.x86_64.swix`: pick the one matching
`show version detail | include EosSdk` on your switch (2.23 for EOS 4.33 and
4.36). A binary built for one series will not load on another.

Download it from the release:

```
gh release download v<version> -R ajf/miapd -p '*sdk<series>*'
```

Install:

```
copy scp:.../miapd-<version>-1.sdk<series>.x86_64.swix extension:
extension miapd-<version>-1.sdk<series>.x86_64.swix
copy installed-extensions boot-extensions
```

Upgrade:

```
copy scp:.../miapd-<new>-1.sdk<series>.x86_64.swix extension:
no extension miapd-<old>-1.sdk<series>.x86_64.swix
extension miapd-<new>-1.sdk<series>.x86_64.swix
configure
daemon miapd
shutdown
no shutdown
end
copy installed-extensions boot-extensions
```

Shutting the daemon down leaves its interface config in place, and the new
binary resumes the persisted lease.

### Building it locally

```
just package-swix   # → target/swix/miapd-<version>-1.sdk<series>.x86_64.swix
```

The binary links against Arista's public
[EosSdk](https://github.com/aristanetworks/EosSdk) stubs; on the switch it
loads the real `libeos` with the same SONAME, so nothing has to be copied off
a switch. It is built in a container whose glibc matches EOS (AlmaLinux 9,
glibc 2.34). One-time setup, from the repo root:

```
podman run -d --name miapd-build -v "$PWD":/workspace/miapd almalinux:9.3 sleep infinity
podman exec miapd-build dnf install -y git gcc-c++ make autoconf automake libtool patch rpm-build zip
podman exec miapd-build sh -c \
  'curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none'
podman exec -w /workspace/miapd miapd-build \
  ./scripts/build-eossdk-stubs.sh 2.23.9 /workspace/eos_sdk_dir
```

Use the latest EosSdk tag of your switch's series for the last step. rustup
installs the toolchain pinned in `rust-toolchain.toml` on the first build.
After that, `just package-swix` builds, packages and leaves the SWIX in
`target/swix/`; `podman start miapd-build` revives the container later.

To support another EosSdk series, add its latest tag to the `swix` job's
matrix in `.github/workflows/ci.yml`.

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
