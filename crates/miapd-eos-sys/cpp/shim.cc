// Verified against the real EosSdk v2.23.1 headers and on real hardware
// — see shim.h for the findings that shaped this file.

#include "miapd-eos-sys/cpp/shim.h"

#include <cstdio>

#include "miapd-eos-sys/src/bridge.rs.h"

namespace miapd::shim {

namespace {

// One eos::sdk instance per process (design brief §5: "Be a single
// process"). Function-local static so it's constructed lazily on first
// use (with the agent name only known at that point) and lives for the
// process lifetime.
eos::sdk & global_sdk(std::string const & name) {
  static eos::sdk instance(name);
  return instance;
}

std::string to_std_string(rust::Str s) {
  return std::string(s.data(), s.length());
}

}  // namespace

Agent::Agent(eos::sdk * sdk)
    : eos::agent_handler(sdk->get_agent_mgr()),
      eos::ip_intf_handler(sdk->get_ip_intf_mgr()),
      sdk_(sdk),
      ip_intf_mgr_(sdk->get_ip_intf_mgr()) {}

void Agent::run(rust::Vec<rust::String> args) {
  // Blocking: "will not return unless the agent is disabled or it
  // explicitly calls the agent_mgr's exit()" (eos/sdk.h).
  //
  // main_loop asserts internally on an empty/null argv — confirmed on
  // real hardware (passing (0, nullptr) aborts inside
  // eos::sdk::SdkImpl::main_loop with SIGABRT) — so build a real argv
  // from this process's own args instead.
  std::vector<std::string> owned;
  owned.reserve(args.size());
  for (auto const & arg : args) {
    owned.push_back(to_std_string(arg));
  }
  std::vector<char *> argv;
  argv.reserve(owned.size());
  for (auto & arg : owned) {
    argv.push_back(arg.data());
  }
  sdk_->main_loop(static_cast<int>(argv.size()), argv.data());
}

void Agent::stop() {
  eos::sdk_scoped_lock lock;
  get_agent_mgr()->exit();
}

rust::String Agent::agent_option(rust::Str name) const {
  eos::sdk_scoped_lock lock;
  return rust::String(get_agent_mgr()->agent_option(to_std_string(name)));
}

void Agent::status_set(rust::Str key, rust::Str value) {
  eos::sdk_scoped_lock lock;
  get_agent_mgr()->status_set(to_std_string(key), to_std_string(value));
}

void Agent::status_del(rust::Str key) {
  eos::sdk_scoped_lock lock;
  get_agent_mgr()->status_del(to_std_string(key));
}

bool Agent::intf_exists(rust::Str intf_name) const {
  eos::sdk_scoped_lock lock;
  eos::intf_id_t intf(to_std_string(intf_name));
  return ip_intf_mgr_->exists(intf);
}

bool Agent::ip_addr_merge_mode(rust::Str intf_name) const {
  eos::sdk_scoped_lock lock;
  eos::intf_id_t intf(to_std_string(intf_name));
  return ip_intf_mgr_->ip_addr_merge_mode(intf);
}

void Agent::ip_addr_merge_mode_is(rust::Str intf_name, bool merge) {
  eos::sdk_scoped_lock lock;
  eos::intf_id_t intf(to_std_string(intf_name));
  ip_intf_mgr_->ip_addr_merge_mode_is(intf, merge);
}

void Agent::watch_intf(rust::Str intf_name, bool watch) {
  eos::sdk_scoped_lock lock;
  eos::intf_id_t intf(to_std_string(intf_name));
  watch_ip_intf(intf, watch);
}

// The catch blocks below are load-bearing: SDK errors
// (eos::address_overlap_error, ...) must be intercepted *inside* the
// function, while the sdk_scoped_lock is still alive, and surfaced as
// `false`. Left to propagate, they terminated the process on real
// hardware (SIGABRT crash loop) despite the cxx bridge's Result
// try/catch one frame up — the unwind path interacts fatally with the
// noexcept scoped-lock release.
bool Agent::ip_addr_add(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len) {
  eos::sdk_scoped_lock lock;
  try {
    eos::intf_id_t intf(to_std_string(intf_name));
    eos::ip_addr_t ip(to_std_string(addr));
    eos::ip_addr_mask_t mask(ip, prefix_len);
    ip_intf_mgr_->ip_addr_add(intf, mask);
    return true;
  } catch (std::exception const & e) {
    fprintf(stderr, "miapd shim: ip_addr_add failed: %s\n", e.what());
    return false;
  }
}

bool Agent::ip_addr_del(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len) {
  eos::sdk_scoped_lock lock;
  try {
    eos::intf_id_t intf(to_std_string(intf_name));
    eos::ip_addr_t ip(to_std_string(addr));
    eos::ip_addr_mask_t mask(ip, prefix_len);
    ip_intf_mgr_->ip_addr_del(intf, mask);
    return true;
  } catch (std::exception const & e) {
    fprintf(stderr, "miapd shim: ip_addr_del failed: %s\n", e.what());
    return false;
  }
}

rust::Vec<rust::String> Agent::ip_addrs(rust::Str intf_name) const {
  eos::sdk_scoped_lock lock;
  eos::intf_id_t intf(to_std_string(intf_name));
  rust::Vec<rust::String> result;
  for (auto const & mask : ip_intf_mgr_->ip_addrs(intf)) {
    // Build "<addr>/<prefix_len>" ourselves rather than relying on
    // ip_addr_mask_t::to_string(), whose IPv4 form uses a hex netmask
    // (see eos/types/ip.h) — not the format our Rust side expects.
    result.push_back(rust::String(mask.addr().to_string() + "/" + std::to_string(mask.mask_length())));
  }
  return result;
}

void Agent::on_initialized() {
  miapd::shim::on_initialized();
}

void Agent::on_agent_enabled(bool enabled) {
  miapd::shim::on_agent_enabled(enabled);
  if (!enabled) {
    // eos/agent.h: overriding on_agent_enabled replaces the *default*
    // implementation, which "will immediately call the agent_mgr's
    // agent_shutdown_complete_is(true) method when it has been
    // disabled" — without this, ProcMgr waits forever for a completion
    // signal that never comes and `daemon <name> / shutdown` hangs
    // (confirmed the hard way on real hardware: a disabled agent stuck
    // indefinitely in "shutting down"). No cleanup of our own needed
    // beyond what already happens when the process exits, so just
    // restore the default behavior explicitly.
    get_agent_mgr()->agent_shutdown_complete_is(true);
  }
}

void Agent::on_agent_option(std::string const & name, std::string const & value) {
  miapd::shim::on_agent_option(name, value);
}

void Agent::on_ip_addr_add(eos::intf_id_t intf, eos::ip_addr_mask_t const & addr) {
  miapd::shim::on_ip_addr_add(
      intf.to_string(),
      addr.addr().to_string() + "/" + std::to_string(addr.mask_length()));
}

void Agent::on_ip_addr_del(eos::intf_id_t intf, eos::ip_addr_mask_t const & addr) {
  miapd::shim::on_ip_addr_del(
      intf.to_string(),
      addr.addr().to_string() + "/" + std::to_string(addr.mask_length()));
}

std::unique_ptr<Agent> new_agent(rust::Str name) {
  return std::make_unique<Agent>(&global_sdk(to_std_string(name)));
}

}  // namespace miapd::shim
