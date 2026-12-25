use bytes::{Buf, Bytes, BytesMut};
use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::UdpSocket,
    sync::{mpsc, Mutex},
};

const UDP_BUFFER_SIZE: usize = 17480; // 17kb
                                      // const UDP_TIMEOUT: u64 = 10 * 1000; // 10sec
const CHANNEL_LEN: usize = 100;

/// An I/O object representing a UDP socket listening for incoming connections.
///
/// This object can be converted into a stream of incoming connections for
/// various forms of processing.
///
/// # Examples
///
/// ```no_run
/// use udp_stream::UdpListener;
///
/// use std::{io, net::SocketAddr, error::Error, str::FromStr};
/// # async fn process_socket<T>(_socket: T) {}
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn Error>> {
///     let mut listener = UdpListener::bind(SocketAddr::from_str("127.0.0.1:8080")?).await?;
///
///     loop {
///         let (socket, _) = listener.accept().await?;
///         process_socket(socket).await;
///     }
/// }
/// ```
pub struct UdpListener {
    handler: tokio::task::JoinHandle<()>,
    receiver: Arc<Mutex<mpsc::Receiver<(UdpStream, SocketAddr)>>>,
    local_addr: SocketAddr,
}

impl Drop for UdpListener {
    fn drop(&mut self) {
        self.handler.abort();
    }
}

impl UdpListener {
    /// Binds the `UdpListener` to the given local address.
    pub async fn bind(local_addr: SocketAddr) -> io::Result<Self> {
        let udp_socket = UdpSocket::bind(local_addr).await?;
        Self::from_tokio(udp_socket).await
    }
    /// Creates a `UdpListener` from an existing `tokio::net::UdpSocket`.
    pub async fn from_tokio(udp_socket: UdpSocket) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel(CHANNEL_LEN);
        let local_addr = udp_socket.local_addr()?;

        let handler = tokio::spawn(async move {
            let mut streams: HashMap<SocketAddr, mpsc::Sender<Bytes>> = HashMap::new();
            let socket = Arc::new(udp_socket);
            let (drop_tx, mut drop_rx) = mpsc::channel(1);

            let mut buf = BytesMut::with_capacity(UDP_BUFFER_SIZE * 3);
            loop {
                if buf.capacity() < UDP_BUFFER_SIZE {
                    buf.reserve(UDP_BUFFER_SIZE * 3);
                }
                tokio::select! {
                    Some(peer_addr) = drop_rx.recv() => {
                        streams.remove(&peer_addr);
                    }
                    Ok((len, peer_addr)) = socket.recv_buf_from(&mut buf) => {
                        match streams.get_mut(&peer_addr) {
                            Some(child_tx) => {
                                match child_tx.try_send(buf.copy_to_bytes(len)) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        log::debug!("dropping datagram from {peer_addr}: peer queue full");
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        streams.remove(&peer_addr);
                                    }
                                }
                            }
                            None => {
                                let permit = match tx.try_reserve() {
                                    Ok(permit) => permit,
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        buf.advance(len);
                                        log::debug!("dropping datagram from {peer_addr}: accept queue full");
                                        continue;
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                                };
                                let (child_tx, child_rx) = mpsc::channel(CHANNEL_LEN);
                                if let Err(err) = child_tx.send(buf.copy_to_bytes(len)).await {
                                    log::error!("child_tx.send {:?}", err);
                                    continue;
                                }
                                let udp_stream = UdpStream {
                                    local_addr,
                                    peer_addr,
                                    receiver: Arc::new(Mutex::new(child_rx)),
                                    socket: socket.clone(),
                                    connected: false,
                                    handler: None,
                                    drop: Some(drop_tx.clone()),
                                    remaining: None,
                                };
                                permit.send((udp_stream, peer_addr));
                                streams.insert(peer_addr, child_tx);
                            }
                        }
                    }
                }
            }
        });
        Ok(Self {
            handler,
            receiver: Arc::new(Mutex::new(rx)),
            local_addr,
        })
    }

    ///Returns the local address that this socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }

    /// Accepts a new incoming UDP connection.
    pub async fn accept(&self) -> io::Result<(UdpStream, SocketAddr)> {
        self.receiver
            .lock()
            .await
            .recv()
            .await
            .ok_or(io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

/// An I/O object representing a UDP stream connected to a remote endpoint.
///
/// A UDP stream can either be created by connecting to an endpoint, via the
/// [`connect`] method, or by [accepting] a connection from a [listener].
///
/// [`connect`]: struct.UdpStream.html#method.connect
/// [accepting]: struct.UdpListener.html#method.accept
/// [listener]: struct.UdpListener.html
#[derive(Debug)]
pub struct UdpStream {
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    receiver: Arc<Mutex<mpsc::Receiver<Bytes>>>,
    socket: Arc<tokio::net::UdpSocket>,
    connected: bool,
    handler: Option<tokio::task::JoinHandle<()>>,
    drop: Option<mpsc::Sender<SocketAddr>>,
    remaining: Option<Bytes>,
}

impl Drop for UdpStream {
    fn drop(&mut self) {
        if let Some(handler) = &self.handler {
            handler.abort()
        }

        if let Some(drop) = &self.drop {
            let _ = drop.try_send(self.peer_addr);
        };
    }
}

impl UdpStream {
    /// Create a new UDP stream connected to the specified address.
    ///
    /// This function will create a new UDP socket and attempt to connect it to
    /// the `addr` provided. The returned future will be resolved once the
    /// stream has successfully connected, or it will return an error if one
    /// occurs.
    pub async fn connect(addr: SocketAddr) -> Result<Self, tokio::io::Error> {
        let local_addr: SocketAddr = if addr.is_ipv4() {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        };
        let socket = UdpSocket::bind(local_addr).await?;
        socket.connect(addr).await?;
        Self::from_tokio(socket, addr).await
    }
    /// Creates a new UdpStream from a tokio::net::UdpSocket.
    /// This function is intended to be used to wrap a UDP socket from the tokio library.
    /// The socket may be connected or unconnected. If the socket is connected,
    /// `peer_addr` must match the peer specified by `UdpSocket::connect`.
    pub async fn from_tokio(
        socket: UdpSocket,
        peer_addr: SocketAddr,
    ) -> Result<Self, tokio::io::Error> {
        let connected = match socket.peer_addr() {
            Ok(actual_peer) if actual_peer == peer_addr => true,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "UDP socket is connected to a different peer",
                ));
            }
            Err(_) => false,
        };
        let socket = Arc::new(socket);

        let local_addr = socket.local_addr()?;

        let (child_tx, child_rx) = mpsc::channel(CHANNEL_LEN);

        let socket_inner = socket.clone();

        let handler = tokio::spawn(async move {
            let mut buf = BytesMut::with_capacity(UDP_BUFFER_SIZE);
            while let Ok((len, received_addr)) = socket_inner.clone().recv_buf_from(&mut buf).await
            {
                if received_addr != peer_addr {
                    buf.clear();
                    continue;
                }
                if child_tx.send(buf.copy_to_bytes(len)).await.is_err() {
                    break;
                }

                if buf.capacity() < UDP_BUFFER_SIZE {
                    buf.reserve(UDP_BUFFER_SIZE * 3);
                }
            }
        });

        Ok(UdpStream {
            local_addr,
            peer_addr,
            receiver: Arc::new(Mutex::new(child_rx)),
            socket: socket.clone(),
            connected,
            handler: Some(handler),
            drop: None,
            remaining: None,
        })
    }

    pub fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.peer_addr)
    }
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
    pub fn shutdown(&self) {
        if let Some(drop) = &self.drop {
            let _ = drop.try_send(self.peer_addr);
        };
    }
}

impl AsyncRead for UdpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut ReadBuf,
    ) -> Poll<io::Result<()>> {
        if let Some(remaining) = self.remaining.as_mut() {
            if buf.remaining() < remaining.len() {
                buf.put_slice(&remaining.split_to(buf.remaining())[..]);
            } else {
                buf.put_slice(&remaining[..]);
                self.remaining = None;
            }
            return Poll::Ready(Ok(()));
        }

        let receiver = self.receiver.clone();
        let mut socket = match Pin::new(&mut Box::pin(receiver.lock())).poll(cx) {
            Poll::Ready(socket) => socket,
            Poll::Pending => return Poll::Pending,
        };

        match socket.poll_recv(cx) {
            Poll::Ready(Some(mut inner_buf)) => {
                if buf.remaining() < inner_buf.len() {
                    self.remaining = Some(inner_buf.split_off(buf.remaining()));
                };
                buf.put_slice(&inner_buf[..]);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for UdpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = if self.connected {
            self.socket.poll_send(cx, buf)
        } else {
            self.socket.poll_send_to(cx, buf, self.peer_addr)
        };
        match result {
            Poll::Ready(Ok(r)) => Poll::Ready(Ok(r)),
            Poll::Ready(Err(e)) => {
                if let Some(drop) = &self.drop {
                    let _ = drop.try_send(self.peer_addr);
                };
                Poll::Ready(Err(e))
            }
            Poll::Pending => Poll::Pending,
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::timeout,
    };

    async fn send(socket: &UdpSocket, addr: SocketAddr, data: &[u8]) {
        socket.send_to(data, addr).await.unwrap();
    }

    #[tokio::test]
    async fn connected_stream_uses_send_for_connected_socket() {
        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();

        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect(echo_addr).await.unwrap();
        let mut stream = UdpStream::from_tokio(socket, echo_addr).await.unwrap();

        stream.write_all(b"x").await.unwrap();
        let mut received = [0];
        let stream_addr = stream.local_addr().unwrap();
        echo.recv(&mut received).await.unwrap();
        assert_eq!(received[0], b'x');

        echo.send_to(b"y", stream_addr).await.unwrap();
        let mut reply = [0];
        timeout(Duration::from_secs(2), stream.read_exact(&mut reply))
            .await
            .expect("connected stream stalled")
            .unwrap();
        assert_eq!(reply[0], b'y');
    }

    #[tokio::test]
    async fn connect_creates_a_connected_stream() {
        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();

        let mut stream = UdpStream::connect(echo_addr).await.unwrap();
        stream.write_all(b"z").await.unwrap();

        let mut received = [0];
        let stream_addr = stream.local_addr().unwrap();
        echo.recv(&mut received).await.unwrap();
        assert_eq!(received[0], b'z');

        echo.send_to(b"q", stream_addr).await.unwrap();
        let mut reply = [0];
        timeout(Duration::from_secs(2), stream.read_exact(&mut reply))
            .await
            .expect("connected stream stalled")
            .unwrap();
        assert_eq!(reply[0], b'q');
    }

    async fn expect_byte(stream: &mut UdpStream, expected: u8) {
        let mut byte = [0];
        timeout(Duration::from_secs(2), stream.read_exact(&mut byte))
            .await
            .expect("listener stalled")
            .unwrap();
        assert_eq!(byte[0], expected);
    }

    #[tokio::test]
    async fn full_peer_queue_does_not_block_other_peers() {
        let listener = UdpListener::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let slow = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let active = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        send(&slow, addr, b"s").await;
        let (_slow_stream, _) = listener.accept().await.unwrap();
        send(&active, addr, b"a").await;
        let (mut active_stream, _) = listener.accept().await.unwrap();
        expect_byte(&mut active_stream, b'a').await;

        for _ in 0..CHANNEL_LEN + 20 {
            send(&slow, addr, b"s").await;
            tokio::task::yield_now().await;
        }
        send(&active, addr, b"b").await;
        expect_byte(&mut active_stream, b'b').await;
    }

    #[tokio::test]
    async fn full_accept_queue_does_not_block_existing_peers() {
        let listener = UdpListener::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let active = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        send(&active, addr, b"a").await;
        let (mut active_stream, _) = listener.accept().await.unwrap();
        expect_byte(&mut active_stream, b'a').await;

        let mut peers = Vec::new();
        for _ in 0..CHANNEL_LEN + 20 {
            let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            send(&peer, addr, b"n").await;
            peers.push(peer);
            tokio::task::yield_now().await;
        }
        send(&active, addr, b"b").await;
        expect_byte(&mut active_stream, b'b').await;
    }
}
