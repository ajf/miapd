# miapd design

DHCPv6 Prefix Delegation client daemon for Arista EOS. IA_PD only —
never IA_NA. Acquires a delegated prefix on an upstream interface,
carves a /64 per configured downstream interface, installs the switch's
address and the RA prefix on each, keeps the lease renewed, and
migrates gracefully when the delegation changes.

Validated end to end on an Arista DCS-7050SX3-48YC12-F (EOS 4.33.0F,
EosSdk 2.23.1), including live against a residential ISP delegation on
production interfaces.

## Layout

| crate | contents |
|---|---|
| `miapd` | binary: config load/reload, daemon core, wiring |
| `miapd-core` | domain types, `PrefixPlanner`, `LeaseStore`, `EosControl` trait + mock |
| `miapd-dhcp` | DHCPv6 IA_PD client state machine (RFC 8415, `dhcproto`) |
| `miapd-eos` | real `EosControl`: SDK backend + eAPI backend |
| `miapd-eos-sys` | `cxx` bridge + C++ shim to the EOS SDK (`sdk` feature; stub without) |

Single binary, tokio multi-thread runtime, blocking FFI via
`spawn_blocking`. Runs as `daemon miapd` under ProcMgr; packaged as a
SWIX (RPM in a stored zip) installing `/usr/bin/miapd`.

## DHCPv6 client

- Solicit → Advertise → Request → Reply; RFC 8415 §15 retransmission
  timing; Renew at T1, Rebind at T2, re-solicit on expiry.
- Only the retransmission timer sends. Each exchange keeps one xid
  across its retransmissions; replies with another xid, undecodable
  datagrams and refusals (an Advertise with NoPrefixAvail) are dropped
  without resending. Resending per refusal used to flood a refusing
  server at ~300 Solicits/s.
- T1/T2 = 0 (server says client chooses) → 0.5 / 0.8 × preferred.
- Multi-IAPrefix Replies (RFC 8415 §18.2.10.1): live prefix preferred,
  longest valid lifetime wins; a changed prefix emits a `Changed` event
  carrying old and new.
- Resumes a persisted lease on startup without re-soliciting, with
  T1/T2 and lifetimes reduced by the wall-clock time already elapsed
  (the monotonic clock is younger than the lease after a reboot); a
  lease whose valid lifetime elapsed while the daemon was down is
  withdrawn and re-solicited.
- `rapid-commit` option is parsed but RC is not sent (future work).
- DUID-LLT generated from the upstream interface MAC, persisted.
- Transport: UDP 546/547 over the upstream's kernel netdev
  (EOS name mapping: `Ethernet49/1`→`et49_1`, `Vlan100`→`vlan100`,
  `Loopback994`→`lo994`, `Port-Channel1`→`po1`, `Management1`→`ma1`).

## Prefix planning

Fixed /64 per downstream. `downstream` option entries are
`interface:prefix-offset[:host-offset]` — offset *n* selects the *n*-th
/64 of the delegation; the hex host offset forms the switch's address
(default `::1`). Duplicate interfaces and duplicate prefix offsets are
rejected (same /64 twice is an EOS address overlap).

## EOS integration

| what | how | why |
|---|---|---|
| lifecycle, options, status | SDK agent (`agent_handler`/`agent_mgr`) via C++ shim + cxx | native `show daemon` UX |
| write address + RA prefix | eAPI over unix socket (`interface X` → `ipv6 address …`, `ipv6 nd prefix <p> <valid> <preferred>`) | SDK-written addresses silently lose source arbitration on any interface with CLI IPv6 config; SDK cannot do RA/lifetimes at all |
| read addresses | SDK `ip_intf_mgr::ip_addrs` (IPv4 entries filtered — it returns both families) | operational state regardless of source |
| read RA prefixes | eAPI `show running-config section interface` | SDK cannot read RA config |

eAPI endpoint: `/var/run/command-api.sock`, nginx-fronted — client must
speak HTTP/1.0 and must not shut down the write half.

All shim functions are declared `Result` in the cxx bridge and catch SDK
C++ exceptions internally; an uncaught `eos::*_error` terminates the
process (observed as a ProcMgr crash loop).

## Configuration

`daemon miapd` agent-options; no config file.

| option | value |
|---|---|
| `upstream-interface` | interface to solicit on (required) |
| `prefix-hint-length` | IA_PD hint, e.g. 56 (required) |
| `downstream` | comma-separated `intf:prefix-offset[:host-offset]` (required) |
| `max-drain-seconds` | deprecation window cap, default 3600 |
| `rapid-commit` | bool, default false (parsed, not yet sent) |

Validated on load and on every change; invalid config is rejected with
the old config kept running and the error published as `last-error`.

Runtime changes (`on_agent_option`, coalesced over 500 ms):

- downstream added → installed from the current lease
- downstream removed → RA prefix deprecated (preferred 0, valid =
  max-drain), withdrawn after the drain window
- downstream moved to another interface → withdrawn from the old
  interface first (same /64 on two interfaces is an overlap), no drain
- upstream / hint / rapid-commit changed → DHCPv6 client rebuilt
  in-process (same PID), lease resumed
- `max-drain-seconds` → takes effect for subsequent drains

## Prefix-change migration

On `Changed`: install the new prefix's plans first, then deprecate each
old /64 (preferred 0, valid capped at max-drain) and persist the
migration with its drain deadline and switch address; a 30 s ticker
withdraws past-deadline migrations. Restart mid-migration resumes from
the persisted record. Drains are best-effort: failures are logged and
the record cleared, never wedging the daemon.

## Status (`show daemon miapd`)

| key | value |
|---|---|
| `state` | Soliciting / Requesting / Bound / Renewing / Rebinding |
| `prefix` | delegated prefix + lifetimes; `none (lease lost)` after loss |
| `downstream:<intf>` | /64, switch address, lifetimes; deleted on loss/removal |
| `last-renewal` | RFC 3339 time of last acquire/renew |
| `last-error` | most recent config/apply error; deleted on the next successful apply, reload, or startup reconcile |
| `last-server-response` | what the upstream said in its most recent Advertise/Reply (prefix + T1/T2 + lifetimes, or the rejection status), timestamped |

Status values persist in Sysdb until overwritten or deleted, but not
across a switch reboot. Startup publishes `state` before reconciling
(its eAPI calls are slow while the switch boots) and republishes a
resumed lease's `prefix`, `downstream:*` and `last-renewal`, the latter
being the lease's own acquisition time.

## Persistence

SQLite at `/mnt/flash/miapd/miapd.db` (`MIAPD_DB_PATH` overrides;
`/var` is tmpfs). Tables: DUID; current lease; in-flight migrations
(with switch address); applied-downstream ledger.

The ledger records interface → installed /64 + switch address, written
*before* each install. Startup withdraws ledger entries whose interface
left the downstream config — covering config changed while the daemon
was down and re-plans that aborted mid-way. It cannot cover state that
predates it or a deleted database; recovery there is re-adopt-and-move
or reboot (agent Sysdb state does not survive reload).

## Lifecycle

Startup: orphan sweep (ledger) → reconcile desired vs actual per
configured interface (remove stale first — a stale address may be the
/64 wanted elsewhere) → resume persisted migrations → run. Startup
reconciliation failures are non-fatal (logged + `last-error`); the next
lease event re-applies. Run loop selects over lease events, client
state changes (published to status), option changes, and the drain
ticker.

## Build, packaging, testing

- Off-switch builds only (the switch has no toolchain or egress):
  AlmaLinux 9.3 container matching the switch's glibc 2.34, linked
  against Arista's public EosSdk stubs built from the series' GitHub tag
  (`scripts/build-eossdk-stubs.sh`). The stub SONAME is pinned to
  `libeos.so.<major>.<minor>`, so the switch loads its real libeos and a
  mismatched series fails at load time. Without `--features sdk` the
  workspace builds with a stub backend and runs anywhere (options come
  from `MIAPD_*` env vars).
- `scripts/build-swix.sh` builds the RPM (release `1.sdk<series>`) and
  wraps it in the SWIX zip layout (`manifest.txt`: `format: 1`,
  `primaryRpm`, sha1); `scripts/package-swix.sh` runs it in the local
  container, CI's `swix` job per EosSdk series in its matrix.
- Unit tests run against `MockEosControl` (records the exact op
  sequence) and `MockLeaseStore`; DHCPv6 golden-packet tests against a
  mock transport.
- On-switch testing: EOS ships `kea-dhcp6` — run it on a scratch SVI
  (`no autostate`, `ipv6 enable`) bound to the SVI's kernel netdev and
  point miapd at the same SVI (local multicast loop). Set
  `KEA_PIDFILE_DIR`/`KEA_LOCKFILE_DIR`, use `"server-id": {"type":
  "LLT", "persist": false}`, short lifetimes, and a fresh scratch
  interface per session.

## Hardware findings

- EosSdk binary names must not contain dashes.
- Manager calls before `on_initialized` silently no-op — wait for it.
- Overriding `on_agent_enabled` must call
  `agent_shutdown_complete_is(true)` on disable or `shutdown` hangs.
- `main_loop` asserts on empty argv — pass the process's real args.
- `eos::sdk_scoped_lock` is the sanctioned cross-thread mechanism;
  every shim call but `run()` takes one.
- SDK C++ exceptions crossing the FFI boundary terminate the process —
  catch in the shim.
- SDK-written addresses lose source arbitration to CLI config
  (`ipv6 enable` suffices) with no error; `ip_addr_merge_mode` did not
  deliver merging on this EOS build. Hence eAPI for all address writes.
- `ip_intf_mgr::ip_addrs` returns IPv4 entries on dual-stack
  interfaces.
- Agent config and status persist in Sysdb across daemon deregistration
  (not across reboot); orphaned address config blocks re-installing the
  same /64 anywhere (overlap) — hence the applied ledger.
- A scratch interface reused across many rapid reconfigurations can
  accumulate state that makes `ip_addr_add` silently no-op; use fresh
  scratch interfaces per test session.

## Scope

One upstream, one IA_PD. Not implemented: Rapid Commit send, multiple
IA_PDs.

## Licensing

GPLv3 project. EOS SDK is BSD-3-Clause; bundled SQLite public domain —
both compatible.
