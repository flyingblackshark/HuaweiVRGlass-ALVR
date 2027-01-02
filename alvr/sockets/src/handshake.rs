use crate::{
    CLIENT_PORT, SERVER_PORT,
    tcp::{accept_from_server, bind, connect_to_client},
};
use alvr_common::{
    ConResult, HandleTryAgain, ToCon,
    anyhow::{Result, bail},
    con_bail,
};
use bincode::config;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::{self, Read, Write},
    mem,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    time::{Duration, Instant},
};

// This corresponds to the length of the payload
const FRAMED_PREFIX_LENGTH: usize = mem::size_of::<u32>();

/// Default maximum handshake frame payload size (1 MiB), large enough for post-trust
/// `StreamConfigPacket` payloads while preventing unbounded memory allocation.
pub const DEFAULT_MAX_HANDSHAKE_FRAME_SIZE: usize = 1024 * 1024;

/// Tight maximum frame payload size (8 KiB) for unauthenticated `DirectConnectRequest` frames.
pub const DIRECT_CONNECT_MAX_FRAME_SIZE: usize = 8 * 1024;

struct ReadTimeoutGuard<'a> {
    socket: &'a mut TcpStream,
    original_timeout: Option<Duration>,
}

impl<'a> ReadTimeoutGuard<'a> {
    fn new(socket: &'a mut TcpStream) -> Self {
        let original_timeout = socket.read_timeout().ok().flatten();
        Self {
            socket,
            original_timeout,
        }
    }
}

impl Drop for ReadTimeoutGuard<'_> {
    fn drop(&mut self) {
        let _ = self.socket.set_read_timeout(self.original_timeout);
    }
}

fn read_exact_with_deadline(
    socket: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
) -> ConResult<()> {
    let mut cursor = 0;

    while cursor < buf.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return alvr_common::try_again();
        }

        socket.set_read_timeout(Some(remaining)).to_con()?;

        match socket.read(&mut buf[cursor..]) {
            Ok(0) => con_bail!("Connection closed by peer"),
            Ok(count) => cursor += count,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).handle_try_again(),
        }
    }

    Ok(())
}

fn framed_send<S: Serialize>(
    socket: &mut TcpStream,
    buffer: &mut Vec<u8>,
    packet: &S,
) -> Result<()> {
    buffer.resize(FRAMED_PREFIX_LENGTH, 0);

    let encoded_size = bincode::serde::encode_into_std_write(packet, buffer, config::standard())?;
    let Ok(encoded_size_u32) = u32::try_from(encoded_size) else {
        bail!("Handshake frame size {encoded_size} exceeds u32::MAX");
    };

    buffer[0..FRAMED_PREFIX_LENGTH].copy_from_slice(&encoded_size_u32.to_le_bytes());

    socket.write_all(buffer)?;

    Ok(())
}

fn framed_recv<R: DeserializeOwned, const MAX_PAYLOAD_SIZE: usize>(
    socket: &mut TcpStream,
    timeout: Duration,
) -> ConResult<R> {
    let deadline = Instant::now() + timeout;
    let timeout_guard = ReadTimeoutGuard::new(socket);

    let mut payload_size_bytes = [0u8; FRAMED_PREFIX_LENGTH];
    read_exact_with_deadline(timeout_guard.socket, &mut payload_size_bytes, deadline)?;

    let payload_size = u32::from_le_bytes(payload_size_bytes) as usize;
    if payload_size > MAX_PAYLOAD_SIZE {
        con_bail!(
            "Handshake frame size {payload_size} exceeds maximum allowed {MAX_PAYLOAD_SIZE} bytes"
        );
    }

    let mut payload = vec![0u8; payload_size];
    read_exact_with_deadline(timeout_guard.socket, &mut payload, deadline)?;

    let (packet, _) = bincode::serde::decode_from_slice(
        &payload,
        config::standard().with_limit::<MAX_PAYLOAD_SIZE>(),
    )
    .to_con()?;

    Ok(packet)
}

pub fn get_server_listener(timeout: Duration) -> Result<TcpListener> {
    let listener = bind(timeout, CLIENT_PORT)?;

    Ok(listener)
}

pub fn get_client_listener(timeout: Duration) -> Result<TcpListener> {
    let listener = bind(timeout, SERVER_PORT)?;

    Ok(listener)
}

pub struct HandshakeConnection {
    pub(crate) inner: TcpStream,
}

pub enum PeerType<'a> {
    AnyClient(Vec<IpAddr>),
    Server(&'a TcpListener),
    SpecificServer(&'a TcpListener, IpAddr),
    DirectClient(&'a TcpListener),
}

impl HandshakeConnection {
    pub fn connect_to(timeout: Duration, peer: PeerType<'_>) -> ConResult<(Self, IpAddr)> {
        let socket = match peer {
            PeerType::AnyClient(ips) => connect_to_client(timeout, &ips, CLIENT_PORT)?,
            PeerType::Server(listener) => accept_from_server(listener, None, timeout)?,
            PeerType::SpecificServer(listener, expected_ip) => {
                accept_from_server(listener, Some(expected_ip), timeout)?
            }
            PeerType::DirectClient(listener) => accept_from_server(listener, None, timeout)?,
        };

        let peer_ip = socket.peer_addr().to_con()?.ip();

        Ok((Self { inner: socket }, peer_ip))
    }

    pub fn connect_direct(
        connect_timeout: Duration,
        io_timeout: Duration,
        addr: SocketAddr,
    ) -> ConResult<(Self, IpAddr)> {
        let socket = TcpStream::connect_timeout(&addr, connect_timeout).handle_try_again()?;
        socket.set_read_timeout(Some(io_timeout)).to_con()?;
        socket.set_nodelay(true).to_con()?;

        let peer_ip = socket.peer_addr().to_con()?.ip();

        Ok((Self { inner: socket }, peer_ip))
    }

    pub fn send<S: Serialize>(&mut self, packet: &S) -> Result<()> {
        framed_send(&mut self.inner, &mut vec![], packet)
    }

    pub fn recv<R: DeserializeOwned>(&mut self, timeout: Duration) -> ConResult<R> {
        self.recv_with_limit::<R, DEFAULT_MAX_HANDSHAKE_FRAME_SIZE>(timeout)
    }

    pub fn recv_with_limit<R: DeserializeOwned, const MAX_PAYLOAD_SIZE: usize>(
        &mut self,
        timeout: Duration,
    ) -> ConResult<R> {
        framed_recv::<R, MAX_PAYLOAD_SIZE>(&mut self.inner, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use std::net::Ipv4Addr;

    fn connected_handshake_pair() -> (TcpStream, HandshakeConnection) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.set_nodelay(true).unwrap();
        server.set_nodelay(true).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        (client, HandshakeConnection { inner: server })
    }

    #[test]
    fn rejects_u32_max_prefix_immediately_without_allocating() {
        let (mut client, mut server) = connected_handshake_pair();
        client.write_all(&u32::MAX.to_le_bytes()).unwrap();
        client.flush().unwrap();

        let start = Instant::now();
        let res =
            server.recv_with_limit::<String, DIRECT_CONNECT_MAX_FRAME_SIZE>(Duration::from_secs(2));
        assert!(matches!(res, Err(ConnectionError::Other(_))));
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn rejects_http_probe_prefix_immediately() {
        let (mut client, mut server) = connected_handshake_pair();
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        client.flush().unwrap();

        let start = Instant::now();
        let res =
            server.recv_with_limit::<String, DIRECT_CONNECT_MAX_FRAME_SIZE>(Duration::from_secs(2));
        assert!(matches!(res, Err(ConnectionError::Other(_))));
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        res.unwrap_or_else(|e| panic!("unexpected connection error: {e}"))
    }

    #[test]
    fn enforces_custom_per_call_frame_limit() {
        let (client, mut server) = connected_handshake_pair();
        let mut client_conn = HandshakeConnection { inner: client };
        let small = "hello".to_owned();
        client_conn.send(&small).unwrap();
        let received: String =
            unwrap_con(server.recv_with_limit::<String, 64>(Duration::from_secs(1)));
        assert_eq!(received, small);

        // Oversized payload for 64-byte cap fails, while larger cap succeeds on a fresh stream.
        let large = "x".repeat(128);
        client_conn.send(&large).unwrap();
        let err = server.recv_with_limit::<String, 64>(Duration::from_secs(1));
        assert!(matches!(err, Err(ConnectionError::Other(_))));

        let (client2, mut server2) = connected_handshake_pair();
        let mut client_conn2 = HandshakeConnection { inner: client2 };
        client_conn2.send(&large).unwrap();
        let received_large: String = unwrap_con(server2.recv(Duration::from_secs(1)));
        assert_eq!(received_large, large);
    }

    #[test]
    fn enforces_bincode_deserialization_limit_on_crafted_payload() {
        let (mut client, mut server) = connected_handshake_pair();
        // bincode standard() encodes String length as a varint: 253 followed by u64::MAX
        // (9 bytes total on the wire, well under 64 bytes, but claiming huge allocation).
        let mut crafted_payload = vec![253u8];
        crafted_payload.extend_from_slice(&u64::MAX.to_le_bytes());

        let mut frame = Vec::new();
        frame.extend_from_slice(&(crafted_payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crafted_payload);
        client.write_all(&frame).unwrap();
        client.flush().unwrap();

        let res = server.recv_with_limit::<String, 64>(Duration::from_secs(1));
        assert!(matches!(res, Err(ConnectionError::Other(_))));
    }

    #[test]
    fn partial_prefix_times_out_cleanly_within_deadline() {
        let (mut client, mut server) = connected_handshake_pair();
        // Send only 2 bytes of the 4-byte length prefix and stall.
        client.write_all(&[0x05, 0x00]).unwrap();
        client.flush().unwrap();

        let timeout = Duration::from_millis(80);
        let start = Instant::now();
        let res = server.recv_with_limit::<String, DIRECT_CONNECT_MAX_FRAME_SIZE>(timeout);
        let elapsed = start.elapsed();

        assert!(matches!(res, Err(ConnectionError::TryAgain(_))));
        assert!(elapsed >= Duration::from_millis(50));
        assert!(elapsed < Duration::from_millis(500));
    }
}
