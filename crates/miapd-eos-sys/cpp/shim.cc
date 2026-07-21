// See shim.h for the "unverified against real SDK headers" disclaimer —
// every SDK call below is a best-effort guess at the documented API and
// carries a `TODO(phase0)` where the exact signature needs confirming
// on real hardware before this is trusted.

#include "miapd-eos-sys/cpp/shim.h"

#include "miapd-eos-sys/src/bridge.rs.h"

namespace miapd::shim {

namespace {

// One eos::sdk instance per process (design brief §5: "Be a single
// process"). Function-local static so it's constructed lazily on first
// use and lives for the process lifetime.
eos::sdk & global_sdk() {
  static eos::sdk instance;
  return instance;
}

std::string to_std_string(rust::Str s) {
  return std::string(s.data(), s.length());
}

}  // namespace

Agent::Agent(eos::sdk * sdk, std::string const & name)
    : eos::agent_handler(sdk->get_agent_mgr()),
      sdk_(sdk),
      agent_mgr_(sdk->get_agent_mgr()),
      ip_intf_mgr_(sdk->get_ip_intf_mgr()) {
  (void)name;  // TODO(phase0): confirm how/whether the agent name is
               // registered here vs. supplied via argv to main_loop.
}

void Agent::run() {
  // TODO(phase0): confirm the exact entry point. Design brief §3 names
  // `agent_main_loop` as the blocking event-loop call; some SDK versions
  // expose this as `eos::sdk::main_loop(name, argc, argv)`, others via a
  // free function. Whichever it is, this must run on its own dedicated
  // thread (§6) — SDK manager objects are not thread-safe, so no other
  // Agent method may be called concurrently with this.
  sdk_->main_loop("miapd", 0, nullptr);
}

void Agent::stop() {
  // TODO(phase0): confirm whether the SDK exposes an explicit main-loop
  // teardown, or whether `on_agent_enabled(false)` plus process exit is
  // the intended shutdown path.
}

rust::String Agent::agent_option(rust::Str name) const {
  // TODO(phase0): confirm `agent_mgr::agent_option(name)` signature/return
  // (design brief §3).
  return rust::String(agent_mgr_->agent_option(to_std_string(name)));
}

void Agent::status_set(rust::Str key, rust::Str value) {
  // TODO(phase0): confirm `agent_mgr::status_set(key, value)` signature.
  agent_mgr_->status_set(to_std_string(key), to_std_string(value));
}

bool Agent::ip_addr_add(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len) {
  // TODO(phase0): confirm eos::intf_id_t / eos::ip_addr_mask_t
  // construction from a name string and an IPv6 address + prefix length
  // (design brief §3's `ip_intf_mgr.ip_addr_add`).
  eos::intf_id_t intf(to_std_string(intf_name));
  eos::ip_addr_t ip(to_std_string(addr));
  eos::ip_addr_mask_t mask(ip, prefix_len);
  ip_intf_mgr_->ip_addr_add(intf, mask);
  return true;
}

bool Agent::ip_addr_del(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len) {
  eos::intf_id_t intf(to_std_string(intf_name));
  eos::ip_addr_t ip(to_std_string(addr));
  eos::ip_addr_mask_t mask(ip, prefix_len);
  ip_intf_mgr_->ip_addr_del(intf, mask);
  return true;
}

rust::Vec<rust::String> Agent::ip_addrs(rust::Str intf_name) const {
  // TODO(phase0): confirm `ip_intf_mgr::ip_addrs(intf)` return type
  // (design brief §3 names it as the read path) and how to format each
  // entry back into "<addr>/<prefix_len>".
  eos::intf_id_t intf(to_std_string(intf_name));
  rust::Vec<rust::String> result;
  for (auto const & mask : ip_intf_mgr_->ip_addrs(intf)) {
    result.push_back(rust::String(mask.to_string()));
  }
  return result;
}

void Agent::on_initialized() {
  miapd::shim::on_initialized();
}

void Agent::on_agent_enabled(bool enabled) {
  miapd::shim::on_agent_enabled(enabled);
}

void Agent::on_agent_option(std::string const & name, std::string const & value) {
  miapd::shim::on_agent_option(name, value);
}

std::unique_ptr<Agent> new_agent(rust::Str name) {
  return std::make_unique<Agent>(&global_sdk(), to_std_string(name));
}

}  // namespace miapd::shim
