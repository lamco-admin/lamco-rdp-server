//! The dispatcher's listeners, presented to IronRDP as a connection source.
//!
//! IronRDP applies the connection policy (queue, refuse, or take over) to
//! connections that arrive while a session is live, and only if it is the one
//! accepting them. This adapter lets it accept from every listener the
//! dispatcher owns, whatever the transport.

use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    time::{Duration, Instant},
};

use futures::stream::{FuturesUnordered, StreamExt};
use ironrdp_server::{ConnectionSource, IncomingConnection, TransportTls};

use super::listener::{
    AcceptedConnection, AcceptorMode, AsyncRdpStream, Listener, PeerAddr, TransportError,
};

/// A session this young cannot be taken over: a newcomer waits in the OS
/// backlog until it has passed. mstsc opens two connections 1 ms apart and
/// abandons one, and which one it abandons varies. Where the server has no
/// authentication to ask of a newcomer, the spare would look like a takeover
/// and end the session it belongs to. It can't be refused either, because it
/// may be the real connection that arrived second. Waiting handles both orders:
/// the abandoned one is served and closes at once, and the real one is still
/// queued and is served next.
const SESSION_SETTLE: Duration = Duration::from_secs(5);

/// How many connections handed to IronRDP while a session was live are
/// remembered by tag. Nearly all of them are refused or abandoned, and only the
/// one that takes over is looked up again.
const REMEMBERED_PEERS: usize = 32;

/// How long to wait after a listener fails before reporting it, so that a
/// failure which repeats at once, such as running out of file descriptors, is
/// not retried in a tight loop.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

pub(crate) struct ListenerSource {
    listeners: Vec<Box<dyn Listener>>,
    next_tag: u64,
    peers: VecDeque<(u64, PeerAddr)>,
    settle: Duration,
    settling_until: Option<Instant>,
}

impl ListenerSource {
    pub(crate) fn new(listeners: Vec<Box<dyn Listener>>) -> Self {
        Self::with_settle(listeners, SESSION_SETTLE)
    }

    fn with_settle(listeners: Vec<Box<dyn Listener>>, settle: Duration) -> Self {
        Self {
            listeners,
            next_tag: 1,
            peers: VecDeque::new(),
            settle,
            settling_until: None,
        }
    }

    pub(crate) fn transport_names(&self) -> Vec<&'static str> {
        self.listeners.iter().map(|l| l.transport_name()).collect()
    }

    pub(crate) fn listeners_mut(&mut self) -> &mut [Box<dyn Listener>] {
        &mut self.listeners
    }

    /// The next connection from any listener, as the listener produced it.
    pub(crate) async fn accept_raw(
        &mut self,
    ) -> (
        &'static str,
        Result<Option<AcceptedConnection>, TransportError>,
    ) {
        let mut accepts: FuturesUnordered<_> = self
            .listeners
            .iter_mut()
            .map(|l| {
                let name = l.transport_name();
                async move { (name, l.accept().await) }
            })
            .collect();
        match accepts.next().await {
            Some(next) => next,
            None => std::future::pending().await,
        }
    }

    /// A session is starting: until it has settled, a newcomer waits.
    pub(crate) fn session_started(&mut self) {
        self.settling_until = Some(Instant::now() + self.settle);
    }

    pub(crate) fn session_ended(&mut self) {
        self.settling_until = None;
    }

    /// What `accepted` is to IronRDP. With `remember`, its peer is kept so the
    /// tag IronRDP returns for a connection that takes over leads back to it.
    pub(crate) fn incoming(
        &mut self,
        accepted: AcceptedConnection,
        remember: bool,
    ) -> IncomingConnection<Box<dyn AsyncRdpStream>> {
        let AcceptedConnection {
            peer,
            stream,
            mode,
            local,
        } = accepted;
        let tls = match mode {
            AcceptorMode::Standard => TransportTls::Managed,
            // The stream is already TLS-terminated, typically by the WSS
            // layer, so IronRDP skips its own handshake.
            AcceptorMode::PreAuthenticated => TransportTls::AlreadyDone,
        };
        let tag = self.next_tag;
        self.next_tag += 1;

        let mut incoming = IncomingConnection::new(stream, tls, socket_addr(&peer)).with_tag(tag);
        if let Some(local) = local {
            incoming = incoming.with_local_addr(local);
        }
        if remember {
            if self.peers.len() == REMEMBERED_PEERS {
                self.peers.pop_front();
            }
            self.peers.push_back((tag, peer));
        }
        incoming
    }

    /// The peer of the connection IronRDP returned under `tag`.
    pub(crate) fn peer_for(&mut self, tag: u64) -> Option<PeerAddr> {
        let at = self.peers.iter().position(|(t, _)| *t == tag)?;
        self.peers.remove(at).map(|(_, peer)| peer)
    }
}

/// The address IronRDP can use for the cooldown on a client it just replaced.
/// A Unix socket or an AF_VSOCK peer has none.
fn socket_addr(peer: &PeerAddr) -> Option<SocketAddr> {
    match peer {
        PeerAddr::Tcp(addr) | PeerAddr::WebSocket { peer: addr, .. } => Some(*addr),
        PeerAddr::Unix(_) | PeerAddr::Vsock { .. } => None,
    }
}

#[async_trait::async_trait]
impl ConnectionSource for ListenerSource {
    type Stream = Box<dyn AsyncRdpStream>;

    async fn accept(&mut self) -> io::Result<Option<IncomingConnection<Self::Stream>>> {
        // Not accepting is what makes a newcomer wait: it stays in the OS
        // backlog, where the drain after the session finds it if the session
        // ends first.
        if let Some(until) = self.settling_until {
            tokio::time::sleep_until(tokio::time::Instant::from_std(until)).await;
        }
        let (name, accepted) = self.accept_raw().await;
        match accepted {
            Ok(Some(accepted)) => Ok(Some(self.incoming(accepted, true))),
            Ok(None) => Ok(None),
            Err(error) => {
                tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                Err(io::Error::other(format!("{name} listener: {error}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;

    use super::*;

    fn connection(peer: PeerAddr) -> AcceptedConnection {
        let (_client, server) = duplex(64);
        AcceptedConnection::standard(peer, Box::new(server))
    }

    /// Yields its one connection, then waits forever like a real listener.
    struct OneShot(Option<AcceptedConnection>);

    #[async_trait::async_trait]
    impl Listener for OneShot {
        fn transport_name(&self) -> &'static str {
            "test"
        }

        async fn accept(&mut self) -> Result<Option<AcceptedConnection>, TransportError> {
            match self.0.take() {
                Some(accepted) => Ok(Some(accepted)),
                None => std::future::pending().await,
            }
        }
    }

    fn one_connection_source() -> ListenerSource {
        ListenerSource::new(vec![Box::new(OneShot(Some(connection(PeerAddr::Unix(
            "/run/a".into(),
        )))))])
    }

    #[test]
    fn only_peers_with_an_ip_address_get_one() {
        let tcp: SocketAddr = "192.168.1.5:50000".parse().unwrap();
        assert_eq!(socket_addr(&PeerAddr::Tcp(tcp)), Some(tcp));
        assert_eq!(
            socket_addr(&PeerAddr::WebSocket {
                peer: tcp,
                origin: None
            }),
            Some(tcp)
        );
        assert_eq!(socket_addr(&PeerAddr::Unix("/run/rdp".into())), None);
        assert_eq!(socket_addr(&PeerAddr::Vsock { cid: 2, port: 3389 }), None);
    }

    #[test]
    fn the_tag_leads_back_to_the_peer_even_without_an_ip_address() {
        let mut source = ListenerSource::new(Vec::new());
        let first = source.incoming(connection(PeerAddr::Unix("/run/a".into())), true);
        let second = source.incoming(connection(PeerAddr::Vsock { cid: 3, port: 1 }), true);
        assert_ne!(first.tag, second.tag);

        let found = source.peer_for(second.tag).expect("remembered");
        assert!(matches!(found, PeerAddr::Vsock { cid: 3, port: 1 }));
        // Found once, then forgotten.
        assert!(source.peer_for(second.tag).is_none());
        assert!(source.peer_for(first.tag).is_some());
    }

    #[test]
    fn connections_the_loop_handles_itself_are_not_remembered() {
        let mut source = ListenerSource::new(Vec::new());
        let incoming = source.incoming(connection(PeerAddr::Unix("/run/a".into())), false);
        assert!(source.peer_for(incoming.tag).is_none());
    }

    #[test]
    fn the_oldest_remembered_peer_is_dropped_first() {
        let mut source = ListenerSource::new(Vec::new());
        let first = source.incoming(connection(PeerAddr::Unix("/run/0".into())), true);
        for n in 1..=REMEMBERED_PEERS {
            source.incoming(connection(PeerAddr::Unix(format!("/run/{n}"))), true);
        }
        assert!(source.peer_for(first.tag).is_none());
    }

    #[tokio::test]
    async fn a_connection_that_arrives_while_the_session_settles_waits() {
        let mut source = ListenerSource::with_settle(
            vec![Box::new(OneShot(Some(connection(PeerAddr::Unix(
                "/run/a".into(),
            )))))],
            Duration::from_millis(300),
        );
        source.session_started();
        // Nothing is accepted inside the settle window.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), source.accept())
                .await
                .is_err()
        );
        // The connection was not lost: it is accepted once the session has settled.
        let incoming = tokio::time::timeout(Duration::from_secs(2), source.accept())
            .await
            .expect("accepted after the settle window")
            .expect("no error")
            .expect("a connection");
        assert_eq!(incoming.tag, 1);
    }

    #[tokio::test]
    async fn once_the_session_has_ended_connections_are_accepted_at_once() {
        let mut source = one_connection_source();
        source.session_started();
        source.session_ended();
        let incoming = tokio::time::timeout(Duration::from_millis(100), source.accept())
            .await
            .expect("no waiting")
            .expect("no error")
            .expect("a connection");
        assert_eq!(incoming.tag, 1);
        assert!(incoming.peer.is_none());
    }
}
