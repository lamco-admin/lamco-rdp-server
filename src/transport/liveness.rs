//! Telling abandoned connection attempts from live ones.
//!
//! The accept loop serves one session at a time, so attempts that arrive
//! meanwhile wait in the OS backlog. When the session ends, some of those
//! were given up on long ago (the client already closed) and some are a
//! client that reconnected a few milliseconds earlier and is still waiting.
//! Dropping them all threw away legitimate reconnects; serving them all
//! handed out one dead session per abandoned attempt.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

use super::listener::AsyncRdpStream;

/// How long to wait for a queued attempt to either speak or show it closed.
/// A peer that already hung up reports end-of-stream immediately; a live one
/// has usually sent its X.224 Connection Request by the time it was accepted.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1);

pub(crate) enum Liveness {
    /// The peer closed or reset before we got to it.
    Closed,
    /// The peer is still connected. Any bytes read by the probe are replayed
    /// to the next reader.
    Open(Box<dyn AsyncRdpStream>),
}

pub(crate) async fn probe(mut stream: Box<dyn AsyncRdpStream>) -> Liveness {
    let mut buf = vec![0u8; 512];
    // `read` is cancel-safe: a timed-out read has consumed nothing.
    match tokio::time::timeout(PROBE_TIMEOUT, stream.read(&mut buf)).await {
        Err(_elapsed) => Liveness::Open(stream),
        Ok(Ok(0) | Err(_)) => Liveness::Closed,
        Ok(Ok(n)) => {
            buf.truncate(n);
            Liveness::Open(replaying(buf, stream))
        }
    }
}

/// `stream` with `prefix`, already read from it, put back in front.
pub(crate) fn replaying(
    prefix: Vec<u8>,
    inner: Box<dyn AsyncRdpStream>,
) -> Box<dyn AsyncRdpStream> {
    Box::new(ReplayStream {
        prefix,
        pos: 0,
        inner,
    })
}

/// Yields the bytes the probe already read before reading from `inner` again.
struct ReplayStream {
    prefix: Vec<u8>,
    pos: usize,
    inner: Box<dyn AsyncRdpStream>,
}

impl AsyncRead for ReplayStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let start = self.pos;
            let n = (self.prefix.len() - start).min(buf.remaining());
            buf.put_slice(&self.prefix[start..start + n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ReplayStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;

    #[tokio::test]
    async fn closed_peer_is_dropped() {
        let (client, server) = duplex(64);
        drop(client);
        assert!(matches!(probe(Box::new(server)).await, Liveness::Closed));
    }

    #[tokio::test]
    async fn silent_open_peer_is_kept() {
        let (_client, server) = duplex(64);
        assert!(matches!(probe(Box::new(server)).await, Liveness::Open(_)));
    }

    #[tokio::test]
    async fn bytes_read_by_the_probe_are_replayed_in_order() {
        let (mut client, server) = duplex(64);
        client.write_all(b"\x03\x00\x00\x13").await.unwrap();
        let Liveness::Open(mut stream) = probe(Box::new(server)).await else {
            panic!("a peer that sent data must be kept");
        };
        client.write_all(b"rest").await.unwrap();
        drop(client);
        let mut got = Vec::new();
        stream.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"\x03\x00\x00\x13rest");
    }
}
