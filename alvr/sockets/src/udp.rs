use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::LOCAL_IP;
use alvr_common::{ConResult, HandleTryAgain, anyhow::Result};
use socket2::{MaybeUninitSlice, SockRef, Socket};
use std::ffi::c_int;
use std::{
    cmp::Ordering,
    collections::HashMap,
    mem::MaybeUninit,
    net::{IpAddr, UdpSocket},
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};

const PROBE_PACKET: &[u8] = b"ALVR_PRB";
const PROBE_ACK_PACKET: &[u8] = b"ALVR_ACK";
const PROBE_SEND_INTERVAL: Duration = Duration::from_millis(50);
const PROBE_ANSWER_INTERVAL: Duration = Duration::from_millis(250);

pub const SHARD_PREFIX_SIZE: usize = SHARD_COMMON_PREFIX_SIZE;

fn socket_peek(socket: &Socket, buffer: &mut [u8]) -> ConResult<usize> {
    #[cfg(windows)]
    const FLAGS: c_int = 0x02 | 0x8000; // MSG_PEEK | MSG_PARTIAL
    #[cfg(not(windows))]
    const FLAGS: c_int = 0x02 | 0x20; // MSG_PEEK | MSG_TRUNC

    let buffer =
        MaybeUninitSlice::new(unsafe { &mut *(ptr::from_mut(buffer) as *mut [MaybeUninit<u8>]) });
    // NB: Using the non vectored call doesn't seem to work
    Ok(socket
        .recv_vectored_with_flags(&mut [buffer], FLAGS)
        .handle_try_again()?
        .0)
}

pub fn bind(local_port: u16, peer_ip: IpAddr, peer_port: u16) -> Result<UdpSocket> {
    let socket = UdpSocket::bind((LOCAL_IP, local_port))?;
    socket.connect((peer_ip, peer_port))?;

    Ok(socket)
}

pub fn probe_peer(socket: &UdpSocket, timeout: Duration) -> Result<bool> {
    socket.set_read_timeout(Some(PROBE_SEND_INTERVAL))?;

    let deadline = Instant::now() + timeout;
    let mut next_probe_instant = Instant::now();
    let mut buffer = [0; SHARD_PREFIX_SIZE];
    while Instant::now() < deadline {
        if Instant::now() >= next_probe_instant {
            socket.send(PROBE_PACKET).ok();
            next_probe_instant = Instant::now() + PROBE_SEND_INTERVAL;
        }

        if let Ok(size) = socket.recv(&mut buffer)
            && &buffer[..size] == PROBE_ACK_PACKET
        {
            return Ok(true);
        }
    }

    Ok(false)
}

pub fn answer_probes(socket: &UdpSocket, timeout: Duration) -> Result<()> {
    socket.set_read_timeout(Some(PROBE_SEND_INTERVAL))?;

    let peek_socket = SockRef::from(socket);
    let mut deadline = Instant::now() + timeout;
    let mut buffer = [0; SHARD_PREFIX_SIZE];
    while Instant::now() < deadline {
        let Ok(size) = socket_peek(&peek_socket, &mut buffer) else {
            continue;
        };

        if buffer.get(..size) != Some(PROBE_PACKET) {
            break;
        }

        socket.recv(&mut buffer).ok();
        socket.send(PROBE_ACK_PACKET).ok();

        deadline = deadline.min(Instant::now() + PROBE_ANSWER_INTERVAL);
    }

    Ok(())
}

pub struct MultiplexedUdpWriter {
    inner: Arc<Socket>,
    max_packet_size: usize,
}

impl MultiplexedSocketWriter for MultiplexedUdpWriter {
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
                self.inner.send(shard)?;

                Ok(())
            },
        )
    }
}

// Leading SHARD_PREFIX_SIZE bytes are kept in each reassembled packet buffer to preserve
// StreamReceiver's payload_offset() layout.
#[derive(Default)]
struct ShardBitset {
    words: Vec<u64>,
    received_count: usize,
}

impl ShardBitset {
    fn reset(&mut self, shards_count: usize) {
        let word_count = shards_count.div_ceil(64);
        self.words.clear();
        self.words.resize(word_count, 0);
        self.received_count = 0;
    }

    fn contains(&self, shard_index: usize) -> bool {
        let word_idx = shard_index / 64;
        self.words
            .get(word_idx)
            .is_some_and(|word| (*word & (1u64 << (shard_index % 64))) != 0)
    }

    fn insert(&mut self, shard_index: usize) -> bool {
        let word_idx = shard_index / 64;
        if word_idx >= self.words.len() {
            self.words.resize(word_idx + 1, 0);
        }

        let bit_mask = 1u64 << (shard_index % 64);
        let word = &mut self.words[word_idx];
        if (*word & bit_mask) == 0 {
            *word |= bit_mask;
            self.received_count += 1;
            true
        } else {
            false
        }
    }

    fn len(&self) -> usize {
        self.received_count
    }
}

struct InProgressPacket {
    buffer: Vec<u8>, // contains leading SHARD_PREFIX_SIZE padding bytes for payload_offset
    shards_count: usize,
    received_shard_indices: ShardBitset,
}

pub struct MultiplexedUdpReader {
    inner: Arc<Socket>,
    max_packet_size: usize,
    recv_buffer: Box<[MaybeUninit<u8>]>,
    in_progress_packets: HashMap<u16, HashMap<u32, InProgressPacket>>,
    used_bitsets: HashMap<u16, Vec<ShardBitset>>,
}

impl MultiplexedSocketReader for MultiplexedUdpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let max_shard_data_size = self.max_packet_size - SHARD_PREFIX_SIZE;

        let received_size = self.inner.recv(&mut self.recv_buffer).handle_try_again()?;
        if received_size < SHARD_PREFIX_SIZE {
            return alvr_common::try_again();
        }

        // Safety: `Socket::recv` initializes the first `received_size` bytes of `self.recv_buffer`.
        let datagram = unsafe { self.recv_buffer[..received_size].assume_init_ref() };

        // The values obtained from the prefix (stream ID, packet index, shards count, shard index)
        // could be corrupted somehow. This method has safety checks against corrupted values and
        // the relative packet would be discarded.
        let ShardPrefix {
            stream_id,
            packet_index,
            shards_count: maybe_shards_count,
            shard_index,
        } = ShardPrefix::read(&datagram[..SHARD_PREFIX_SIZE]);

        if maybe_shards_count == 0 || shard_index >= maybe_shards_count {
            return alvr_common::try_again();
        }

        let Some(queues) = stream_queues.get(&stream_id) else {
            return alvr_common::try_again();
        };
        let in_progress_packets = self.in_progress_packets.entry(stream_id).or_default();
        let used_bitsets = self.used_bitsets.entry(stream_id).or_default();

        let in_progress_packet = if let Some(packet) = in_progress_packets.get_mut(&packet_index) {
            packet
        } else if let Some(mut buffer) = queues.used_buffer_receiver.try_recv().ok().or_else(|| {
            // By default, try to dequeue a used buffer. In case none were found, recycle one of the
            // in progress packets, chances are these buffers are "dead" because one of their shards
            // has been dropped by the network.
            let idx = *in_progress_packets.iter().next()?.0;
            let stale = in_progress_packets.remove(&idx).unwrap();
            used_bitsets.push(stale.received_shard_indices);
            Some(stale.buffer)
        }) {
            // The first shard prefix will dictate the actual number of shards of the packet. The
            // reserved capacity is an upper bound: we don't know yet the exact size, the last
            // shard could be smaller than max_shard_data_size
            buffer.clear();
            buffer.reserve(SHARD_PREFIX_SIZE + max_shard_data_size * maybe_shards_count);
            buffer.resize(SHARD_PREFIX_SIZE, 0);

            let mut received_shard_indices = used_bitsets.pop().unwrap_or_default();
            received_shard_indices.reset(maybe_shards_count);

            in_progress_packets
                .entry(packet_index)
                .or_insert(InProgressPacket {
                    buffer,
                    shards_count: maybe_shards_count,
                    received_shard_indices,
                })
        } else {
            // This branch may be hit in case the thread related to the stream hangs for some reason
            return alvr_common::try_again();
        };

        if shard_index >= in_progress_packet.shards_count
            || in_progress_packet
                .received_shard_indices
                .contains(shard_index)
        {
            return alvr_common::try_again();
        }

        let payload = &datagram[SHARD_PREFIX_SIZE..];
        let payload_start = SHARD_PREFIX_SIZE + shard_index * max_shard_data_size;
        let payload_end = payload_start + payload.len();
        if payload_start == in_progress_packet.buffer.len() {
            in_progress_packet.buffer.extend_from_slice(payload);
        } else {
            if payload_end > in_progress_packet.buffer.len() {
                in_progress_packet.buffer.resize(payload_end, 0);
            }
            in_progress_packet.buffer[payload_start..payload_end].copy_from_slice(payload);
        }

        in_progress_packet
            .received_shard_indices
            .insert(shard_index);

        // Check if packet is complete (and not dummy) and send
        if in_progress_packet.received_shard_indices.len() == in_progress_packet.shards_count {
            if let Some(packet) = in_progress_packets.remove(&packet_index) {
                used_bitsets.push(packet.received_shard_indices);

                queues
                    .packet_queue
                    .send(ReconstructedPacket {
                        index: packet_index,
                        buffer: packet.buffer,
                    })
                    .ok();
            }

            // Discard older in-progress packets
            while let Some((idx, _)) = in_progress_packets
                .iter()
                .find(|(idx, _)| super::wrapping_cmp(**idx, packet_index) == Ordering::Less)
            {
                let idx = *idx; // fix borrow rule
                let packet = in_progress_packets.remove(&idx).unwrap();

                // Recycle buffer and bitset
                queues.used_buffer_sender.send(packet.buffer).ok();
                used_bitsets.push(packet.received_shard_indices);
            }
        }

        Ok(())
    }
}

pub fn split_multiplexed(
    socket: UdpSocket,
    config: &SocketConnectionConfig,
) -> Result<(MultiplexedUdpWriter, MultiplexedUdpReader)> {
    let socket = Arc::new(Socket::from(socket));
    crate::configure_socket(&socket, config, alvr_session::SocketTransport::Udp)?;

    let writer = MultiplexedUdpWriter {
        inner: Arc::clone(&socket),
        max_packet_size: config.max_packet_size,
    };

    let reader = MultiplexedUdpReader {
        inner: socket,
        max_packet_size: config.max_packet_size,
        recv_buffer: vec![MaybeUninit::uninit(); config.max_packet_size].into_boxed_slice(),
        in_progress_packets: HashMap::new(),
        used_bitsets: HashMap::new(),
    };

    Ok((writer, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use alvr_session::SocketBufferConfig;
    use std::{net::Ipv4Addr, sync::mpsc};

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        res.unwrap_or_else(|e| panic!("unexpected connection error: {e}"))
    }

    fn test_config(max_packet_size: usize, timeout: Duration) -> SocketConnectionConfig {
        SocketConnectionConfig {
            timeout,
            buffer_config: SocketBufferConfig::default(),
            max_packet_size,
            dscp: None,
            enable_udp: true,
        }
    }

    fn connected_udp_pair() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        (a, b)
    }

    fn udp_pair(
        max_packet_size: usize,
        timeout: Duration,
    ) -> (UdpSocket, MultiplexedUdpReader, MultiplexedUdpWriter) {
        let (sender, receiver) = connected_udp_pair();
        let (writer, reader) =
            split_multiplexed(receiver, &test_config(max_packet_size, timeout)).unwrap();
        (sender, reader, writer)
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
        out[SHARD_PREFIX_SIZE..].copy_from_slice(payload);
        out
    }

    #[test]
    fn recv_reassembles_multishard_and_out_of_order_packets() {
        let max_packet_size = 64;
        let max_shard_payload = max_packet_size - SHARD_PREFIX_SIZE; // 50 bytes
        let (sender, mut reader, _writer) = udp_pair(max_packet_size, Duration::from_secs(1));
        let (queues, packet_rx, _used_tx) = make_stream_queues(7, 4);

        // 1. Multi-shard packet (3 shards: 50 + 50 + 17 = 117 bytes) delivered out of order: 2, 0, 1
        let payload: Vec<u8> = (0u8..117)
            .map(|i| i.wrapping_mul(5).wrapping_add(3))
            .collect();
        let shard0 = encode_shard(7, 10, 3, 0, &payload[..max_shard_payload]);
        let shard1 = encode_shard(
            7,
            10,
            3,
            1,
            &payload[max_shard_payload..max_shard_payload * 2],
        );
        let shard2 = encode_shard(7, 10, 3, 2, &payload[max_shard_payload * 2..]);

        sender.send(&shard2).unwrap();
        sender.send(&shard0).unwrap();
        sender.send(&shard1).unwrap();

        for _ in 0..3 {
            unwrap_con(reader.recv(&queues));
        }

        let pkt = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt.index, 10);
        assert_eq!(&pkt.buffer[..SHARD_PREFIX_SIZE], &[0u8; SHARD_PREFIX_SIZE]);
        assert_eq!(&pkt.buffer[SHARD_PREFIX_SIZE..], payload.as_slice());

        // 2. Single-shard packet with 0-byte payload
        let empty_shard = encode_shard(7, 11, 1, 0, b"");
        sender.send(&empty_shard).unwrap();
        unwrap_con(reader.recv(&queues));

        let empty_pkt = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(empty_pkt.index, 11);
        assert_eq!(empty_pkt.buffer.len(), SHARD_PREFIX_SIZE);
        assert_eq!(&empty_pkt.buffer[SHARD_PREFIX_SIZE..], b"");
    }

    #[test]
    fn recv_rejects_duplicate_and_out_of_range_shards() {
        let max_packet_size = 64;
        let max_shard_payload = max_packet_size - SHARD_PREFIX_SIZE;
        let (sender, mut reader, _writer) = udp_pair(max_packet_size, Duration::from_secs(1));
        let (queues, packet_rx, _used_tx) = make_stream_queues(3, 2);

        let shard0_payload = vec![0xAA; max_shard_payload];
        let shard1_payload = b"tail-bytes".to_vec();

        // Send shard 0
        sender
            .send(&encode_shard(3, 1, 2, 0, &shard0_payload))
            .unwrap();
        // Send duplicate shard 0 with different bytes (must be rejected without overwriting)
        sender
            .send(&encode_shard(3, 1, 2, 0, &vec![0xFF; max_shard_payload]))
            .unwrap();
        // Send shards_count == 0 (invalid)
        sender.send(&encode_shard(3, 1, 0, 0, b"zero")).unwrap();
        // Send shard_index >= shards_count for existing packet (invalid)
        sender.send(&encode_shard(3, 1, 2, 2, b"oob")).unwrap();
        // Send shard_index >= shards_count for a brand-new packet (must not leak in-progress state)
        sender.send(&encode_shard(3, 2, 1, 3, b"oob-new")).unwrap();
        // Send valid shard 1 to complete packet 1
        sender
            .send(&encode_shard(3, 1, 2, 1, &shard1_payload))
            .unwrap();

        unwrap_con(reader.recv(&queues));
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));
        unwrap_con(reader.recv(&queues));

        let pkt = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt.index, 1);
        let mut expected = shard0_payload;
        expected.extend_from_slice(&shard1_payload);
        assert_eq!(&pkt.buffer[SHARD_PREFIX_SIZE..], expected.as_slice());
    }

    #[test]
    fn recv_discards_truncated_and_unsubscribed_datagrams() {
        let (sender, mut reader, _writer) = udp_pair(128, Duration::from_secs(1));
        let (queues, packet_rx, _used_tx) = make_stream_queues(5, 2);

        // Truncated datagrams (< SHARD_PREFIX_SIZE)
        sender.send(&[]).unwrap();
        sender.send(&[1, 2, 3, 4, 5]).unwrap();
        // Unsubscribed stream ID
        sender
            .send(&encode_shard(99, 0, 1, 0, b"wrong-stream"))
            .unwrap();
        // Valid packet immediately after
        let valid_payload = b"intact-after-invalid";
        sender
            .send(&encode_shard(5, 42, 1, 0, valid_payload))
            .unwrap();

        for _ in 0..3 {
            assert!(matches!(
                reader.recv(&queues),
                Err(ConnectionError::TryAgain(_))
            ));
        }
        unwrap_con(reader.recv(&queues));

        let pkt = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt.index, 42);
        assert_eq!(&pkt.buffer[SHARD_PREFIX_SIZE..], valid_payload);
    }

    #[test]
    fn recv_returns_try_again_on_timeout_and_buffer_exhaustion() {
        let (sender, mut reader, _writer) = udp_pair(128, Duration::from_millis(30));
        let (queues, packet_rx, used_tx) = make_stream_queues(1, 1);

        // Timeout when no datagram is queued
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));

        // Packet 0 consumes the only buffer
        sender.send(&encode_shard(1, 0, 1, 0, b"first")).unwrap();
        unwrap_con(reader.recv(&queues));

        // Packet 1 arrives while buffer pool is exhausted -> dropped with TryAgain
        sender.send(&encode_shard(1, 1, 1, 0, b"dropped")).unwrap();
        assert!(matches!(
            reader.recv(&queues),
            Err(ConnectionError::TryAgain(_))
        ));

        // Recycle buffer and verify subsequent packet succeeds
        let pkt0 = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(&pkt0.buffer[SHARD_PREFIX_SIZE..], b"first");
        used_tx.send(pkt0.buffer).unwrap();

        sender.send(&encode_shard(1, 2, 1, 0, b"second")).unwrap();
        unwrap_con(reader.recv(&queues));

        let pkt2 = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt2.index, 2);
        assert_eq!(&pkt2.buffer[SHARD_PREFIX_SIZE..], b"second");
    }

    #[test]
    fn answer_probes_acknowledges_probe_without_consuming_stream_packet() {
        let (peer, server) = connected_udp_pair();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

        // Queue a probe followed immediately by a real stream shard
        let shard = encode_shard(4, 7, 1, 0, b"post-handshake");
        peer.send(PROBE_PACKET).unwrap();
        peer.send(&shard).unwrap();

        answer_probes(&server, Duration::from_secs(1)).unwrap();

        // Peer received the probe acknowledgement
        let mut ack = [0u8; 16];
        let ack_len = peer.recv(&mut ack).unwrap();
        assert_eq!(&ack[..ack_len], PROBE_ACK_PACKET);

        // The stream shard was left queued and can be read by MultiplexedUdpReader
        let (_, mut reader) =
            split_multiplexed(server, &test_config(128, Duration::from_secs(1))).unwrap();
        let (queues, packet_rx, _used_tx) = make_stream_queues(4, 2);
        unwrap_con(reader.recv(&queues));

        let pkt = packet_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pkt.index, 7);
        assert_eq!(&pkt.buffer[SHARD_PREFIX_SIZE..], b"post-handshake");
    }
}
