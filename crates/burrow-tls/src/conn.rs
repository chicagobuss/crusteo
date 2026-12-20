//! A connection that may or may not be over TLS, as a port that takes both
//! has them.

use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, tcp};
use tokio_rustls::TlsStream;

#[derive(Debug)]
pub enum Conn {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl Conn {
    fn tcp(&self) -> &TcpStream {
        match self {
            Conn::Plain(stream) => stream,
            Conn::Tls(stream) => stream.get_ref().0,
        }
    }

    /// Whether nobody on the network can read it: it is over TLS, or never
    /// leaves this host.
    pub fn is_private(&self) -> bool {
        let here = || {
            let tcp = self.tcp();
            Some(on_this_host(
                tcp.peer_addr().ok()?.ip(),
                tcp.local_addr().ok()?.ip(),
            ))
        };
        matches!(self, Conn::Tls(_)) || here().unwrap_or(false)
    }

    /// Both directions at once, as [`TcpStream::split`].
    pub fn split(&mut self) -> (ReadHalf<'_>, WriteHalf<'_>) {
        match self {
            Conn::Plain(stream) => {
                let (read, write) = stream.split();
                (ReadHalf::Plain(read), WriteHalf::Plain(write))
            }
            Conn::Tls(stream) => {
                let shared = Shared(Arc::new(Mutex::new(stream.as_mut())));
                (ReadHalf::Tls(shared.clone()), WriteHalf::Tls(shared))
            }
        }
    }
}

/// Whether `peer`, connected to the address `here`, is on this host. A
/// daemon listening only on a VPN's address has its own host's clients come
/// from that address, not loopback.
fn on_this_host(peer: IpAddr, here: IpAddr) -> bool {
    let peer = peer.to_canonical();
    peer.is_loopback() || peer == here.to_canonical()
}

/// A TLS stream held by both its halves. Not [`tokio::io::split`], which
/// hides the connection under it from [`ReadHalf::is_reset`].
#[derive(Clone)]
pub struct Shared<'a>(Arc<Mutex<&'a mut TlsStream<TcpStream>>>);

impl<'a> Shared<'a> {
    fn lock(&self) -> MutexGuard<'_, &'a mut TlsStream<TcpStream>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AsyncRead for Shared<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut **self.lock()).poll_read(cx, buf)
    }
}

impl AsyncWrite for Shared<'_> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut **self.lock()).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut **self.lock()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut **self.lock()).poll_shutdown(cx)
    }
}

impl ReadHalf<'_> {
    /// Whether the peer, which has stopped sending, is gone altogether: it
    /// then resets the connection once something is written to it.
    pub fn is_reset(&self) -> bool {
        let reset = |tcp: &TcpStream| {
            let read = tcp.try_read(&mut [0; 512]);
            !matches!(tcp.take_error(), Ok(None))
                || read.is_err_and(|err| err.kind() != io::ErrorKind::WouldBlock)
        };
        match self {
            Self::Plain(half) => reset(half.as_ref()),
            Self::Tls(shared) => reset(shared.lock().get_ref().0),
        }
    }
}

pub enum ReadHalf<'a> {
    Plain(tcp::ReadHalf<'a>),
    Tls(Shared<'a>),
}

pub enum WriteHalf<'a> {
    Plain(tcp::WriteHalf<'a>),
    Tls(Shared<'a>),
}

macro_rules! reads {
    ($name:ty) => {
        impl AsyncRead for $name {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                match self.get_mut() {
                    Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
                    Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
                }
            }
        }
    };
}

macro_rules! writes {
    ($name:ty) => {
        impl AsyncWrite for $name {
            fn poll_write(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                match self.get_mut() {
                    Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
                    Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
                }
            }

            fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                match self.get_mut() {
                    Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
                    Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
                }
            }

            fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                match self.get_mut() {
                    Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
                    Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
                }
            }
        }
    };
}

reads!(Conn);
writes!(Conn);
reads!(ReadHalf<'_>);
writes!(WriteHalf<'_>);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_is_on_this_host_by_loopback_or_by_the_address_it_connected_to() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let vpn = ip("192.0.2.10");
        for here in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "::ffff:192.0.2.10"] {
            assert!(on_this_host(ip(here), vpn), "{here}");
        }
        for other in ["192.0.2.11", "::ffff:192.0.2.11", "2001:db8::1"] {
            assert!(!on_this_host(ip(other), vpn), "{other}");
        }
    }
}
