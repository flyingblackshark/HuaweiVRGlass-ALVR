use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::LOCAL_IP;
use alvr_common::{ConResult, HandleTryAgain, ToCon, anyhow::Result, con_bail, parking_lot::Mutex};
use socket2::Socket;
use std::{
    collections::HashMap,
    io::Write,
    mem::{self, MaybeUninit},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::Arc,
    time::Duration,
};

pub const SHARD_PREFIX_SIZE: usize = SHARD_COMMON_PREFIX_SIZE + mem::size_of::<u32>(); // shard size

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

struct RecvState {
    prefix: ShardPrefix,
    prefix_bytes: [u8; SHARD_PREFIX_SIZE],
    shard_payload_size: usize,
    packet_cursor: usize,
    should_discard: bool,
}

struct InProgressPacket {
    packet_index: u32,
    buffer: Vec<u8>,    // contains the prefix
    buffer_size: usize, // size of the packet counting prefix
    shards_count: usize,
    received_shards_count: usize,
}

pub struct MultiplexedTcpReader {
    inner: Arc<Socket>,
    max_packet_size: usize,
    prefix_buffer: [u8; SHARD_PREFIX_SIZE],
    prefix_cursor: usize,
    shard_recv_state: Option<RecvState>,
    in_progress_packets: HashMap<u16, InProgressPacket>,
    discarded_packets: HashMap<u16, u32>,
    discarded_shards_sink: Vec<u8>,
}

impl MultiplexedSocketReader for MultiplexedTcpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let max_shard_data_size = self.max_packet_size - SHARD_PREFIX_SIZE;

        let shard_recv_state_mut = if let Some(state) = &mut self.shard_recv_state {
            state
        } else {
            while self.prefix_cursor < SHARD_PREFIX_SIZE {
                let slice = &mut self.prefix_buffer[self.prefix_cursor..];
                let count = self
                    .inner
                    .recv(unsafe {
                        std::slice::from_raw_parts_mut(
                            slice.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                            slice.len(),
                        )
                    })
                    .handle_try_again()?;
                if count == 0 {
                    con_bail!("Connection closed by peer");
                }
                self.prefix_cursor += count;
            }

            let prefix_bytes = self.prefix_buffer;
            self.prefix_cursor = 0;

            let prefix = ShardPrefix::read(&prefix_bytes);
            let shard_payload_size = u32::from_le_bytes(
                prefix_bytes[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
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

            self.shard_recv_state.insert(RecvState {
                prefix,
                prefix_bytes,
                shard_payload_size,
                packet_cursor: 0,
                should_discard: false,
            })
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
                            for (dst, &src) in buffer.spare_capacity_mut()[..SHARD_PREFIX_SIZE]
                                .iter_mut()
                                .zip(&shard_recv_state_mut.prefix_bytes)
                            {
                                dst.write(src);
                            }

                            if let Some(stale_packet) = self.in_progress_packets.insert(
                                stream_id,
                                InProgressPacket {
                                    packet_index,
                                    buffer,
                                    buffer_size: SHARD_PREFIX_SIZE,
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

        let (buffer, packet_start_index) = if shard_recv_state_mut.should_discard {
            self.discarded_shards_sink
                .reserve(shard_recv_state_mut.shard_payload_size);

            (&mut self.discarded_shards_sink, 0)
        } else {
            let Some(packet) = self.in_progress_packets.get_mut(&stream_id) else {
                con_bail!("Missing in-progress packet for stream {stream_id}");
            };
            if packet.received_shards_count != shard_index {
                con_bail!(
                    "Out of order shard {shard_index} for stream {stream_id}, expected {}",
                    packet.received_shards_count
                );
            }

            let packet_start_index = packet.buffer_size;

            (&mut packet.buffer, packet_start_index)
        };

        // Note: this is a MaybeUninit slice
        let sub_buffer = &mut buffer.spare_capacity_mut()[packet_start_index..]
            [..shard_recv_state_mut.shard_payload_size];

        // This loop may bail out at any time if a timeout is reached. This is correctly handled
        // by the previous code.
        while shard_recv_state_mut.packet_cursor < shard_recv_state_mut.shard_payload_size {
            let size = self
                .inner
                .recv(&mut sub_buffer[shard_recv_state_mut.packet_cursor..])
                .handle_try_again()?;
            if size == 0 {
                con_bail!("Connection closed by peer");
            }

            shard_recv_state_mut.packet_cursor += size;
        }

        let shard_end_index = packet_start_index + shard_recv_state_mut.shard_payload_size;
        let should_discard = shard_recv_state_mut.should_discard;

        // Mark current shard as read and allow for a new shard to be read
        self.shard_recv_state = None;

        if should_discard {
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
        packet.buffer_size = usize::max(packet.buffer_size, shard_end_index);
        packet.received_shards_count += 1;

        // Check if packet is complete and send
        if packet.received_shards_count == packet.shards_count
            && let Some(mut packet) = self.in_progress_packets.remove(&stream_id)
            && let Some(queues) = stream_queues.get(&stream_id)
        {
            // All writing was done to uninit capacity, here we set the final buffer length
            unsafe { packet.buffer.set_len(packet.buffer_size) };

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
        inner: socket,
        max_packet_size: config.max_packet_size,
        prefix_buffer: [0u8; SHARD_PREFIX_SIZE],
        prefix_cursor: 0,
        shard_recv_state: None,
        in_progress_packets: HashMap::new(),
        discarded_packets: HashMap::new(),
        discarded_shards_sink: vec![],
    };

    Ok((writer, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::ConnectionError;
    use alvr_session::{SocketBufferConfig, SocketBufferSize};
    use std::{
        io::Write,
        net::Ipv4Addr,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    fn test_config(max_packet_size: usize, timeout: Duration) -> SocketConnectionConfig {
        SocketConnectionConfig {
            timeout,
            max_packet_size,
            buffer_config: SocketBufferConfig {
                send_size_bytes: SocketBufferSize::Default,
                recv_size_bytes: SocketBufferSize::Default,
            },
            dscp: None,
        }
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
        max_buffers: usize,
    ) -> (StreamRecvQueues, mpsc::Receiver<ReconstructedPacket>) {
        let (packet_sender, packet_receiver) = mpsc::channel();
        let (used_buffer_sender, used_buffer_receiver) = mpsc::channel();
        for _ in 0..max_buffers {
            used_buffer_sender.send(vec![]).unwrap();
        }
        (
            StreamRecvQueues {
                used_buffer_sender,
                used_buffer_receiver,
                packet_queue: packet_sender,
            },
            packet_receiver,
        )
    }

    fn build_raw_shard(
        stream_id: u16,
        packet_index: u32,
        shards_count: usize,
        shard_index: usize,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut shard = vec![0u8; SHARD_PREFIX_SIZE + payload.len()];
        ShardPrefix {
            stream_id,
            packet_index,
            shards_count,
            shard_index,
        }
        .write(&mut shard[..SHARD_COMMON_PREFIX_SIZE]);
        shard[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
            .copy_from_slice(&(payload.len() as u32).to_le_bytes());
        shard[SHARD_PREFIX_SIZE..].copy_from_slice(payload);
        shard
    }

    #[test]
    fn partial_header_reads_do_not_busy_spin_and_reconstruct_packet() {
        let (mut raw_sender, receiver_stream) = connected_tcp_pair();
        let config = test_config(128, Duration::from_millis(80));
        let (_, mut reader) = split_multiplexed(receiver_stream, &config).unwrap();

        let (queues, packet_rx) = make_stream_queues(2);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(7u16, queues);

        let payload = b"hello-partial-tcp-header";
        let shard = build_raw_shard(7, 1, 1, 0, payload);

        // Send only the first 5 bytes of the prefix, leaving an incomplete shard header.
        raw_sender.write_all(&shard[..5]).unwrap();
        raw_sender.flush().unwrap();

        // recv() must block until read timeout rather than spinning, and return TryAgain
        // while preserving the 5 already-read prefix bytes.
        let start = Instant::now();
        let res = reader.recv(&stream_queues);
        let elapsed = start.elapsed();
        assert!(matches!(res, Err(ConnectionError::TryAgain(_))));
        assert!(
            elapsed >= Duration::from_millis(40),
            "expected blocking read timeout instead of busy-spin, elapsed={elapsed:?}"
        );
        assert_eq!(reader.prefix_cursor, 5);

        // Send the remaining bytes of the prefix and payload in chunks.
        let sender_thread = thread::spawn(move || {
            raw_sender.write_all(&shard[5..SHARD_PREFIX_SIZE]).unwrap();
            raw_sender.flush().unwrap();
            thread::sleep(Duration::from_millis(10));
            raw_sender.write_all(&shard[SHARD_PREFIX_SIZE..]).unwrap();
            raw_sender.flush().unwrap();
        });

        assert!(reader.recv(&stream_queues).is_ok());
        sender_thread.join().unwrap();

        let packet = packet_rx.try_recv().unwrap();
        assert_eq!(packet.index, 1);
        assert_eq!(&packet.buffer[SHARD_PREFIX_SIZE..], payload);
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

        let (video_queues, video_rx) = make_stream_queues(1);
        let (tracking_queues, tracking_rx) = make_stream_queues(2);
        let mut stream_queues = HashMap::new();
        stream_queues.insert(VIDEO_STREAM, video_queues);
        stream_queues.insert(TRACKING_STREAM, tracking_queues);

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
            assert!(reader.recv(&stream_queues).is_ok());
            assert!(
                start.elapsed() < Duration::from_millis(500),
                "MultiplexedTcpReader stalled waiting for exhausted video stream buffer"
            );
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "expected immediate delivery of tracking stream, elapsed={elapsed:?}"
        );

        // Video packet 0 was delivered; video packet 1 was dropped cleanly without error.
        let pkt0 = video_rx.try_recv().unwrap();
        assert_eq!(pkt0.index, 0);
        assert_eq!(&pkt0.buffer[SHARD_PREFIX_SIZE..], &[0xAA; 100]);
        assert!(video_rx.try_recv().is_err());

        // Returning the buffer allows subsequent video packets to be received normally.
        stream_queues
            .get(&VIDEO_STREAM)
            .unwrap()
            .used_buffer_sender
            .send(pkt0.buffer)
            .unwrap();

        let mut video_pkt2 = vec![0u8; SHARD_PREFIX_SIZE];
        video_pkt2.extend_from_slice(&[0xCC; 100]);
        writer.send(VIDEO_STREAM, 2, &mut video_pkt2).unwrap();

        while video_rx.try_recv().is_err() {
            assert!(reader.recv(&stream_queues).is_ok());
        }
    }
}
