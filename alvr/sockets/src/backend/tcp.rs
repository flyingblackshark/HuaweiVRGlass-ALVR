use crate::LOCAL_IP;

use super::{SocketReader, SocketWriter};
use alvr_common::{anyhow::Result, con_bail, ConResult, HandleTryAgain, ToCon};
use alvr_session::{DscpTos, SocketBufferSize};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    time::Duration,
};

const BUFFERED_TCP_CAPACITY: usize = 64 * 1024;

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
) -> ConResult<(TcpStream, TcpStream)> {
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

    Ok((socket.try_clone().to_con()?, socket))
}

pub fn connect_to_client(
    timeout: Duration,
    client_ips: &[IpAddr],
    port: u16,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) -> ConResult<(TcpStream, TcpStream)> {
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

    Ok((socket.try_clone().to_con()?, socket))
}

impl SocketWriter for TcpStream {
    fn send(&mut self, buffer: &[u8]) -> Result<()> {
        self.write_all(buffer)?;

        Ok(())
    }
}

impl SocketReader for TcpStream {
    fn recv(&mut self, buffer: &mut [u8]) -> ConResult<usize> {
        Read::read(self, buffer).handle_try_again()
    }

    fn peek(&mut self, buffer: &mut [u8]) -> ConResult<usize> {
        TcpStream::peek(self, buffer).handle_try_again()
    }
}

pub struct BufferedTcpReader {
    stream: TcpStream,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
}

impl BufferedTcpReader {
    pub fn new(stream: TcpStream) -> Self {
        Self::with_capacity(stream, BUFFERED_TCP_CAPACITY)
    }

    pub(crate) fn with_capacity(stream: TcpStream, capacity: usize) -> Self {
        Self {
            stream,
            buf: vec![0; capacity.max(1)],
            pos: 0,
            filled: 0,
        }
    }

    fn read_more(&mut self) -> ConResult<usize> {
        loop {
            match Read::read(&mut self.stream, &mut self.buf[self.filled..]) {
                Ok(0) => con_bail!("TCP stream closed by peer"),
                Ok(n) => {
                    self.filled += n;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).handle_try_again(),
            }
        }
    }
}

impl SocketReader for BufferedTcpReader {
    fn recv(&mut self, buffer: &mut [u8]) -> ConResult<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }

        if self.pos == self.filled {
            self.pos = 0;
            self.filled = 0;
            self.read_more()?;
        }

        let available = self.filled - self.pos;
        let to_copy = available.min(buffer.len());
        buffer[..to_copy].copy_from_slice(&self.buf[self.pos..self.pos + to_copy]);
        self.pos += to_copy;

        if self.pos == self.filled {
            self.pos = 0;
            self.filled = 0;
        }

        Ok(to_copy)
    }

    fn peek(&mut self, buffer: &mut [u8]) -> ConResult<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }

        while self.filled - self.pos < buffer.len() {
            if self.pos == self.filled {
                self.pos = 0;
                self.filled = 0;
            } else if self.pos > 0 {
                let available = self.filled - self.pos;
                self.buf.copy_within(self.pos..self.filled, 0);
                self.pos = 0;
                self.filled = available;
            }

            if self.buf.len() < buffer.len() {
                self.buf.resize(buffer.len(), 0);
            }

            self.read_more()?;
        }

        buffer.copy_from_slice(&self.buf[self.pos..self.pos + buffer.len()]);

        Ok(buffer.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use std::thread;

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        res.unwrap_or_else(|e| panic!("unexpected ConnectionError: {e}"))
    }

    fn unwrap_con_err<T>(res: ConResult<T>) -> ConnectionError {
        match res {
            Err(e) => e,
            Ok(_) => panic!("expected ConnectionError, got Ok"),
        }
    }

    fn connected_tcp_pair(read_timeout: Duration) -> (TcpStream, BufferedTcpReader) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let client = TcpStream::connect(addr).unwrap();
        client.set_nodelay(true).unwrap();

        let (server, _) = listener.accept().unwrap();
        server.set_read_timeout(Some(read_timeout)).unwrap();
        server.set_nodelay(true).unwrap();

        (client, BufferedTcpReader::new(server))
    }

    #[test]
    fn peek_reassembles_one_byte_fragmented_prefix_without_try_again() {
        let (mut writer, mut reader) = connected_tcp_pair(Duration::from_secs(2));
        let prefix: [u8; 18] = core::array::from_fn(|i| (i as u8) + 1);
        let payload = b"hello-huawei-vr-glass";

        let sender = thread::spawn(move || {
            for byte in prefix {
                writer.write_all(&[byte]).unwrap();
                writer.flush().unwrap();
                thread::sleep(Duration::from_millis(2));
            }
            writer.write_all(payload).unwrap();
            writer.flush().unwrap();
        });

        let mut peeked = [0u8; 18];
        let count = unwrap_con(reader.peek(&mut peeked));
        assert_eq!(count, 18);
        assert_eq!(peeked, prefix);

        // Second peek should return the same prefix without advancing the cursor.
        let mut peeked_again = [0u8; 18];
        let count_again = unwrap_con(reader.peek(&mut peeked_again));
        assert_eq!(count_again, 18);
        assert_eq!(peeked_again, prefix);

        // Recv should consume the prefix followed by the payload.
        let total = prefix.len() + payload.len();
        let mut received = vec![0u8; total];
        let mut cursor = 0;
        while cursor < total {
            cursor += unwrap_con(reader.recv(&mut received[cursor..]));
        }
        assert_eq!(&received[..18], &prefix);
        assert_eq!(&received[18..], payload);

        sender.join().unwrap();
    }

    #[test]
    fn peek_preserves_partial_prefix_across_read_timeout() {
        let (mut writer, mut reader) = connected_tcp_pair(Duration::from_millis(50));
        let prefix: [u8; 18] = core::array::from_fn(|i| (i as u8) + 10);

        writer.write_all(&prefix[..7]).unwrap();
        writer.flush().unwrap();

        let mut peeked = [0u8; 18];
        let err = unwrap_con_err(reader.peek(&mut peeked));
        assert!(
            matches!(err, ConnectionError::TryAgain(_)),
            "expected TryAgain on timeout, got: {err}"
        );

        // Send the remaining 11 bytes after timeout and verify the initial 7 bytes were preserved.
        writer.write_all(&prefix[7..]).unwrap();
        writer.flush().unwrap();

        let count = unwrap_con(reader.peek(&mut peeked));
        assert_eq!(count, 18);
        assert_eq!(peeked, prefix);

        let mut received = [0u8; 18];
        let mut cursor = 0;
        while cursor < 18 {
            cursor += unwrap_con(reader.recv(&mut received[cursor..]));
        }
        assert_eq!(received, prefix);
    }

    #[test]
    fn peek_and_recv_return_disconnect_error_on_eof() {
        // EOF on empty stream during peek
        {
            let (writer, mut reader) = connected_tcp_pair(Duration::from_secs(1));
            drop(writer);

            let mut buf = [0u8; 18];
            let err = unwrap_con_err(reader.peek(&mut buf));
            assert!(
                matches!(err, ConnectionError::Other(_)),
                "expected ConnectionError::Other on EOF peek, got: {err}"
            );
        }

        // EOF mid-prefix during peek
        {
            let (mut writer, mut reader) = connected_tcp_pair(Duration::from_secs(1));
            writer.write_all(&[1, 2, 3, 4, 5]).unwrap();
            writer.flush().unwrap();
            drop(writer);

            let mut buf = [0u8; 18];
            let err = unwrap_con_err(reader.peek(&mut buf));
            assert!(
                matches!(err, ConnectionError::Other(_)),
                "expected ConnectionError::Other on truncated EOF peek, got: {err}"
            );
        }

        // EOF on empty stream during recv
        {
            let (writer, mut reader) = connected_tcp_pair(Duration::from_secs(1));
            drop(writer);

            let mut buf = [0u8; 18];
            let err = unwrap_con_err(reader.recv(&mut buf));
            assert!(
                matches!(err, ConnectionError::Other(_)),
                "expected ConnectionError::Other on EOF recv, got: {err}"
            );
        }
    }

    #[test]
    fn compaction_works_across_small_buffer_boundary() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut writer = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();

        // Use a small 32-byte buffer to force compaction across multiple 18-byte prefixes.
        let mut reader = BufferedTcpReader::with_capacity(server, 32);

        let data: Vec<u8> = (0..90u8).collect();
        writer.write_all(&data).unwrap();
        writer.flush().unwrap();

        let mut offset = 0;
        while offset < data.len() {
            let mut peeked = [0u8; 18];
            assert_eq!(unwrap_con(reader.peek(&mut peeked)), 18);
            assert_eq!(&peeked[..], &data[offset..offset + 18]);

            let mut chunk = [0u8; 18];
            let mut cursor = 0;
            while cursor < 18 {
                cursor += unwrap_con(reader.recv(&mut chunk[cursor..]));
            }
            assert_eq!(&chunk[..], &data[offset..offset + 18]);
            offset += 18;
        }
    }
}
