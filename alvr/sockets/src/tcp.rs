use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::LOCAL_IP;
use alvr_common::{
    ConResult, HandleTryAgain, ToCon,
    anyhow::{Result, bail},
    con_bail,
    parking_lot::{Condvar, Mutex},
};
use alvr_session::SocketTransport;
use socket2::Socket;
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    mem,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

pub const SHARD_PREFIX_SIZE: usize = SHARD_COMMON_PREFIX_SIZE + mem::size_of::<u32>(); // shard size
const READ_BUFFER_CAPACITY: usize = 64 * 1024;
const COALESCE_CHUNK_SIZE: usize = 32 * 1024;
const MAX_PENDING_VIDEO_FRAMES: usize = 2;
const MAX_RECYCLED_BUFFERS: usize = 8;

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
    socket
        .set_write_timeout(Some(crate::tcp_write_timeout(timeout)))
        .to_con()?;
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
    socket
        .set_write_timeout(Some(crate::tcp_write_timeout(timeout)))
        .to_con()?;
    socket.set_nodelay(true).to_con()?;

    Ok(socket)
}

struct QueuedPacket {
    stream_id: u16,
    packet_index: u32,
    buffer: Vec<u8>,
}

struct WriterQueueState {
    high_priority: VecDeque<QueuedPacket>,
    video: VecDeque<QueuedPacket>,
    recycled_buffers: Vec<Vec<u8>>,
    fatal_error: Option<String>,
    shutdown: bool,
}

struct WriterShared {
    state: Mutex<WriterQueueState>,
    condvar: Condvar,
}

struct SocketWriter(Arc<Socket>);

impl Write for SocketWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.as_ref().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.as_ref().flush()
    }
}

fn recycle_buffer(recycled_buffers: &mut Vec<Vec<u8>>, mut buffer: Vec<u8>) {
    if recycled_buffers.len() < MAX_RECYCLED_BUFFERS {
        buffer.clear();
        recycled_buffers.push(buffer);
    }
}

fn append_shard(
    staging_buf: &mut Vec<u8>,
    stream_id: u16,
    packet_index: u32,
    shards_count: usize,
    shard_index: usize,
    shard_payload: &[u8],
) {
    let header_start = staging_buf.len();
    staging_buf.resize(header_start + SHARD_PREFIX_SIZE, 0);
    ShardPrefix {
        stream_id,
        packet_index,
        shards_count,
        shard_index,
    }
    .write(&mut staging_buf[header_start..header_start + SHARD_COMMON_PREFIX_SIZE]);
    staging_buf[header_start + SHARD_COMMON_PREFIX_SIZE..header_start + SHARD_PREFIX_SIZE]
        .copy_from_slice(&(shard_payload.len() as u32).to_le_bytes());
    staging_buf.extend_from_slice(shard_payload);
}

fn flush_staging<W: Write>(sink: &mut W, staging_buf: &mut Vec<u8>) -> io::Result<()> {
    if !staging_buf.is_empty() {
        sink.write_all(staging_buf)?;
        staging_buf.clear();
    }
    Ok(())
}

fn drain_high_priority_packets<W: Write>(
    sink: &mut W,
    shared: &WriterShared,
    max_shard_payload_size: usize,
    staging_buf: &mut Vec<u8>,
) -> io::Result<()> {
    loop {
        let maybe_packet = {
            let mut state = shared.state.lock();
            if state.shutdown {
                None
            } else {
                state.high_priority.pop_front()
            }
        };

        let Some(packet) = maybe_packet else {
            break;
        };

        write_high_priority_packet(sink, shared, packet, max_shard_payload_size, staging_buf)?;
    }

    flush_staging(sink, staging_buf)
}

fn write_high_priority_packet<W: Write>(
    sink: &mut W,
    shared: &WriterShared,
    packet: QueuedPacket,
    max_shard_payload_size: usize,
    staging_buf: &mut Vec<u8>,
) -> io::Result<()> {
    let payload = &packet.buffer[SHARD_PREFIX_SIZE..];
    let payload_size = payload.len();
    let shards_count = usize::max(payload_size.div_ceil(max_shard_payload_size), 1);

    for shard_idx in 0..shards_count {
        let start = shard_idx * max_shard_payload_size;
        let shard_len = usize::min(max_shard_payload_size, payload_size - start);
        let wire_len = SHARD_PREFIX_SIZE + shard_len;

        if !staging_buf.is_empty() && staging_buf.len() + wire_len > COALESCE_CHUNK_SIZE {
            flush_staging(sink, staging_buf)?;
        }

        append_shard(
            staging_buf,
            packet.stream_id,
            packet.packet_index,
            shards_count,
            shard_idx,
            &payload[start..start + shard_len],
        );
    }

    let mut state = shared.state.lock();
    if !state.shutdown {
        recycle_buffer(&mut state.recycled_buffers, packet.buffer);
    }

    Ok(())
}

fn write_video_packet<W: Write>(
    sink: &mut W,
    shared: &WriterShared,
    packet: QueuedPacket,
    max_shard_payload_size: usize,
    staging_buf: &mut Vec<u8>,
) -> io::Result<()> {
    let payload = &packet.buffer[SHARD_PREFIX_SIZE..];
    let payload_size = payload.len();
    let shards_count = usize::max(payload_size.div_ceil(max_shard_payload_size), 1);

    for shard_idx in 0..shards_count {
        let start = shard_idx * max_shard_payload_size;
        let shard_len = usize::min(max_shard_payload_size, payload_size - start);
        let wire_len = SHARD_PREFIX_SIZE + shard_len;

        if !staging_buf.is_empty() && staging_buf.len() + wire_len > COALESCE_CHUNK_SIZE {
            flush_staging(sink, staging_buf)?;
            // Complete shard boundary: let any waiting high-priority packets preempt
            // before sending the next chunk of this video frame.
            drain_high_priority_packets(sink, shared, max_shard_payload_size, staging_buf)?;
        }

        append_shard(
            staging_buf,
            packet.stream_id,
            packet.packet_index,
            shards_count,
            shard_idx,
            &payload[start..start + shard_len],
        );
    }

    flush_staging(sink, staging_buf)?;

    let mut state = shared.state.lock();
    if !state.shutdown {
        recycle_buffer(&mut state.recycled_buffers, packet.buffer);
    }

    Ok(())
}

fn latch_fatal_error(shared: &WriterShared, err: io::Error) {
    let mut state = shared.state.lock();
    if state.fatal_error.is_none() {
        state.fatal_error = Some(err.to_string());
    }
    state.high_priority.clear();
    state.video.clear();
    state.recycled_buffers.clear();
}

fn writer_loop<W: Write>(mut sink: W, shared: Arc<WriterShared>, max_packet_size: usize) {
    let max_shard_payload_size = max_packet_size - SHARD_PREFIX_SIZE;
    let mut staging_buf = Vec::with_capacity(COALESCE_CHUNK_SIZE + max_packet_size);

    loop {
        let packet = {
            let mut state = shared.state.lock();
            loop {
                if state.shutdown {
                    break None;
                }
                if let Some(pkt) = state.high_priority.pop_front() {
                    break Some(pkt);
                }
                if let Some(pkt) = state.video.pop_front() {
                    break Some(pkt);
                }
                shared.condvar.wait(&mut state);
            }
        };

        let Some(packet) = packet else {
            break;
        };

        let res = if packet.stream_id == alvr_packets::VIDEO {
            write_video_packet(
                &mut sink,
                &shared,
                packet,
                max_shard_payload_size,
                &mut staging_buf,
            )
        } else {
            write_high_priority_packet(
                &mut sink,
                &shared,
                packet,
                max_shard_payload_size,
                &mut staging_buf,
            )
            .and_then(|()| {
                drain_high_priority_packets(
                    &mut sink,
                    &shared,
                    max_shard_payload_size,
                    &mut staging_buf,
                )
            })
        };

        if let Err(err) = res {
            latch_fatal_error(&shared, err);
            break;
        }
    }
}

pub struct MultiplexedTcpWriter {
    shared: Arc<WriterShared>,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
}

impl MultiplexedTcpWriter {
    fn from_sink<W: Write + Send + 'static>(sink: W, max_packet_size: usize) -> Result<Self> {
        if max_packet_size <= SHARD_PREFIX_SIZE {
            bail!(
                "Invalid max_packet_size {max_packet_size}: must exceed SHARD_PREFIX_SIZE ({SHARD_PREFIX_SIZE})"
            );
        }

        let shared = Arc::new(WriterShared {
            state: Mutex::new(WriterQueueState {
                high_priority: VecDeque::new(),
                video: VecDeque::new(),
                recycled_buffers: Vec::new(),
                fatal_error: None,
                shutdown: false,
            }),
            condvar: Condvar::new(),
        });

        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("alvr-tcp-writer".to_owned())
            .spawn(move || writer_loop(sink, thread_shared, max_packet_size))?;

        Ok(Self {
            shared,
            writer_thread: Mutex::new(Some(handle)),
        })
    }
}

impl Drop for MultiplexedTcpWriter {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock();
            state.shutdown = true;
            state.high_priority.clear();
            state.video.clear();
            state.recycled_buffers.clear();
            self.shared.condvar.notify_all();
        }

        if let Some(handle) = self.writer_thread.get_mut().take() {
            handle.join().ok();
        }
    }
}

impl MultiplexedSocketWriter for MultiplexedTcpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn send(&self, stream_id: u16, packet_index: u32, buffer: &mut Vec<u8>) -> Result<()> {
        if buffer.len() < SHARD_PREFIX_SIZE {
            bail!(
                "Packet buffer length {} is smaller than SHARD_PREFIX_SIZE ({SHARD_PREFIX_SIZE})",
                buffer.len()
            );
        }

        let mut state = self.shared.state.lock();

        if let Some(err) = &state.fatal_error {
            bail!("TCP writer failed: {err}");
        }
        if state.shutdown {
            bail!("TCP writer is shut down");
        }

        let packet_buffer = mem::take(buffer);
        if let Some(recycled) = state.recycled_buffers.pop() {
            *buffer = recycled;
        }

        let packet = QueuedPacket {
            stream_id,
            packet_index,
            buffer: packet_buffer,
        };

        if stream_id == alvr_packets::VIDEO {
            while state.video.len() >= MAX_PENDING_VIDEO_FRAMES {
                if let Some(dropped) = state.video.pop_front() {
                    recycle_buffer(&mut state.recycled_buffers, dropped.buffer);
                }
            }
            state.video.push_back(packet);
        } else {
            state.high_priority.push_back(packet);
        }

        self.shared.condvar.notify_one();

        Ok(())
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
    crate::configure_socket(&socket, config, SocketTransport::Tcp)?;

    let writer =
        MultiplexedTcpWriter::from_sink(SocketWriter(Arc::clone(&socket)), config.max_packet_size)?;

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

    fn make_packet_buffer(payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; SHARD_PREFIX_SIZE];
        buf.extend_from_slice(payload);
        buf
    }

    struct RecordingSink {
        data: Arc<Mutex<Vec<u8>>>,
        write_sizes: Arc<Mutex<Vec<usize>>>,
        write_count_cv: Arc<Condvar>,
    }

    impl Write for RecordingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.data.lock().extend_from_slice(buf);
            self.write_sizes.lock().push(buf.len());
            self.write_count_cv.notify_all();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct GatedRecordingSink {
        data: Arc<Mutex<Vec<u8>>>,
        write_sizes: Arc<Mutex<Vec<usize>>>,
        gate_state: Arc<(Mutex<(bool, bool)>, Condvar)>, // (first_write_entered, released)
    }

    impl Write for GatedRecordingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            {
                let (lock, cv) = &*self.gate_state;
                let mut state = lock.lock();
                if !state.0 {
                    state.0 = true;
                    cv.notify_all();
                    while !state.1 {
                        cv.wait(&mut state);
                    }
                }
            }
            self.data.lock().extend_from_slice(buf);
            self.write_sizes.lock().push(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn parse_wire_shards(mut bytes: &[u8]) -> Vec<(ShardPrefix, Vec<u8>)> {
        let mut shards = Vec::new();
        while !bytes.is_empty() {
            assert!(bytes.len() >= SHARD_PREFIX_SIZE);
            let prefix = ShardPrefix::read(&bytes[..SHARD_COMMON_PREFIX_SIZE]);
            let payload_len = u32::from_le_bytes(
                bytes[SHARD_COMMON_PREFIX_SIZE..SHARD_PREFIX_SIZE]
                    .try_into()
                    .unwrap(),
            ) as usize;
            bytes = &bytes[SHARD_PREFIX_SIZE..];
            assert!(bytes.len() >= payload_len);
            let payload = bytes[..payload_len].to_vec();
            bytes = &bytes[payload_len..];
            shards.push((prefix, payload));
        }
        shards
    }

    #[test]
    fn coalesced_video_frames_use_bounded_write_calls_and_reconstruct_identically() {
        let max_packet_size = 1400;
        let max_shard_payload = max_packet_size - SHARD_PREFIX_SIZE;

        // 1. Verify write syscall count for 25 KB (1 write) and 100 KB (<= 4 writes).
        let data = Arc::new(Mutex::new(Vec::new()));
        let write_sizes = Arc::new(Mutex::new(Vec::new()));
        let write_count_cv = Arc::new(Condvar::new());
        let sink = RecordingSink {
            data: Arc::clone(&data),
            write_sizes: Arc::clone(&write_sizes),
            write_count_cv: Arc::clone(&write_count_cv),
        };
        let writer = MultiplexedTcpWriter::from_sink(sink, max_packet_size).unwrap();

        let payload_25k: Vec<u8> = (0..(25 * 1024)).map(|i| (i % 251) as u8).collect();
        let mut pkt_25k = make_packet_buffer(&payload_25k);
        writer.send(alvr_packets::VIDEO, 0, &mut pkt_25k).unwrap();

        // Wait until the 25 KB frame is flushed.
        {
            let mut sizes = write_sizes.lock();
            while sizes.is_empty() {
                write_count_cv.wait(&mut sizes);
            }
            assert_eq!(
                sizes.len(),
                1,
                "25 KB video frame should coalesce into 1 write call"
            );
            assert!(sizes[0] <= COALESCE_CHUNK_SIZE);
            sizes.clear();
        }

        let payload_100k: Vec<u8> = (0..(100 * 1024))
            .map(|i| ((i * 7 + 3) % 251) as u8)
            .collect();
        let mut pkt_100k = make_packet_buffer(&payload_100k);
        writer.send(alvr_packets::VIDEO, 1, &mut pkt_100k).unwrap();

        let expected_100k_shards = payload_100k.len().div_ceil(max_shard_payload);
        let expected_100k_wire_len = payload_100k.len() + expected_100k_shards * SHARD_PREFIX_SIZE;
        let expected_total_wire_len = data.lock().len() + expected_100k_wire_len;

        // Wait until all bytes for the 100 KB frame have been written.
        {
            let mut sizes = write_sizes.lock();
            while data.lock().len() < expected_total_wire_len {
                write_count_cv.wait(&mut sizes);
            }
            assert!(
                (1..=4).contains(&sizes.len()),
                "100 KB video frame should complete in 1..=4 write calls, got {}",
                sizes.len()
            );
            for &sz in sizes.iter() {
                assert!(sz <= COALESCE_CHUNK_SIZE);
            }
        }
        drop(writer);

        // Verify every shard header on the wire obeys max_shard_payload.
        let captured = data.lock().clone();
        let shards = parse_wire_shards(&captured);
        assert_eq!(
            shards.len(),
            payload_25k.len().div_ceil(max_shard_payload) + expected_100k_shards
        );
        for (prefix, payload) in &shards {
            assert!(payload.len() <= max_shard_payload);
            assert!(prefix.shard_index < prefix.shards_count);
        }

        // 2. End-to-end reconstruction through real TCP sockets including interleaved streams
        //    and zero-byte payloads.
        let (sender_stream, receiver_stream) = connected_tcp_pair();
        let config = test_config(max_packet_size, Duration::from_secs(2));
        let (writer, _) = split_multiplexed(sender_stream, &config).unwrap();
        let (_, mut reader) = split_multiplexed(receiver_stream, &config).unwrap();

        let (mut queues, video_rx, _video_used) = make_stream_queues(alvr_packets::VIDEO, 4);
        let (ctrl_q, ctrl_rx, _ctrl_used) = make_stream_queues(alvr_packets::CONTROL, 4);
        let (audio_q, audio_rx, _audio_used) = make_stream_queues(alvr_packets::AUDIO, 4);
        queues.extend(ctrl_q);
        queues.extend(audio_q);

        writer
            .send(
                alvr_packets::VIDEO,
                10,
                &mut make_packet_buffer(&payload_100k),
            )
            .unwrap();
        writer
            .send(alvr_packets::CONTROL, 20, &mut make_packet_buffer(b""))
            .unwrap();
        writer
            .send(
                alvr_packets::AUDIO,
                30,
                &mut make_packet_buffer(b"audio-frame-payload"),
            )
            .unwrap();

        let mut got_video = None;
        let mut got_ctrl = None;
        let mut got_audio = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while (got_video.is_none() || got_ctrl.is_none() || got_audio.is_none())
            && Instant::now() < deadline
        {
            unwrap_con(reader.recv(&queues));
            if got_video.is_none() {
                got_video = video_rx.try_recv().ok();
            }
            if got_ctrl.is_none() {
                got_ctrl = ctrl_rx.try_recv().ok();
            }
            if got_audio.is_none() {
                got_audio = audio_rx.try_recv().ok();
            }
        }

        let v = got_video.expect("video packet should reconstruct");
        assert_eq!(v.index, 10);
        assert_eq!(&v.buffer[SHARD_PREFIX_SIZE..], payload_100k.as_slice());

        let c = got_ctrl.expect("zero-byte control packet should reconstruct");
        assert_eq!(c.index, 20);
        assert_eq!(&c.buffer[SHARD_PREFIX_SIZE..], b"");

        let a = got_audio.expect("audio packet should reconstruct");
        assert_eq!(a.index, 30);
        assert_eq!(&a.buffer[SHARD_PREFIX_SIZE..], b"audio-frame-payload");
    }

    #[test]
    fn control_preempts_queued_video_and_stale_video_frames_drop_cleanly() {
        let max_packet_size = 1400;
        let data = Arc::new(Mutex::new(Vec::new()));
        let write_sizes = Arc::new(Mutex::new(Vec::new()));
        let gate_state = Arc::new((Mutex::new((false, false)), Condvar::new()));

        let sink = GatedRecordingSink {
            data: Arc::clone(&data),
            write_sizes: Arc::clone(&write_sizes),
            gate_state: Arc::clone(&gate_state),
        };
        let writer = MultiplexedTcpWriter::from_sink(sink, max_packet_size).unwrap();

        // Send an in-flight multi-chunk video frame (80 KB -> 3 chunks).
        let frame0_payload = vec![0x10u8; 80 * 1024];
        writer
            .send(
                alvr_packets::VIDEO,
                0,
                &mut make_packet_buffer(&frame0_payload),
            )
            .unwrap();

        // Wait until the writer thread enters the first chunk's write_all and pauses at the gate.
        {
            let (lock, cv) = &*gate_state;
            let mut state = lock.lock();
            while !state.0 {
                cv.wait(&mut state);
            }
        }

        // While frame 0's first chunk is in progress, enqueue 4 more video frames (#1..=#4).
        // With MAX_PENDING_VIDEO_FRAMES = 2, frames #1 and #2 must be dropped before serialization,
        // leaving only #3 and #4 queued.
        let frame3_payload = vec![0x33u8; 4096];
        let frame4_payload = vec![0x44u8; 4096];
        writer
            .send(
                alvr_packets::VIDEO,
                1,
                &mut make_packet_buffer(&vec![0x11u8; 4096]),
            )
            .unwrap();
        writer
            .send(
                alvr_packets::VIDEO,
                2,
                &mut make_packet_buffer(&vec![0x22u8; 4096]),
            )
            .unwrap();
        writer
            .send(
                alvr_packets::VIDEO,
                3,
                &mut make_packet_buffer(&frame3_payload),
            )
            .unwrap();
        writer
            .send(
                alvr_packets::VIDEO,
                4,
                &mut make_packet_buffer(&frame4_payload),
            )
            .unwrap();

        // Enqueue high-priority CONTROL and AUDIO packets behind the queued video frames.
        writer
            .send(
                alvr_packets::CONTROL,
                99,
                &mut make_packet_buffer(b"keepalive-control"),
            )
            .unwrap();
        writer
            .send(
                alvr_packets::AUDIO,
                100,
                &mut make_packet_buffer(b"urgent-audio"),
            )
            .unwrap();

        // Release the gate and wait for the writer thread to drain all queued packets.
        {
            let (lock, cv) = &*gate_state;
            let mut state = lock.lock();
            state.1 = true;
            cv.notify_all();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = writer.shared.state.lock();
            let drained = state.high_priority.is_empty() && state.video.is_empty();
            drop(state);
            if drained {
                // Wait until the last frame (#4) is present in captured bytes.
                let shards = parse_wire_shards(&data.lock());
                let has_frame4_end = shards.iter().any(|(p, _)| {
                    p.stream_id == alvr_packets::VIDEO
                        && p.packet_index == 4
                        && p.shard_index + 1 == p.shards_count
                });
                if has_frame4_end {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for gated writer to drain"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(writer);

        let captured = data.lock().clone();
        let shards = parse_wire_shards(&captured);

        // Verify CONTROL #99 and AUDIO #100 preempted between chunks of VIDEO #0
        // (after shard 0 of VIDEO #0, before the final shard of VIDEO #0 and before VIDEO #3/#4).
        let ctrl_pos = shards
            .iter()
            .position(|(p, _)| p.stream_id == alvr_packets::CONTROL && p.packet_index == 99)
            .expect("CONTROL packet should be written");
        let audio_pos = shards
            .iter()
            .position(|(p, _)| p.stream_id == alvr_packets::AUDIO && p.packet_index == 100)
            .expect("AUDIO packet should be written");
        let video0_last_pos = shards
            .iter()
            .rposition(|(p, _)| p.stream_id == alvr_packets::VIDEO && p.packet_index == 0)
            .expect("VIDEO #0 should complete");
        let video3_first_pos = shards
            .iter()
            .position(|(p, _)| p.stream_id == alvr_packets::VIDEO && p.packet_index == 3)
            .expect("VIDEO #3 should be written");

        assert!(
            ctrl_pos < video0_last_pos && audio_pos < video0_last_pos,
            "CONTROL and AUDIO should interleave before VIDEO #0 finishes remaining chunks"
        );
        assert!(
            ctrl_pos < video3_first_pos && audio_pos < video3_first_pos,
            "CONTROL and AUDIO should preempt queued VIDEO frames"
        );

        // Verify stale VIDEO #1 and #2 were never serialized onto the wire.
        assert!(
            !shards
                .iter()
                .any(|(p, _)| p.stream_id == alvr_packets::VIDEO
                    && (p.packet_index == 1 || p.packet_index == 2)),
            "stale VIDEO #1 and #2 should have been dropped before serialization"
        );

        // Feed the exact captured wire bytes through MultiplexedTcpReader to prove framing integrity.
        let (mut sender_sock, mut reader, _unused_writer) =
            tcp_pair(max_packet_size, Duration::from_secs(2));
        let (mut queues, video_rx, _v_used) = make_stream_queues(alvr_packets::VIDEO, 8);
        let (ctrl_q, ctrl_rx, _c_used) = make_stream_queues(alvr_packets::CONTROL, 4);
        let (audio_q, audio_rx, _a_used) = make_stream_queues(alvr_packets::AUDIO, 4);
        queues.extend(ctrl_q);
        queues.extend(audio_q);

        let writer_thread = thread::spawn(move || {
            sender_sock.write_all(&captured).unwrap();
        });
        for _ in 0..shards.len() {
            unwrap_con(reader.recv(&queues));
        }
        writer_thread.join().unwrap();

        let ctrl_pkt = ctrl_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(ctrl_pkt.index, 99);
        assert_eq!(&ctrl_pkt.buffer[SHARD_PREFIX_SIZE..], b"keepalive-control");

        let audio_pkt = audio_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(audio_pkt.index, 100);
        assert_eq!(&audio_pkt.buffer[SHARD_PREFIX_SIZE..], b"urgent-audio");

        let v0 = video_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(v0.index, 0);
        assert_eq!(&v0.buffer[SHARD_PREFIX_SIZE..], frame0_payload.as_slice());

        let v3 = video_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(v3.index, 3);
        assert_eq!(&v3.buffer[SHARD_PREFIX_SIZE..], frame3_payload.as_slice());

        let v4 = video_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(v4.index, 4);
        assert_eq!(&v4.buffer[SHARD_PREFIX_SIZE..], frame4_payload.as_slice());

        assert!(video_rx.try_recv().is_err());
    }

    #[test]
    fn stalled_peer_triggers_bounded_write_timeout_and_latches_fatal_error() {
        let (sender_stream, _stalled_receiver) = connected_tcp_pair();
        // Use small custom socket buffers and a 100ms timeout so the loopback send buffer fills
        // quickly and triggers the bounded write timeout deterministically.
        let config = SocketConnectionConfig {
            timeout: Duration::from_millis(100),
            buffer_config: SocketBufferConfig {
                send_size_bytes: alvr_session::SocketBufferSize::Custom(16 * 1024),
                recv_size_bytes: alvr_session::SocketBufferSize::Custom(16 * 1024),
            },
            max_packet_size: 1400,
            dscp: None,
            enable_udp: false,
        };
        let (writer, _) = split_multiplexed(sender_stream, &config).unwrap();

        let payload = vec![0xABu8; 64 * 1024];
        let start = Instant::now();
        let mut observed_fatal = false;

        for idx in 0u32..500 {
            let send_start = Instant::now();
            let res = writer.send(alvr_packets::VIDEO, idx, &mut make_packet_buffer(&payload));
            assert!(
                send_start.elapsed() < Duration::from_millis(50),
                "send() should never block on socket I/O"
            );

            if res.is_err() {
                observed_fatal = true;
                break;
            }

            // Also verify control_sender never hangs while the writer is blocked on the stalled peer.
            let ctrl_start = Instant::now();
            let ctrl_res = writer.send(
                alvr_packets::CONTROL,
                idx,
                &mut make_packet_buffer(b"keepalive"),
            );
            assert!(
                ctrl_start.elapsed() < Duration::from_millis(50),
                "control_sender must not hang when peer stalls"
            );
            if ctrl_res.is_err() {
                observed_fatal = true;
                break;
            }

            if start.elapsed() > Duration::from_secs(2) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert!(
            observed_fatal,
            "stalled peer should trigger a bounded write timeout and latch a fatal error"
        );
        assert!(
            start.elapsed() < crate::KEEPALIVE_TIMEOUT,
            "write timeout error should surface before KEEPALIVE_TIMEOUT"
        );

        // Subsequent sends must immediately fail with the latched fatal error.
        let followup_start = Instant::now();
        assert!(
            writer
                .send(
                    alvr_packets::CONTROL,
                    999,
                    &mut make_packet_buffer(b"keepalive")
                )
                .is_err()
        );
        assert!(followup_start.elapsed() < Duration::from_millis(50));

        // Dropping writer shuts down cleanly without hanging.
        let drop_start = Instant::now();
        drop(writer);
        assert!(drop_start.elapsed() < Duration::from_millis(200));
    }
}
