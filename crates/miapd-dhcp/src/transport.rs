//! DHCPv6 UDP transport: client port 546, sending to
//! `ff02::1:2` (All_DHCP_Relay_Agents_and_Servers) port 547, bound to the
//! specific upstream interface — the destination is link-local multicast,
//! so the interface scope matters.

use async_trait::async_trait;
use miapd_core::types::{KernelInterfaceName, UpstreamInterface};
use socket2::{Domain, Protocol, Socket, Type};
use std::ffi::CString;
use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Duration;
use tokio::net::UdpSocket;

pub const CLIENT_PORT: u16 = dhcproto::v6::CLIENT_PORT;
pub const SERVER_PORT: u16 = dhcproto::v6::SERVER_PORT;
pub const ALL_DHCP_RELAY_AGENTS_AND_SERVERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);

#[async_trait]
pub trait Dhcp6Transport: Send + Sync {
    async fn send(&self, buf: &[u8]) -> io::Result<()>;

    /// Wait up to `timeout` for the next datagram; `None` on timeout.
    async fn recv(&self, timeout: Duration) -> io::Result<Option<Vec<u8>>>;
}

/// Real transport: a UDP socket bound to `upstream`'s link-layer scope.
/// `SO_BINDTODEVICE` scopes both send and receive to
/// the interface; the destination address additionally carries the
/// interface's scope id, since some stacks require it on the sockaddr for
/// a link-local multicast send even with `SO_BINDTODEVICE` set.
pub struct UdpTransport {
    socket: UdpSocket,
    dest: SocketAddrV6,
}

impl UdpTransport {
    pub fn bind(interface: &UpstreamInterface) -> io::Result<Self> {
        // The kernel knows EOS interfaces by their netdev names (`et49_1`,
        // `vlan100`, ...), not their CLI names — see
        // `InterfaceName::kernel_name`.
        let name = interface.name().kernel_name();
        let scope_id = Self::interface_index(&name)?;

        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.bind_device(Some(name.as_str().as_bytes()))?;
        socket.bind(&SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, CLIENT_PORT, 0, 0).into())?;
        socket.set_nonblocking(true)?;

        Ok(Self {
            socket: UdpSocket::from_std(socket.into())?,
            dest: SocketAddrV6::new(ALL_DHCP_RELAY_AGENTS_AND_SERVERS, SERVER_PORT, 0, scope_id),
        })
    }

    fn interface_index(name: &KernelInterfaceName) -> io::Result<u32> {
        let c_name = CString::new(name.as_str())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // Safety: `if_nametoindex` only reads `c_name` for the duration of
        // the call; `c_name` is a valid NUL-terminated string until
        // dropped.
        let idx = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        if idx == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(idx)
        }
    }
}

#[async_trait]
impl Dhcp6Transport for UdpTransport {
    async fn send(&self, buf: &[u8]) -> io::Result<()> {
        self.socket.send_to(buf, SocketAddr::V6(self.dest)).await?;
        Ok(())
    }

    async fn recv(&self, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        let mut buf = vec![0u8; 1500];
        match tokio::time::timeout(timeout, self.socket.recv(&mut buf)).await {
            Ok(Ok(n)) => {
                buf.truncate(n);
                Ok(Some(buf))
            }
            Ok(Err(e)) => Err(e),
            Err(_elapsed) => Ok(None),
        }
    }
}

/// A canned inbound datagram for [`MockTransport`].
enum MockIncoming {
    /// Delivered byte-for-byte.
    Verbatim(Vec<u8>),
    /// A server reply: its transaction id is overwritten with that of the
    /// most recent send when it is delivered, as a real server would
    /// echo it.
    Reply(Vec<u8>),
}

/// Hardware-free transport for state-machine tests: a queue of canned
/// inbound datagrams and a record of everything sent. `recv` on an empty
/// queue waits out its timeout, so tests that need timing run under
/// tokio's paused clock.
#[derive(Default)]
pub struct MockTransport {
    outgoing: std::sync::Mutex<Vec<Vec<u8>>>,
    incoming: std::sync::Mutex<std::collections::VecDeque<MockIncoming>>,
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a datagram to be returned unchanged by a later `recv`.
    pub fn push_incoming(&self, datagram: Vec<u8>) {
        self.incoming
            .lock()
            .expect("mock transport mutex poisoned")
            .push_back(MockIncoming::Verbatim(datagram));
    }

    /// Queue an encoded server message that answers whatever the client
    /// sent last (see [`MockIncoming::Reply`]).
    pub fn push_reply(&self, datagram: Vec<u8>) {
        self.incoming
            .lock()
            .expect("mock transport mutex poisoned")
            .push_back(MockIncoming::Reply(datagram));
    }

    /// Everything sent so far, in order.
    pub fn sent(&self) -> Vec<Vec<u8>> {
        self.outgoing
            .lock()
            .expect("mock transport mutex poisoned")
            .clone()
    }
}

#[async_trait]
impl Dhcp6Transport for MockTransport {
    async fn send(&self, buf: &[u8]) -> io::Result<()> {
        self.outgoing
            .lock()
            .expect("mock transport mutex poisoned")
            .push(buf.to_vec());
        Ok(())
    }

    async fn recv(&self, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        let next = self
            .incoming
            .lock()
            .expect("mock transport mutex poisoned")
            .pop_front();
        match next {
            Some(MockIncoming::Verbatim(datagram)) => Ok(Some(datagram)),
            Some(MockIncoming::Reply(mut datagram)) => {
                // DHCPv6 header: msg-type (1 byte), then the 3-byte xid.
                let outgoing = self.outgoing.lock().expect("mock transport mutex poisoned");
                if let (Some(last), true) = (outgoing.last(), datagram.len() >= 4) {
                    if last.len() >= 4 {
                        datagram[1..4].copy_from_slice(&last[1..4]);
                    }
                }
                Ok(Some(datagram))
            }
            None => {
                tokio::time::sleep(timeout).await;
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn mock_transport_records_sends_and_replays_incoming() {
        let transport = MockTransport::new();
        transport.send(&[1, 2, 3]).await.unwrap();
        assert_eq!(transport.sent(), vec![vec![1, 2, 3]]);

        transport.push_incoming(vec![9, 9]);
        let received = transport.recv(Duration::from_secs(1)).await.unwrap();
        assert_eq!(received, Some(vec![9, 9]));

        let empty = transport.recv(Duration::from_secs(1)).await.unwrap();
        assert_eq!(empty, None);
    }
}
