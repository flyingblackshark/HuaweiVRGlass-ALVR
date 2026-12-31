use crate::LOCAL_IP;

use super::{SocketReader, SocketWriter};
use alvr_common::{anyhow::Result, con_bail, ConResult, HandleTryAgain, ToCon};
use alvr_session::{DscpTos, SocketBufferSize};
use std::{
    io::Read,
    io::Write,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::Arc,
    time::Duration,
};

pub fn bind(
    timeout: Duration,
    port: u16,
    dscp: Option<DscpTos>,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) -> Result<TcpListener> {
    let socket = TcpListener::bind((LOCAL_IP, port))?.into();

    crate::set_socket_buffers(&socket, send_buffer_bytes, recv_buffer_bytes).ok();

    crate::set_dscp(&socket, dscp);

    socket.set_read_timeout(Some(timeout))?;

    Ok(socket.into())
}

pub fn accept_from_server(
    listener: &TcpListener,
    server_ip: Option<IpAddr>,
    timeout: Duration,
) -> ConResult<(Arc<TcpStream>, Arc<TcpStream>)> {
    // Uses timeout set during bind()
    let (socket, server_address) = listener.accept().handle_try_again()?;

    if let Some(ip) = server_ip {
        if server_address.ip() != ip {
            con_bail!(
                "Connected to wrong client: Expected: {ip}, Found {}",
                server_address.ip()
            );
        }
    }

    socket.set_read_timeout(Some(timeout)).to_con()?;
    socket.set_nodelay(true).to_con()?;

    let socket = Arc::new(socket);

    Ok((Arc::clone(&socket), socket))
}

pub fn connect_to_client(
    timeout: Duration,
    client_ips: &[IpAddr],
    port: u16,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) -> ConResult<(Arc<TcpStream>, Arc<TcpStream>)> {
    let split_timeout = timeout / client_ips.len() as u32;

    let mut res = alvr_common::try_again();
    for ip in client_ips {
        res = TcpStream::connect_timeout(&SocketAddr::new(*ip, port), split_timeout)
            .handle_try_again();

        if res.is_ok() {
            break;
        }
    }
    let socket = res?.into();

    crate::set_socket_buffers(&socket, send_buffer_bytes, recv_buffer_bytes).ok();
    socket.set_read_timeout(Some(timeout)).to_con()?;

    let socket = TcpStream::from(socket);

    socket.set_nodelay(true).to_con()?;

    let socket = Arc::new(socket);

    Ok((Arc::clone(&socket), socket))
}

impl SocketWriter for Arc<TcpStream> {
    fn send(&mut self, buffer: &[u8]) -> Result<()> {
        Write::write_all(&mut self.as_ref(), buffer)?;

        Ok(())
    }
}

impl SocketReader for Arc<TcpStream> {
    fn recv(&mut self, buffer: &mut [u8]) -> ConResult<usize> {
        let count = Read::read(&mut self.as_ref(), buffer).handle_try_again()?;
        if !buffer.is_empty() && count == 0 {
            con_bail!("Connection closed by peer");
        }

        Ok(count)
    }

    fn peek(&self, buffer: &mut [u8]) -> ConResult<usize> {
        let count = TcpStream::peek(self, buffer).handle_try_again()?;
        if !buffer.is_empty() && count == 0 {
            con_bail!("Connection closed by peer");
        }

        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use std::net::{Ipv4Addr, Shutdown};
    use std::thread;

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        res.unwrap_or_else(|e| panic!("unexpected ConnectionError: {e}"))
    }

    fn loopback_pair(timeout: Duration) -> (Arc<TcpStream>, Arc<TcpStream>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(false).unwrap();

        let server_thread = thread::spawn(move || accept_from_server(&listener, None, timeout));
        let (client_send, client_recv) = unwrap_con(connect_to_client(
            timeout,
            &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port,
            SocketBufferSize::Default,
            SocketBufferSize::Default,
        ));
        assert!(Arc::ptr_eq(&client_send, &client_recv));

        let (server_send, server_recv) = unwrap_con(server_thread.join().unwrap());
        assert!(Arc::ptr_eq(&server_send, &server_recv));

        (client_send, server_recv)
    }

    #[test]
    fn tcp_arc_read_peek_timeout_and_empty_buffer() {
        let (mut client, mut server) = loopback_pair(Duration::from_millis(50));

        // Empty buffer must not be treated as EOF
        assert_eq!(unwrap_con(server.peek(&mut [])), 0);
        assert_eq!(unwrap_con(server.recv(&mut [])), 0);

        // Timeout maps to ConnectionError::TryAgain
        let mut buf = [0u8; 4];
        assert!(matches!(
            server.peek(&mut buf),
            Err(ConnectionError::TryAgain(_))
        ));
        assert!(matches!(
            server.recv(&mut buf),
            Err(ConnectionError::TryAgain(_))
        ));

        // Normal write, peek, and read
        client.send(b"ping").unwrap();
        assert_eq!(unwrap_con(server.peek(&mut buf)), 4);
        assert_eq!(&buf, b"ping");
        buf = [0u8; 4];
        assert_eq!(unwrap_con(server.recv(&mut buf)), 4);
        assert_eq!(&buf, b"ping");
    }

    #[test]
    fn tcp_arc_eof_bails_on_peek_and_recv() {
        let (client, mut server) = loopback_pair(Duration::from_secs(2));
        client.shutdown(Shutdown::Write).unwrap();
        drop(client);

        let mut buf = [0u8; 4];
        let peek_err = server.peek(&mut buf).unwrap_err();
        assert!(matches!(peek_err, ConnectionError::Other(_)));
        assert!(
            peek_err.to_string().contains("Connection closed by peer"),
            "unexpected error: {peek_err}"
        );

        let recv_err = server.recv(&mut buf).unwrap_err();
        assert!(matches!(recv_err, ConnectionError::Other(_)));
        assert!(
            recv_err.to_string().contains("Connection closed by peer"),
            "unexpected error: {recv_err}"
        );
    }
}
