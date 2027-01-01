use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::LOCAL_IP;
use alvr_common::{ConResult, HandleTryAgain, ToCon, anyhow::Result, con_bail, parking_lot::Mutex};
use socket2::Socket;
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    mem,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::Arc,
    time::Duration,
};

pub const SHARD_PREFIX_SIZE: usize = SHARD_COMMON_PREFIX_SIZE + mem::size_of::<u32>(); // shard size
const READ_BUFFER_CAPACITY: usize = 64 * 1024;

pub fn bind(timeout: Duration, port: u16) -> Result<TcpListener> {
    let socket: Socket = TcpListener::bind((LOCAL_IP, port))?.into();

    socket.set_read_timeout(Some(timeout))?;

    Ok(socket.into())
}

pub fn accept_from_server(
    listener: &TcpListener,
    server_ip: Option<IpAddr>,
    timeout: Duration,
) -> ConResult<TcpStream> {
    // Uses timeout set during bind()
    let (socket, server_address) = listener.accept().handle_try_again()?;

    if let Some(ip) = server_ip
        && server_address.ip() != ip
    {
        con_bail!(
            "Connected to wrong client: Expected: {ip}, Found {}",
            server_address.ip()
        );
    }

    socket.set_read_timeout(Some(timeout)).to_con()?;
    socket.set_nodelay(true).to_con()?;

    Ok(socket)
}

pub fn connect_to_client(
    timeout: Duration,
    client_ips: &[IpAddr],
    port: u16,
) -> ConResult<TcpStream> {
    let split_timeout = timeout / client_ips.len() as u32;

    let mut res = alvr_common::try_again();
    for ip in client_ips {
        res = TcpStream::connect_timeout(&SocketAddr::new(*ip, port), split_timeout)
            .handle_try_again();

        if res.is_ok() {
            break;
        }
    }
    let socket = res?;

    socket.set_read_timeout(Some(timeout)).to_con()?;
    socket.set_nodelay(true).to_con()?;

    Ok(socket)
}

pub struct MultiplexedTcpWriter {
    inner: Mutex<Arc<Socket>>,
    max_packet_size: usize,
}

impl MultiplexedSocketWriter for MultiplexedTcpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn send(&self, stream_id: u16, packet_index: u32, buffer: &mut Vec<u8>) -> Result<()> {
        super::send_sharded(
            buffer,
            SHARD_PREFIX_SIZE,
            self.max_packet_size,
            stream_id,
            packet_index,
            |shard| {
                let shard_size = (shard.len() - SHARD_PREFIX_SIZE) as u32;
                shard[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
                    .copy_from_slice(&shard_size.to_le_bytes());

                self.inner.lock().as_ref().write_all(shard)?;

                Ok(())
            },
        )
    }
}

struct TcpReadBuffer {
    inner: Arc<Socket>,
    buffer: Box<[u8]>,
    pos: usize,
    len: usize,
}

impl TcpReadBuffer {
    fn new(inner: Arc<Socket>, capacity: usize) -> Self {
        Self {
            inner,
            buffer: vec![0; capacity].into_boxed_slice(),
            pos: 0,
            len: 0,
        }
    }

    fn fill(&mut self) -> ConResult {
        let size = loop {
            match self.inner.as_ref().read(&mut self.buffer) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                res => break res.handle_try_again()?,
            }
        };

        if size == 0 {
            con_bail!("Connection closed by peer");
        }

        self.pos = 0;
        self.len = size;

        Ok(())
    }

    fn next_chunk(&mut self, max_len: usize) -> ConResult<&[u8]> {
        if self.pos == self.len {
            self.fill()?;
        }

        let to_take = max_len.min(self.len - self.pos);
        let start = self.pos;
        self.pos += to_take;

        Ok(&self.buffer[start..start + to_take])
    }
}

struct PayloadRecvState {
    prefix: ShardPrefix,
    shard_payload_size: usize,
    payload_cursor: usize,
    should_discard: bool,
}

enum ShardRecvState {
    ReadingHeader {
        bytes: [u8; SHARD_PREFIX_SIZE],
        cursor: usize,
    },
    ReadingPayload(PayloadRecvState),
}

impl ShardRecvState {
    fn reading_header() -> Self {
        Self::ReadingHeader {
            bytes: [0; SHARD_PREFIX_SIZE],
            cursor: 0,
        }
    }
}

struct InProgressPacket {
    packet_index: u32,
    buffer: Vec<u8>, // contains the prefix
    shards_count: usize,
    received_shards_count: usize,
}

pub struct MultiplexedTcpReader {
    read_buf: TcpReadBuffer,
    max_packet_size: usize,
    shard_recv_state: ShardRecvState,
    in_progress_packets: HashMap<u16, InProgressPacket>,
    discarded_packets: HashMap<u16, u32>,
}

impl MultiplexedSocketReader for MultiplexedTcpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let max_shard_data_size = self.max_packet_size - SHARD_PREFIX_SIZE;

        if let ShardRecvState::ReadingHeader { bytes, cursor } = &mut self.shard_recv_state {
            while *cursor < SHARD_PREFIX_SIZE {
                let chunk = self.read_buf.next_chunk(SHARD_PREFIX_SIZE - *cursor)?;
                bytes[*cursor..*cursor + chunk.len()].copy_from_slice(chunk);
                *cursor += chunk.len();
            }

            let prefix = ShardPrefix::read(bytes);
            let shard_payload_size = u32::from_le_bytes(
                bytes[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
                    .try_into()
                    .unwrap(),
            ) as usize;

            if prefix.shard_index >= prefix.shards_count || shard_payload_size > max_shard_data_size
            {
                con_bail!(
                    "Invalid shard {} of {} with size {shard_payload_size}",
                    prefix.shard_index,
                    prefix.shards_count
                );
            }

            self.shard_recv_state = ShardRecvState::ReadingPayload(PayloadRecvState {
                prefix,
                shard_payload_size,
                payload_cursor: 0,
                should_discard: false,
            });
        }

        let ShardRecvState::ReadingPayload(shard_recv_state_mut) = &mut self.shard_recv_state
        else {
            unreachable!();
        };

        let stream_id = shard_recv_state_mut.prefix.stream_id;
        let packet_index = shard_recv_state_mut.prefix.packet_index;
        let shard_index = shard_recv_state_mut.prefix.shard_index;
        let shards_count = shard_recv_state_mut.prefix.shards_count;

        if !shard_recv_state_mut.should_discard {
            if let Some(queues) = stream_queues.get(&stream_id) {
                if self.discarded_packets.get(&stream_id) == Some(&packet_index) {
                    shard_recv_state_mut.should_discard = true;
                } else {
                    let is_new_packet = !self
                        .in_progress_packets
                        .get(&stream_id)
                        .is_some_and(|packet| packet.packet_index == packet_index);

                    if is_new_packet {
                        self.discarded_packets.remove(&stream_id);

                        if shard_index != 0 {
                            con_bail!(
                                "Shard {shard_index} of unknown packet for stream {stream_id}"
                            );
                        }

                        if let Ok(mut buffer) = queues.used_buffer_receiver.try_recv() {
                            // The first shard prefix will dictate the actual number of shards of
                            // the packet. The reserved capacity is an upper bound: we don't know
                            // yet the exact size, the last shard could be smaller than
                            // max_shard_data_size
                            buffer.clear();
                            buffer.reserve(SHARD_PREFIX_SIZE + max_shard_data_size * shards_count);
                            buffer.resize(SHARD_PREFIX_SIZE, 0);

                            if let Some(stale_packet) = self.in_progress_packets.insert(
                                stream_id,
                                InProgressPacket {
                                    packet_index,
                                    buffer,
                                    shards_count,
                                    received_shards_count: 0,
                                },
                            ) {
                                queues.used_buffer_sender.send(stale_packet.buffer).ok();
                            }
                        } else {
                            if let Some(stale_packet) = self.in_progress_packets.remove(&stream_id)
                            {
                                queues.used_buffer_sender.send(stale_packet.buffer).ok();
                            }
                            shard_recv_state_mut.should_discard = true;
                            self.discarded_packets.insert(stream_id, packet_index);
                        }
                    }
                }
            } else {
                shard_recv_state_mut.should_discard = true;
            }
        }

        if shard_recv_state_mut.should_discard {
            while shard_recv_state_mut.payload_cursor < shard_recv_state_mut.shard_payload_size {
                let chunk = self.read_buf.next_chunk(
                    shard_recv_state_mut.shard_payload_size - shard_recv_state_mut.payload_cursor,
                )?;
                shard_recv_state_mut.payload_cursor += chunk.len();
            }

            // Mark current shard as read and allow for a new shard to be read
            self.shard_recv_state = ShardRecvState::reading_header();

            if shard_index + 1 == shards_count
                && self.discarded_packets.get(&stream_id) == Some(&packet_index)
            {
                self.discarded_packets.remove(&stream_id);
            }
            return Ok(());
        }

        let Some(packet) = self.in_progress_packets.get_mut(&stream_id) else {
            con_bail!("Missing in-progress packet for stream {stream_id}");
        };
        if packet.received_shards_count != shard_index {
            con_bail!(
                "Out of order shard {shard_index} for stream {stream_id}, expected {}",
                packet.received_shards_count
            );
        }

        // This loop may bail out at any time if a timeout is reached. Partial progress is
        // preserved in `shard_recv_state` and `packet.buffer` and resumed on the next `recv` call.
        while shard_recv_state_mut.payload_cursor < shard_recv_state_mut.shard_payload_size {
            let chunk = self.read_buf.next_chunk(
                shard_recv_state_mut.shard_payload_size - shard_recv_state_mut.payload_cursor,
            )?;
            packet.buffer.extend_from_slice(chunk);
            shard_recv_state_mut.payload_cursor += chunk.len();
        }

        // Mark current shard as read and allow for a new shard to be read
        self.shard_recv_state = ShardRecvState::reading_header();

        packet.received_shards_count += 1;

        // Check if packet is complete and send
        if packet.received_shards_count == packet.shards_count
            && let Some(packet) = self.in_progress_packets.remove(&stream_id)
            && let Some(queues) = stream_queues.get(&stream_id)
        {
            queues
                .packet_queue
                .send(ReconstructedPacket {
                    index: packet_index,
                    buffer: packet.buffer,
                })
                .ok();
        }

        Ok(())
    }
}

pub fn split_multiplexed(
    socket: TcpStream,
    config: &SocketConnectionConfig,
) -> Result<(MultiplexedTcpWriter, MultiplexedTcpReader)> {
    let socket = Arc::new(Socket::from(socket));
    crate::configure_socket(&socket, config)?;

    let writer = MultiplexedTcpWriter {
        inner: Mutex::new(Arc::clone(&socket)),
        max_packet_size: config.max_packet_size,
    };

    let reader = MultiplexedTcpReader {
        read_buf: TcpReadBuffer::new(socket, READ_BUFFER_CAPACITY),
        max_packet_size: config.max_packet_size,
        shard_recv_state: ShardRecvState::reading_header(),
        in_progress_packets: HashMap::new(),
        discarded_packets: HashMap::new(),
    };

    Ok((writer, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use alvr_session::SocketBufferConfig;
    use std::{
        io::Write,
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        res.unwrap_or_else(|e| panic!("unexpected connection error: {e}"))
    }

    fn test_config(max_packet_size: usize, timeout: Duration) -> SocketConnectionConfig {
        SocketConnectionConfig {
            timeout,
            buffer_config: SocketBufferConfig::default(),
            max_packet_size,
            dscp: None,
            enable_udp: false,
        }
    }

    fn tcp_pair(
        max_packet_size: usize,
        timeout: Duration,
    ) -> (TcpStream, MultiplexedTcpReader, MultiplexedTcpWriter) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.set_nodelay(true).unwrap();
        server.set_nodelay(true).unwrap();

        let (writer, reader) =
            split_multiplexed(server, &test_config(max_packet_size, timeout)).unwrap();
        (client, reader, writer)
    }

    fn connected_tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.set_nodelay(true).unwrap();
        server.set_nodelay(true).unwrap();
        (client, server)
    }

    fn make_stream_queues(
        stream_id: u16,
        buffer_count: usize,
    ) -> (
        HashMap<u16, StreamRecvQueues>,
        mpsc::Receiver<ReconstructedPacket>,
        mpsc::Sender<Vec<u8>>,
    ) {
        let (packet_tx, packet_rx) = mpsc::channel();
        let (used_tx, used_rx) = mpsc::channel();
        for _ in 0..buffer_count {
            used_tx.send(vec![]).unwrap();
        }

        let mut map = HashMap::new();
        map.insert(
            stream_id,
            StreamRecvQueues {
                used_buffer_sender: used_tx.clone(),
                used_buffer_receiver: used_rx,
                packet_queue: packet_tx,
            },
        );
        (map, packet_rx, used_tx)
    }

    fn encode_shard(
        stream_id: u16,
        packet_index: u32,
        shards_count: usize,
        shard_index: usize,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut out = vec![0u8; SHARD_PREFIX_SIZE + payload.len()];
        ShardPrefix {
            stream_id,
            packet_index,
            shards_count,
            shard_index,
        }
        .write(&mut out);
        out[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
            .copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out[SHARD_PREFIX_SIZE..].copy_from_slice(payload);
        out
    }

    #[test]
    fn recv_reconstructs_packets_from_single_byte_and_split_header_chunks() {
        let max_packet_size = 64;
        let max_shard_payload = max_packet_size - SHARD_PREFIX_SIZE; // 46 bytes
        let (mut sender, mut reader, _writer) = tcp_pair(max_packet_size, Duration::from_secs(2));
        let (queues, packet_rx, _used_tx) = make_stream_queues(7, 4);

        // Multi-shard packet (3 shards: 46 + 46 + 19 = 111 bytes)
        let payload: Vec<u8> = (0u8..111)
            .map(|i| i.wrapping_mul(3).wrapping_add(1))
            .collect();
        let mut wire_bytes = Vec::new();
        wire_bytes.extend_from_slice(&encode_shard(7, 42, 3, 0, &payload[..max_shard_payload]));
        wire_bytes.extend_from_slice(&encode_shard(
            7,
            42,
            3,
            1,
            &payload[max_shard_payload..max_shard_payload * 2],
        ));
        wire_bytes.extend_from_slice(&encode_shard(
            7,
            42,
            3,
            2,
            &payload[max_shard_payload * 2..],
        ));

        // Second single-shard packet sent with split header chunks
        let payload2 = b"split-header-second-packet".to_vec();
        let wire_bytes2 = encode_shard(7, 43, 1, 0, &payload2);

        let writer_thread = thread::spawn(move || {
            // Feed first packet 1 byte at a time
            for byte in wire_bytes {
                sender.write_all(&[byte]).unwrap();
                sender.flush().unwrap();
            }
            // Feed second packet in awkward split-header chunks: 1, 6, 11, 5, rest
            let split_sizes = [1, 6, 11, 5];
            let mut offset = 0;
            for size in split_sizes {
                sender
                    .write_all(&wire_bytes2[offset..offset + size])
                    .unwrap();
                sender.flush().unwrap();
                offset += size;
            }
            sender.write_all(&wire_bytes2[offset..]).unwrap();
            sender.flush().unwrap();
        });

        // 3 shards for packet 42 + 1 shard for packet 43 = 4 recv calls
        for _ in 0..4 {
            unwrap_con(reader.recv(&queues));
        }
        writer_thread.join().unwrap();

        let pkt1 = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt1.index, 42);
        assert_eq!(&pkt1.buffer[SHARD_PREFIX_SIZE..], payload.as_slice());

        let pkt2 = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt2.index, 43);
        assert_eq!(&pkt2.buffer[SHARD_PREFIX_SIZE..], payload2.as_slice());
    }

    #[test]
    fn recv_resumes_cleanly_after_mid_header_and_mid_payload_timeouts() {
        let (mut sender, mut reader, _writer) = tcp_pair(128, Duration::from_millis(30));
        let (queues, packet_rx, _used_tx) = make_stream_queues(3, 2);

        let payload = b"resumable-timeout-payload-data-0123456789".to_vec();
        let shard = encode_shard(3, 9, 1, 0, &payload);

        // 1. Send only 5 bytes of the 18-byte header -> must time out with TryAgain
        sender.write_all(&shard[..5]).unwrap();
        sender.flush().unwrap();
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));

        // 2. Send remaining 13 header bytes + first 10 bytes of payload -> must time out with TryAgain
        sender.write_all(&shard[5..SHARD_PREFIX_SIZE + 10]).unwrap();
        sender.flush().unwrap();
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));

        // 3. Send remaining payload bytes -> must complete cleanly
        sender.write_all(&shard[SHARD_PREFIX_SIZE + 10..]).unwrap();
        sender.flush().unwrap();
        unwrap_con(reader.recv(&queues));

        let pkt = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt.index, 9);
        assert_eq!(&pkt.buffer[SHARD_PREFIX_SIZE..], payload.as_slice());
    }

    #[test]
    fn recv_discards_unsubscribed_stream_and_preserves_following_packet() {
        let (mut sender, mut reader, _writer) = tcp_pair(128, Duration::from_millis(30));
        let (queues, packet_rx, _used_tx) = make_stream_queues(10, 2);

        let discarded = encode_shard(99, 0, 1, 0, b"unsubscribed-stream-data");
        let kept_payload = b"subscribed-stream-data";
        let kept = encode_shard(10, 1, 1, 0, kept_payload);

        // Split the discarded shard across a timeout too
        sender
            .write_all(&discarded[..SHARD_PREFIX_SIZE + 5])
            .unwrap();
        sender.flush().unwrap();
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));

        sender
            .write_all(&discarded[SHARD_PREFIX_SIZE + 5..])
            .unwrap();
        sender.write_all(&kept).unwrap();
        sender.flush().unwrap();

        // Completes discarded shard, then reads kept shard
        unwrap_con(reader.recv(&queues));
        unwrap_con(reader.recv(&queues));

        let pkt = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt.index, 1);
        assert_eq!(&pkt.buffer[SHARD_PREFIX_SIZE..], kept_payload);
    }

    #[test]
    fn recv_rejects_invalid_shard_bounds() {
        let max_packet_size = 64;
        let max_shard_payload = max_packet_size - SHARD_PREFIX_SIZE;

        // Case 1: shard_index >= shards_count
        let (mut sender, mut reader, _writer) = tcp_pair(max_packet_size, Duration::from_secs(1));
        let (queues, _packet_rx, _used_tx) = make_stream_queues(1, 2);
        let bad_index = encode_shard(1, 0, 2, 2, b"abc");
        sender.write_all(&bad_index).unwrap();
        sender.flush().unwrap();
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::Other(_))
        ));

        // Case 2: shard_payload_size > max_shard_data_size
        let (mut sender, mut reader, _writer) = tcp_pair(max_packet_size, Duration::from_secs(1));
        let (queues, _packet_rx, _used_tx) = make_stream_queues(1, 2);
        let oversized = encode_shard(1, 0, 1, 0, &vec![0xAA; max_shard_payload + 1]);
        sender.write_all(&oversized).unwrap();
        sender.flush().unwrap();
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::Other(_))
        ));
    }

    #[test]
    fn recv_handles_zero_byte_payload_and_interleaved_streams() {
        let (mut sender, mut reader, _writer) = tcp_pair(64, Duration::from_secs(1));
        let (mut queues, rx1, _used1) = make_stream_queues(1, 2);
        let (queues2, rx2, _used2) = make_stream_queues(2, 2);
        queues.extend(queues2);

        let mut wire = Vec::new();
        // Stream 1 shard 0 of 2
        wire.extend_from_slice(&encode_shard(1, 5, 2, 0, b"hello "));
        // Stream 2 single shard with 0-byte payload
        wire.extend_from_slice(&encode_shard(2, 0, 1, 0, b""));
        // Stream 1 shard 1 of 2
        wire.extend_from_slice(&encode_shard(1, 5, 2, 1, b"world"));

        sender.write_all(&wire).unwrap();
        sender.flush().unwrap();

        for _ in 0..3 {
            unwrap_con(reader.recv(&queues));
        }

        let pkt2 = rx2.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt2.index, 0);
        assert_eq!(&pkt2.buffer[SHARD_PREFIX_SIZE..], b"");

        let pkt1 = rx1.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt1.index, 5);
        assert_eq!(&pkt1.buffer[SHARD_PREFIX_SIZE..], b"hello world");
    }

    #[test]
    fn exhausted_stream_drops_multishard_packets_without_stalling_other_streams() {
        let (sender_stream, receiver_stream) = connected_tcp_pair();
        // Large timeout (2s) like HANDSHAKE_ACTION_TIMEOUT to prove we never block on it.
        let config = test_config(64, Duration::from_secs(2));
        let (writer, _) = split_multiplexed(sender_stream, &config).unwrap();
        let (_, mut reader) = split_multiplexed(receiver_stream, &config).unwrap();

        const VIDEO_STREAM: u16 = 0;
        const TRACKING_STREAM: u16 = 1;

        let (mut stream_queues, video_rx, video_used_tx) = make_stream_queues(VIDEO_STREAM, 1);
        let (tracking_queues, tracking_rx, _tracking_used_tx) =
            make_stream_queues(TRACKING_STREAM, 2);
        stream_queues.extend(tracking_queues);

        // Send video packet 0 (multi-shard, 100 bytes payload) -> consumes the single video buffer.
        let mut video_pkt0 = vec![0u8; SHARD_PREFIX_SIZE];
        video_pkt0.extend_from_slice(&[0xAA; 100]);
        writer.send(VIDEO_STREAM, 0, &mut video_pkt0).unwrap();

        // Send video packet 1 (multi-shard, 100 bytes payload) -> video buffer pool is now empty!
        let mut video_pkt1 = vec![0u8; SHARD_PREFIX_SIZE];
        video_pkt1.extend_from_slice(&[0xBB; 100]);
        writer.send(VIDEO_STREAM, 1, &mut video_pkt1).unwrap();

        // Send tracking packet 0 immediately behind the backpressured video packets.
        let mut tracking_pkt0 = vec![0u8; SHARD_PREFIX_SIZE];
        tracking_pkt0.extend_from_slice(b"tracking-pose");
        writer.send(TRACKING_STREAM, 0, &mut tracking_pkt0).unwrap();

        // Drain all shards; must complete far faster than the 2-second socket timeout.
        let start = Instant::now();
        while tracking_rx.try_recv().is_err() {
            unwrap_con(reader.recv(&stream_queues));
            assert!(
                start.elapsed() < Duration::from_millis(500),
                "MultiplexedTcpReader stalled waiting for exhausted video stream buffer"
            );
        }
        assert!(start.elapsed() < Duration::from_millis(500));

        // Video packet 0 was delivered; video packet 1 was dropped cleanly without error.
        let pkt0 = video_rx.try_recv().unwrap();
        assert_eq!(pkt0.index, 0);
        assert_eq!(&pkt0.buffer[SHARD_PREFIX_SIZE..], &[0xAA; 100]);
        assert!(video_rx.try_recv().is_err());

        // Returning the buffer allows subsequent video packets to be received normally.
        video_used_tx.send(pkt0.buffer).unwrap();

        let mut video_pkt2 = vec![0u8; SHARD_PREFIX_SIZE];
        video_pkt2.extend_from_slice(&[0xCC; 100]);
        writer.send(VIDEO_STREAM, 2, &mut video_pkt2).unwrap();

        while video_rx.try_recv().is_err() {
            unwrap_con(reader.recv(&stream_queues));
        }
    }
}
