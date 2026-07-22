//! Builds and parses the IA_PD-only DHCPv6 messages the client exchanges.
//! `dhcproto` owns wire encode/decode; everything here
//! is just assembling/reading its option types.

use miapd_core::types::{
    DelegatedPrefix, Duid, Iaid, LifetimeSeconds, PreferredLifetime, PrefixHintLen, ValidLifetime,
};
use std::time::Duration;

use dhcproto::v6::{self, DhcpOption, IAPrefix, MessageType, Status};

/// Builds client-originated messages for one client identity. Holds no
/// mutable state — every method takes what it needs and returns a fresh
/// `Message`.
pub struct MessageFactory {
    pub client_duid: Duid,
    pub iaid: Iaid,
    pub prefix_hint_len: PrefixHintLen,
}

impl MessageFactory {
    fn elapsed_time_centiseconds(elapsed: Duration) -> u16 {
        (elapsed.as_millis() / 10).min(u16::MAX as u128) as u16
    }

    fn iaprefix_hint(&self) -> IAPrefix {
        IAPrefix {
            preferred_lifetime: 0,
            valid_lifetime: 0,
            prefix_len: self.prefix_hint_len.get(),
            prefix_ip: std::net::Ipv6Addr::UNSPECIFIED,
            opts: v6::DhcpOptions::new(),
        }
    }

    fn base_message(&self, msg_type: MessageType, xid: [u8; 3], elapsed: Duration) -> v6::Message {
        let mut msg = v6::Message::new_with_id(msg_type, xid);
        msg.opts_mut()
            .insert(DhcpOption::ClientId(self.client_duid.as_bytes().to_vec()));
        msg.opts_mut()
            .insert(DhcpOption::ElapsedTime(Self::elapsed_time_centiseconds(
                elapsed,
            )));
        msg
    }

    /// The initial Solicit: IA_PD carrying only our size hint, no prefix
    /// yet (RFC 8415 §18.2.1). Never an IA_NA (design brief non-goal).
    pub fn solicit(&self, xid: [u8; 3], elapsed: Duration) -> v6::Message {
        let mut msg = self.base_message(MessageType::Solicit, xid, elapsed);
        let mut ia_opts = v6::DhcpOptions::new();
        ia_opts.insert(DhcpOption::IAPrefix(self.iaprefix_hint()));
        msg.opts_mut().insert(DhcpOption::IAPD(v6::IAPD {
            id: self.iaid.get(),
            t1: 0,
            t2: 0,
            opts: ia_opts,
        }));
        msg
    }

    /// Request the prefix a server Advertised, per RFC 8415 §18.2.2.
    pub fn request(
        &self,
        xid: [u8; 3],
        elapsed: Duration,
        server_duid: &Duid,
        advertised: &IAPrefix,
    ) -> v6::Message {
        let mut msg = self.base_message(MessageType::Request, xid, elapsed);
        msg.opts_mut()
            .insert(DhcpOption::ServerId(server_duid.as_bytes().to_vec()));
        let mut ia_opts = v6::DhcpOptions::new();
        ia_opts.insert(DhcpOption::IAPrefix(advertised.clone()));
        msg.opts_mut().insert(DhcpOption::IAPD(v6::IAPD {
            id: self.iaid.get(),
            t1: 0,
            t2: 0,
            opts: ia_opts,
        }));
        msg
    }

    /// Renew the currently bound prefix with the server that granted it
    /// (unicast in principle; transport-level addressing is the caller's
    /// concern), RFC 8415 §18.2.4.
    pub fn renew(
        &self,
        xid: [u8; 3],
        elapsed: Duration,
        server_duid: &Duid,
        current: &DelegatedPrefix,
    ) -> v6::Message {
        let mut msg = self.base_message(MessageType::Renew, xid, elapsed);
        msg.opts_mut()
            .insert(DhcpOption::ServerId(server_duid.as_bytes().to_vec()));
        msg.opts_mut()
            .insert(DhcpOption::IAPD(self.iapd_for_current(current)));
        msg
    }

    /// Rebind when the original server hasn't responded by T2 — no
    /// Server ID, sent to all servers (RFC 8415 §18.2.5).
    pub fn rebind(
        &self,
        xid: [u8; 3],
        elapsed: Duration,
        current: &DelegatedPrefix,
    ) -> v6::Message {
        let mut msg = self.base_message(MessageType::Rebind, xid, elapsed);
        msg.opts_mut()
            .insert(DhcpOption::IAPD(self.iapd_for_current(current)));
        msg
    }

    fn iapd_for_current(&self, current: &DelegatedPrefix) -> v6::IAPD {
        let mut ia_opts = v6::DhcpOptions::new();
        ia_opts.insert(DhcpOption::IAPrefix(IAPrefix {
            preferred_lifetime: 0,
            valid_lifetime: 0,
            prefix_len: current.prefix_len(),
            prefix_ip: current.net().network(),
            opts: v6::DhcpOptions::new(),
        }));
        v6::IAPD {
            id: self.iaid.get(),
            t1: 0,
            t2: 0,
            opts: ia_opts,
        }
    }
}

/// The lease information carried in a server's IA_PD (Advertise or
/// Reply): the delegated prefix plus its T1/T2 and lifetimes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IaPdLease {
    pub prefix: DelegatedPrefix,
    pub t1: u32,
    pub t2: u32,
    pub preferred_lifetime: PreferredLifetime,
    pub valid_lifetime: ValidLifetime,
}

/// Why a server's response didn't yield a usable lease.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeaseExtractError {
    #[error("message carries no IA_PD option")]
    NoIaPd,
    #[error("IA_PD carries no IAPrefix option")]
    NoIaPrefix,
    #[error("server returned status {status:?}: {message}")]
    Status { status: Status, message: String },
}

/// The closed set of server message types worth reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerResponseKind {
    Advertise,
    Reply,
}

impl std::fmt::Display for ServerResponseKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Advertise => "Advertise",
            Self::Reply => "Reply",
        })
    }
}

/// A typed summary of a message received from the upstream server —
/// published to `show daemon` as `last-server-response`, so operators
/// can see what the server actually said, including rejections
/// (e.g. `NoPrefixAvail`) that don't change client state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerResponse {
    pub kind: ServerResponseKind,
    pub outcome: Result<IaPdLease, LeaseExtractError>,
}

impl ServerResponse {
    /// Summarize a received message; `None` for message types that
    /// aren't server responses to this client's exchanges.
    pub fn describe(msg: &v6::Message) -> Option<Self> {
        let kind = match msg.msg_type() {
            MessageType::Advertise => ServerResponseKind::Advertise,
            MessageType::Reply => ServerResponseKind::Reply,
            _ => return None,
        };
        Some(Self {
            kind,
            outcome: msg.iapd_lease(),
        })
    }
}

impl std::fmt::Display for ServerResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.outcome {
            Ok(lease) => write!(
                f,
                "{}: prefix {} T1 {} T2 {} (valid {}, preferred {})",
                self.kind,
                lease.prefix,
                lease.t1,
                lease.t2,
                lease.valid_lifetime,
                lease.preferred_lifetime,
            ),
            Err(e) => write!(f, "{}: {}", self.kind, e),
        }
    }
}

/// Typed read access to the IA_PD content of received DHCPv6 messages —
/// implemented on `dhcproto`'s [`v6::Message`], since that's the type
/// these operations belong to.
pub trait Dhcp6MessageExt {
    /// The server's DUID from the ServerId option, if present.
    fn server_duid(&self) -> Option<Duid>;

    /// The lease carried in the message's IA_PD, honouring any top-level
    /// or per-IA_PD `StatusCode` (e.g. `NoPrefixAvail`).
    fn iapd_lease(&self) -> Result<IaPdLease, LeaseExtractError>;

    /// The raw `IAPrefix` from the message's IA_PD, for building the
    /// follow-up Request from an Advertise — same live-prefix preference
    /// as [`Self::iapd_lease`].
    fn advertised_iaprefix(&self) -> Option<IAPrefix>;
}

impl Dhcp6MessageExt for v6::Message {
    fn server_duid(&self) -> Option<Duid> {
        match self.opts().get(v6::OptionCode::ServerId) {
            Some(DhcpOption::ServerId(bytes)) => Some(Duid::new(bytes.clone())),
            _ => None,
        }
    }

    fn iapd_lease(&self) -> Result<IaPdLease, LeaseExtractError> {
        if let Some(DhcpOption::StatusCode(v6::StatusCode { status, msg: text })) =
            self.opts().get(v6::OptionCode::StatusCode)
        {
            if *status != Status::Success {
                return Err(LeaseExtractError::Status {
                    status: *status,
                    message: text.clone(),
                });
            }
        }

        let Some(DhcpOption::IAPD(iapd)) = self.opts().get(v6::OptionCode::IAPD) else {
            return Err(LeaseExtractError::NoIaPd);
        };

        if let Some(DhcpOption::StatusCode(v6::StatusCode { status, msg: text })) =
            iapd.opts.get(v6::OptionCode::StatusCode)
        {
            if *status != Status::Success {
                return Err(LeaseExtractError::Status {
                    status: *status,
                    message: text.clone(),
                });
            }
        }

        let Some(prefix) = iapd.best_iaprefix() else {
            return Err(LeaseExtractError::NoIaPrefix);
        };

        let net = ipnet::Ipv6Net::new(prefix.prefix_ip, prefix.prefix_len).unwrap_or_else(|_| {
            ipnet::Ipv6Net::new(prefix.prefix_ip, 128).expect("128 is always valid")
        });

        Ok(IaPdLease {
            prefix: DelegatedPrefix::new(net.trunc()),
            t1: iapd.t1,
            t2: iapd.t2,
            preferred_lifetime: PreferredLifetime(LifetimeSeconds::from_raw(
                prefix.preferred_lifetime,
            )),
            valid_lifetime: ValidLifetime(LifetimeSeconds::from_raw(prefix.valid_lifetime)),
        })
    }

    fn advertised_iaprefix(&self) -> Option<IAPrefix> {
        match self.opts().get(v6::OptionCode::IAPD) {
            Some(DhcpOption::IAPD(iapd)) => iapd.best_iaprefix().cloned(),
            _ => None,
        }
    }
}

/// Prefix selection on `dhcproto`'s [`v6::IAPD`], private to this module.
trait IaPdExt {
    fn best_iaprefix(&self) -> Option<&IAPrefix>;
}

impl IaPdExt for v6::IAPD {
    /// Choose which `IAPrefix` to act on from an IA_PD that may carry
    /// several. RFC 8415 §18.2.10.1: a server migrating a client to a new
    /// delegation can return the old prefix with zero lifetimes
    /// *alongside* the new one in a single Reply — following the old
    /// first-listed prefix blindly would misread that as a withdrawal.
    /// Prefer the live prefix with the longest valid lifetime; only when
    /// every prefix is zero-lifetime (a pure withdrawal) return one of
    /// those, so callers see `valid == 0` and treat the lease as gone.
    /// (Current scope is a single delegation, so if a server
    /// delegates several live prefixes we keep the longest-lived one.)
    fn best_iaprefix(&self) -> Option<&IAPrefix> {
        let prefixes: Vec<&IAPrefix> = self
            .opts
            .get_all(v6::OptionCode::IAPrefix)
            .into_iter()
            .flatten()
            .filter_map(|opt| match opt {
                DhcpOption::IAPrefix(p) => Some(p),
                _ => None,
            })
            .collect();
        prefixes
            .iter()
            .copied()
            .filter(|p| p.valid_lifetime != 0)
            // Raw ordering is correct here: 0xffff_ffff (infinite)
            // compares greater than every finite lifetime.
            .max_by_key(|p| p.valid_lifetime)
            .or_else(|| prefixes.first().copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dhcproto::{Decodable, Decoder, Encodable, Encoder};

    fn factory() -> MessageFactory {
        MessageFactory {
            client_duid: Duid::new(vec![0, 3, 0, 1, 1, 2, 3, 4, 5, 6]),
            iaid: Iaid::new(1),
            prefix_hint_len: PrefixHintLen::new(56).unwrap(),
        }
    }

    fn roundtrip(msg: &v6::Message) -> v6::Message {
        let mut buf = Vec::new();
        msg.encode(&mut Encoder::new(&mut buf)).unwrap();
        v6::Message::decode(&mut Decoder::new(&buf)).unwrap()
    }

    #[test]
    fn solicit_carries_ia_pd_and_never_ia_na() {
        let msg = factory().solicit([1, 2, 3], Duration::ZERO);
        assert!(msg.opts().get(v6::OptionCode::IAPD).is_some());
        assert!(msg.opts().get(v6::OptionCode::IANA).is_none());
        assert_eq!(msg.msg_type(), MessageType::Solicit);

        // Golden packet: round-trips byte-for-byte through dhcproto.
        let decoded = roundtrip(&msg);
        assert_eq!(msg, decoded);
        assert!(decoded.opts().get(v6::OptionCode::IAPD).is_some());
        assert!(decoded.opts().get(v6::OptionCode::IANA).is_none());
    }

    #[test]
    fn request_carries_server_id_and_advertised_prefix() {
        let server_duid = Duid::new(vec![9, 9, 9]);
        let advertised = IAPrefix {
            preferred_lifetime: 1800,
            valid_lifetime: 3600,
            prefix_len: 56,
            prefix_ip: "2001:db8:abcd::".parse().unwrap(),
            opts: v6::DhcpOptions::new(),
        };
        let msg = factory().request(
            [1, 2, 3],
            Duration::from_millis(250),
            &server_duid,
            &advertised,
        );

        assert!(msg.opts().get(v6::OptionCode::IANA).is_none());
        match msg.opts().get(v6::OptionCode::ServerId) {
            Some(DhcpOption::ServerId(bytes)) => assert_eq!(bytes, server_duid.as_bytes()),
            other => panic!("expected ServerId, got {other:?}"),
        }
        assert_eq!(msg.advertised_iaprefix(), Some(advertised));

        let decoded = roundtrip(&msg);
        assert_eq!(msg, decoded);
    }

    #[test]
    fn renew_and_rebind_carry_current_prefix_no_ia_na() {
        let current = DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap());
        let server_duid = Duid::new(vec![9, 9, 9]);

        let renew = factory().renew([1, 2, 3], Duration::ZERO, &server_duid, &current);
        assert!(renew.opts().get(v6::OptionCode::ServerId).is_some());
        assert!(renew.opts().get(v6::OptionCode::IANA).is_none());

        let rebind = factory().rebind([1, 2, 3], Duration::ZERO, &current);
        assert!(rebind.opts().get(v6::OptionCode::ServerId).is_none());
        assert!(rebind.opts().get(v6::OptionCode::IANA).is_none());
    }

    #[test]
    fn extract_lease_reads_prefix_and_lifetimes() {
        let mut msg = v6::Message::new(MessageType::Reply);
        let mut ia_opts = v6::DhcpOptions::new();
        ia_opts.insert(DhcpOption::IAPrefix(IAPrefix {
            preferred_lifetime: 1800,
            valid_lifetime: 3600,
            prefix_len: 56,
            prefix_ip: "2001:db8:abcd::".parse().unwrap(),
            opts: v6::DhcpOptions::new(),
        }));
        msg.opts_mut().insert(DhcpOption::IAPD(v6::IAPD {
            id: 1,
            t1: 900,
            t2: 1440,
            opts: ia_opts,
        }));

        let lease = msg.iapd_lease().unwrap();
        assert_eq!(lease.prefix.net(), "2001:db8:abcd::/56".parse().unwrap());
        assert_eq!(lease.t1, 900);
        assert_eq!(lease.t2, 1440);
    }

    fn iaprefix(prefix: &str, prefix_len: u8, valid: u32, preferred: u32) -> IAPrefix {
        IAPrefix {
            preferred_lifetime: preferred,
            valid_lifetime: valid,
            prefix_len,
            prefix_ip: prefix.parse().unwrap(),
            opts: v6::DhcpOptions::new(),
        }
    }

    fn reply_with_prefixes(prefixes: Vec<IAPrefix>) -> v6::Message {
        let mut msg = v6::Message::new(MessageType::Reply);
        let mut ia_opts = v6::DhcpOptions::new();
        for p in prefixes {
            ia_opts.insert(DhcpOption::IAPrefix(p));
        }
        msg.opts_mut().insert(DhcpOption::IAPD(v6::IAPD {
            id: 1,
            t1: 900,
            t2: 1440,
            opts: ia_opts,
        }));
        msg
    }

    #[test]
    fn extract_lease_prefers_live_prefix_over_zero_lifetime_one() {
        // RFC 8415 §18.2.10.1 migration shape: the server returns the old
        // prefix with zero lifetimes alongside the new delegation, old
        // one listed first.
        let msg = reply_with_prefixes(vec![
            iaprefix("2001:db8:abcd::", 56, 0, 0),
            iaprefix("2001:db8:beef::", 56, 3600, 1800),
        ]);
        let lease = msg.iapd_lease().unwrap();
        assert_eq!(lease.prefix.net(), "2001:db8:beef::/56".parse().unwrap());
        assert_eq!(lease.valid_lifetime.0, LifetimeSeconds::Finite(3600));

        // Order must not matter.
        let msg = reply_with_prefixes(vec![
            iaprefix("2001:db8:beef::", 56, 3600, 1800),
            iaprefix("2001:db8:abcd::", 56, 0, 0),
        ]);
        assert_eq!(
            msg.iapd_lease().unwrap().prefix.net(),
            "2001:db8:beef::/56".parse().unwrap()
        );
    }

    #[test]
    fn extract_lease_all_zero_lifetimes_reads_as_withdrawal() {
        // A pure withdrawal (every prefix zero-lifetime) must still come
        // through with valid == 0 so the client takes the Lost path.
        let msg = reply_with_prefixes(vec![iaprefix("2001:db8:abcd::", 56, 0, 0)]);
        let lease = msg.iapd_lease().unwrap();
        assert_eq!(lease.prefix.net(), "2001:db8:abcd::/56".parse().unwrap());
        assert_eq!(lease.valid_lifetime.0, LifetimeSeconds::Finite(0));
    }

    #[test]
    fn extract_lease_picks_longest_lived_among_multiple_live_prefixes() {
        let msg = reply_with_prefixes(vec![
            iaprefix("2001:db8:aaaa::", 56, 600, 300),
            iaprefix("2001:db8:bbbb::", 56, 7200, 3600),
        ]);
        assert_eq!(
            msg.iapd_lease().unwrap().prefix.net(),
            "2001:db8:bbbb::/56".parse().unwrap()
        );
    }

    #[test]
    fn extract_lease_surfaces_no_prefix_avail_status() {
        let mut msg = v6::Message::new(MessageType::Reply);
        msg.opts_mut().insert(DhcpOption::IAPD(v6::IAPD {
            id: 1,
            t1: 0,
            t2: 0,
            opts: {
                let mut opts = v6::DhcpOptions::new();
                opts.insert(DhcpOption::StatusCode(v6::StatusCode {
                    status: Status::NoPrefixAvail,
                    msg: "no prefixes left".to_string(),
                }));
                opts
            },
        }));

        let err = msg.iapd_lease().unwrap_err();
        assert!(matches!(
            err,
            LeaseExtractError::Status {
                status: Status::NoPrefixAvail,
                ..
            }
        ));
    }

    #[test]
    fn server_response_describes_reply_with_lease() {
        let msg = reply_with_prefixes(vec![iaprefix("2001:db8:abcd::", 56, 3600, 1800)]);
        let response = ServerResponse::describe(&msg).unwrap();
        assert_eq!(response.kind, ServerResponseKind::Reply);
        assert_eq!(
            response.to_string(),
            "Reply: prefix 2001:db8:abcd::/56 T1 900 T2 1440 (valid 3600s, preferred 1800s)"
        );
    }

    #[test]
    fn server_response_describes_rejections() {
        let mut msg = v6::Message::new(MessageType::Reply);
        msg.opts_mut()
            .insert(DhcpOption::StatusCode(v6::StatusCode {
                status: Status::NoPrefixAvail,
                msg: "no prefixes left".to_string(),
            }));
        let response = ServerResponse::describe(&msg).unwrap();
        assert!(response.outcome.is_err());
        assert!(
            response
                .to_string()
                .starts_with("Reply: server returned status")
        );
    }

    #[test]
    fn server_response_ignores_client_originated_messages() {
        let msg = factory().solicit([1, 2, 3], Duration::ZERO);
        assert!(ServerResponse::describe(&msg).is_none());
    }
}
