use crate::backend::{tcp, SocketReader, SocketWriter};

use super::CONTROL_PORT;
use alvr_common::{anyhow::Result, con_bail, ConResult, ToCon};
use alvr_session::SocketBufferSize;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    marker::PhantomData,
    mem,
    net::{IpAddr, TcpListener, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

// This corresponds to the length of the payload
const FRAMED_PREFIX_LENGTH: usize = mem::size_of::<u32>();

struct RecvState {
    packet_length: usize, // contains length prefix
    packet_cursor: usize, // counts also the length prefix bytes
}

fn framed_send<S: Serialize>(
    socket: &mut Arc<TcpStream>,
    buffer: &mut Vec<u8>,
    packet: &S,
) -> Result<()> {
    let serialized_size = bincode::serialized_size(&packet)? as usize;
    let packet_size = serialized_size + FRAMED_PREFIX_LENGTH;

    if buffer.len() < packet_size {
        buffer.resize(packet_size, 0);
    }

    buffer[0..FRAMED_PREFIX_LENGTH].copy_from_slice(&(serialized_size as u32).to_be_bytes());
    bincode::serialize_into(&mut buffer[FRAMED_PREFIX_LENGTH..packet_size], &packet)?;

    socket.send(&buffer[0..packet_size])?;

    Ok(())
}

fn framed_recv<R: DeserializeOwned>(
    socket: &mut Arc<TcpStream>,
    buffer: &mut Vec<u8>,
    maybe_recv_state: &mut Option<RecvState>,
    timeout: Duration,
) -> ConResult<R> {
    let deadline = Instant::now() + timeout;

    let recv_state_mut = if let Some(state) = maybe_recv_state {
        state
    } else {
        let mut payload_length_bytes = [0; FRAMED_PREFIX_LENGTH];

        loop {
            let count = socket.peek(&mut payload_length_bytes)?;
            if count == 0 {
                con_bail!("Connection closed by peer");
            } else if count == FRAMED_PREFIX_LENGTH {
                break;
            } else if Instant::now() > deadline {
                return alvr_common::try_again();
            }
        }

        let packet_length =
            FRAMED_PREFIX_LENGTH + u32::from_be_bytes(payload_length_bytes) as usize;

        if buffer.len() < packet_length {
            buffer.resize(packet_length, 0);
        }

        maybe_recv_state.insert(RecvState {
            packet_length,
            packet_cursor: 0,
        })
    };

    loop {
        let count =
            socket.recv(&mut buffer[recv_state_mut.packet_cursor..recv_state_mut.packet_length])?;
        if count == 0 {
            con_bail!("Connection closed by peer");
        }
        recv_state_mut.packet_cursor += count;

        if recv_state_mut.packet_cursor == recv_state_mut.packet_length {
            break;
        } else if Instant::now() > deadline {
            return alvr_common::try_again();
        }
    }

    let packet = bincode::deserialize(&buffer[FRAMED_PREFIX_LENGTH..recv_state_mut.packet_length])
        .to_con()?;

    *maybe_recv_state = None;

    Ok(packet)
}

pub struct ControlSocketSender<T> {
    inner: Arc<TcpStream>,
    buffer: Vec<u8>,
    _phantom: PhantomData<T>,
}

impl<S: Serialize> ControlSocketSender<S> {
    pub fn send(&mut self, packet: &S) -> Result<()> {
        framed_send(&mut self.inner, &mut self.buffer, packet)
    }
}

pub struct ControlSocketReceiver<T> {
    inner: Arc<TcpStream>,
    buffer: Vec<u8>,
    recv_state: Option<RecvState>,
    _phantom: PhantomData<T>,
}

impl<R: DeserializeOwned> ControlSocketReceiver<R> {
    pub fn recv(&mut self, timeout: Duration) -> ConResult<R> {
        framed_recv(
            &mut self.inner,
            &mut self.buffer,
            &mut self.recv_state,
            timeout,
        )
    }
}

pub fn get_server_listener(timeout: Duration) -> Result<TcpListener> {
    let listener = tcp::bind(
        timeout,
        CONTROL_PORT,
        None,
        SocketBufferSize::Default,
        SocketBufferSize::Default,
    )?;

    Ok(listener)
}

// Proto-control-socket that can send and receive any packet. After the split, only the packets of
// the specified types can be exchanged
pub struct ProtoControlSocket {
    inner: Arc<TcpStream>,
}

pub enum PeerType<'a> {
    AnyClient(Vec<IpAddr>),
    Server(&'a TcpListener),
}

impl ProtoControlSocket {
    pub fn connect_to(timeout: Duration, peer: PeerType<'_>) -> ConResult<(Self, IpAddr)> {
        let socket = match peer {
            PeerType::AnyClient(ips) => {
                tcp::connect_to_client(
                    timeout,
                    &ips,
                    CONTROL_PORT,
                    SocketBufferSize::Default,
                    SocketBufferSize::Default,
                )?
                .0
            }
            PeerType::Server(listener) => tcp::accept_from_server(listener, None, timeout)?.0,
        };

        let peer_ip = socket.peer_addr().to_con()?.ip();

        Ok((Self { inner: socket }, peer_ip))
    }

    pub fn send<S: Serialize>(&mut self, packet: &S) -> Result<()> {
        framed_send(&mut self.inner, &mut vec![], packet)
    }

    pub fn recv<R: DeserializeOwned>(&mut self, timeout: Duration) -> ConResult<R> {
        framed_recv(&mut self.inner, &mut vec![], &mut None, timeout)
    }

    pub fn split<S: Serialize, R: DeserializeOwned>(
        self,
        timeout: Duration,
    ) -> Result<(ControlSocketSender<S>, ControlSocketReceiver<R>)> {
        self.inner.set_read_timeout(Some(timeout))?;

        Ok((
            ControlSocketSender {
                inner: Arc::clone(&self.inner),
                buffer: vec![],
                _phantom: PhantomData,
            },
            ControlSocketReceiver {
                inner: self.inner,
                buffer: vec![],
                recv_state: None,
                _phantom: PhantomData,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use std::io::Write;
    use std::net::{Ipv4Addr, Shutdown};
    use std::thread;

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        res.unwrap_or_else(|e| panic!("unexpected ConnectionError: {e}"))
    }

    fn loopback_proto_pair(timeout: Duration) -> (ProtoControlSocket, ProtoControlSocket) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_thread = thread::spawn(move || {
            let socket = unwrap_con(tcp::accept_from_server(&listener, None, timeout)).0;
            ProtoControlSocket { inner: socket }
        });

        let client_socket = unwrap_con(tcp::connect_to_client(
            timeout,
            &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port,
            SocketBufferSize::Default,
            SocketBufferSize::Default,
        ))
        .0;

        let server_proto = server_thread.join().unwrap();
        (
            ProtoControlSocket {
                inner: client_socket,
            },
            server_proto,
        )
    }

    #[test]
    fn control_socket_normal_exchange() {
        let timeout = Duration::from_secs(1);
        let (client_proto, server_proto) = loopback_proto_pair(timeout);

        let (mut client_tx, mut client_rx) = client_proto.split::<String, String>(timeout).unwrap();
        let (mut server_tx, mut server_rx) = server_proto.split::<String, String>(timeout).unwrap();

        assert!(Arc::ptr_eq(&client_tx.inner, &client_rx.inner));
        assert!(Arc::ptr_eq(&server_tx.inner, &server_rx.inner));

        client_tx.send(&"hello server".to_string()).unwrap();
        assert_eq!(unwrap_con(server_rx.recv(timeout)), "hello server");

        server_tx.send(&"hello client".to_string()).unwrap();
        assert_eq!(unwrap_con(client_rx.recv(timeout)), "hello client");
    }

    #[test]
    fn control_socket_clean_peer_shutdown_bails_immediately() {
        let timeout = Duration::from_secs(2);
        let (client_proto, server_proto) = loopback_proto_pair(timeout);

        let (client_tx, client_rx) = client_proto.split::<String, String>(timeout).unwrap();
        let (_server_tx, mut server_rx) = server_proto.split::<String, String>(timeout).unwrap();

        drop(client_tx);
        drop(client_rx);

        let start = Instant::now();
        let err = server_rx.recv(timeout).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "recv should bail immediately on EOF, took {:?}",
            start.elapsed()
        );
        assert!(matches!(err, ConnectionError::Other(_)));
        assert!(
            err.to_string().contains("Connection closed by peer"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn control_socket_mid_frame_eof_bails_immediately() {
        let timeout = Duration::from_secs(2);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_thread = thread::spawn(move || {
            let socket = unwrap_con(tcp::accept_from_server(&listener, None, timeout)).0;
            ProtoControlSocket { inner: socket }
        });

        let mut raw_client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let server_proto = server_thread.join().unwrap();
        let (_server_tx, mut server_rx) = server_proto.split::<String, String>(timeout).unwrap();

        // Write a 4-byte length prefix claiming 64 bytes, then only 4 bytes of payload, then EOF
        raw_client.write_all(&64u32.to_be_bytes()).unwrap();
        raw_client.write_all(&[1, 2, 3, 4]).unwrap();
        raw_client.shutdown(Shutdown::Write).unwrap();
        drop(raw_client);

        let start = Instant::now();
        let err = server_rx.recv(timeout).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "recv should bail immediately on mid-frame EOF, took {:?}",
            start.elapsed()
        );
        assert!(matches!(err, ConnectionError::Other(_)));
        assert!(
            err.to_string().contains("Connection closed by peer"),
            "unexpected error: {err}"
        );
    }
}
