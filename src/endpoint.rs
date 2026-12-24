use log::{debug, error};

use crate::packet::{read_fragment_header, read_packet_header, write_packet_header};
use crate::sequence_buffer::SequenceBuffer;
use crate::{FRAGMENT_HEADER_BYTES, MAX_PACKET_HEADER_BYTES};

/// What a received packet may carry on top of `max_packet_size`: the largest packet
/// header, plus a fragment header. The receive length gate allows exactly this much.
const MAX_RECEIVED_PACKET_OVERHEAD: usize = MAX_PACKET_HEADER_BYTES + FRAGMENT_HEADER_BYTES;

/// Configuration for an [`Endpoint`].
///
/// [`Config::default`] returns sensible defaults for a client/server game exchanging
/// packets at 60HZ.
#[derive(Debug, Clone)]
pub struct Config {
    /// Name of the endpoint. Used in log output.
    pub name: String,
    /// Maximum packet size that can be sent or received (bytes).
    pub max_packet_size: usize,
    /// Packets larger than this many bytes are sent as fragments.
    pub fragment_above: usize,
    /// Maximum number of fragments per-packet. 256 max. Must be large enough to cover
    /// `max_packet_size` at `fragment_size` bytes per fragment.
    ///
    /// The receiver drops a fragment whose packet has more fragments than its own
    /// `max_fragments`, so it must be at least the fragment count the other side sends.
    pub max_fragments: usize,
    /// Size of each fragment (bytes).
    ///
    /// Both sides must use the same value: the receiver drops a fragment larger than its
    /// own `fragment_size`, and any fragment but the last that is not exactly that size.
    pub fragment_size: usize,
    /// Maximum number of acks buffered between calls to [`Endpoint::clear_acks`].
    pub ack_buffer_size: usize,
    /// Number of sent packets tracked for acks, packet loss and bandwidth stats. Rounded
    /// up to a power of two.
    ///
    /// Packet loss is sampled over the oldest `sent_packets_buffer_size / 2` entries, so
    /// a value below 4 measures it over at most one packet, and a value of 1 never
    /// measures it (it reads 0). Sent and acked bandwidth are sampled over the same
    /// entries and need two samples, so a value below 4 never measures them (they
    /// read 0).
    pub sent_packets_buffer_size: usize,
    /// Number of received packets tracked. Also the window for stale and duplicate packet
    /// rejection. Rounded up to a power of two.
    ///
    /// Received bandwidth is sampled over the oldest `received_packets_buffer_size / 2`
    /// entries and needs two samples, so a value below 4 never measures it (it reads 0).
    pub received_packets_buffer_size: usize,
    /// Number of packets that can be under reassembly from fragments at the same time.
    /// Rounded up to a power of two.
    pub fragment_reassembly_buffer_size: usize,
    /// Exponential smoothing factor for the rtt moving average. Must be in `[0.0, 1.0]`.
    pub rtt_smoothing_factor: f32,
    /// Number of rtt samples kept for min/max/avg rtt and jitter.
    pub rtt_history_size: usize,
    /// Exponential smoothing factor for packet loss. Must be in `[0.0, 1.0]`.
    pub packet_loss_smoothing_factor: f32,
    /// Exponential smoothing factor for bandwidth. Must be in `[0.0, 1.0]`.
    pub bandwidth_smoothing_factor: f32,
    /// Assumed network header overhead per-packet, used only for bandwidth stats. 28 = IPv4 + UDP.
    pub packet_header_size: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: "endpoint".to_string(),
            max_packet_size: 16 * 1024,
            fragment_above: 1024,
            max_fragments: 16,
            fragment_size: 1024,
            ack_buffer_size: 256,
            sent_packets_buffer_size: 256,
            received_packets_buffer_size: 256,
            fragment_reassembly_buffer_size: 64,
            rtt_smoothing_factor: 0.0025,
            rtt_history_size: 512,
            packet_loss_smoothing_factor: 0.1,
            bandwidth_smoothing_factor: 0.1,
            packet_header_size: 28, // note: UDP over IPv4 = 20 + 8 bytes, UDP over IPv6 = 40 + 8 bytes
        }
    }
}

/// Counters tracked by an [`Endpoint`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Counters {
    /// Packets sent through the endpoint.
    pub num_packets_sent: u64,
    /// Packets received by the endpoint, including invalid, stale and duplicate packets.
    pub num_packets_received: u64,
    /// Sent packets acked by the other side.
    pub num_packets_acked: u64,
    /// Received packets dropped because they fell outside the receive window.
    pub num_packets_stale: u64,
    /// Received packets dropped because their header could not be read.
    pub num_packets_invalid: u64,
    /// Packets rejected by [`Endpoint::send_packet`] for exceeding [`Config::max_packet_size`].
    pub num_packets_too_large_to_send: u64,
    /// Received packets dropped for exceeding [`Config::max_packet_size`].
    pub num_packets_too_large_to_receive: u64,
    /// Fragments sent (fragmented packets also count once in `num_packets_sent`).
    pub num_fragments_sent: u64,
    /// Fragments received and stored for reassembly.
    pub num_fragments_received: u64,
    /// Fragments dropped because their header was invalid or they could not be buffered.
    pub num_fragments_invalid: u64,
    /// Received packets dropped because a packet with the same sequence number was
    /// already received.
    pub num_packets_duplicate: u64,
}

/// Bandwidth statistics, in kilobits per-second.
///
/// Each figure is computed by [`Endpoint::update`] from the send or receive times of
/// the packets in its window, not from the current time, so when traffic stops the
/// figures settle on the rate of the last packets in the window rather than falling to
/// zero.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Bandwidth {
    /// Outgoing bandwidth over the sent packet window. Each sent packet counts once as
    /// [`Config::packet_header_size`] plus its payload, whether or not it was
    /// fragmented; reliable's own packet and fragment headers are not counted.
    pub sent_kbps: f32,
    /// Incoming bandwidth over the received packet window. Each packet accepted by the
    /// `process` closure counts as [`Config::packet_header_size`] plus the packet as
    /// received, including reliable's packet header (for a fragmented packet, the
    /// reassembled packet, without fragment headers). Rejected packets are not counted.
    pub received_kbps: f32,
    /// Outgoing bandwidth restricted to packets that were acked, counted as for
    /// `sent_kbps`.
    pub acked_kbps: f32,
}

#[derive(Clone, Copy, Default)]
struct SentPacketData {
    time: f64,
    acked: bool,
    packet_bytes: u32,
}

#[derive(Clone, Copy, Default)]
struct ReceivedPacketData {
    time: f64,
    packet_bytes: u32,
}

struct FragmentReassemblyData {
    num_fragments_received: usize,
    num_fragments_total: usize,
    packet_data: Vec<u8>,
    packet_bytes: usize,
    packet_header_bytes: usize,
    fragment_received: [bool; 256],
}

impl Default for FragmentReassemblyData {
    fn default() -> Self {
        Self {
            num_fragments_received: 0,
            num_fragments_total: 0,
            packet_data: Vec::new(),
            packet_bytes: 0,
            packet_header_bytes: 0,
            fragment_received: [false; 256],
        }
    }
}

impl FragmentReassemblyData {
    fn store_fragment(
        &mut self,
        sequence: u16,
        ack: u16,
        ack_bits: u32,
        fragment_id: usize,
        fragment_size: usize,
        mut fragment_data: &[u8],
    ) -> bool {
        if fragment_id == 0 {
            let mut packet_header = [0u8; MAX_PACKET_HEADER_BYTES];
            let packet_header_bytes =
                write_packet_header(&mut packet_header, sequence, ack, ack_bits);
            self.packet_header_bytes = packet_header_bytes;
            self.packet_data
                [MAX_PACKET_HEADER_BYTES - packet_header_bytes..MAX_PACKET_HEADER_BYTES]
                .copy_from_slice(&packet_header[..packet_header_bytes]);
            fragment_data = &fragment_data[packet_header_bytes..];
        }

        if fragment_id == self.num_fragments_total - 1 {
            self.packet_bytes =
                (self.num_fragments_total - 1) * fragment_size + fragment_data.len();
        }

        let offset = MAX_PACKET_HEADER_BYTES + fragment_id * fragment_size;
        let end_offset = offset + fragment_data.len();
        if end_offset > self.packet_data.len() {
            debug!(
                "[reliable] invalid fragment size {} (would write past {}/{})",
                fragment_data.len(),
                end_offset,
                self.packet_data.len()
            );
            return false;
        }

        self.packet_data[offset..end_offset].copy_from_slice(fragment_data);
        true
    }
}

fn smoothed_bandwidth_kbps<T: Default>(
    buffer: &SequenceBuffer<T>,
    buffer_size: usize,
    current_kbps: f32,
    smoothing_factor: f32,
    sample: impl Fn(&T) -> Option<(f64, u32)>,
) -> f32 {
    let base_sequence = buffer.sequence().wrapping_sub(buffer_size as u16);
    let num_samples = buffer_size / 2;
    let mut bytes_sent: u64 = 0;
    let mut start_time: Option<f64> = None;
    let mut finish_time = 0.0;
    for i in 0..num_samples {
        let Some(entry) = buffer.find(base_sequence.wrapping_add(i as u16)) else {
            continue;
        };
        let Some((time, packet_bytes)) = sample(entry) else {
            continue;
        };
        bytes_sent += u64::from(packet_bytes);
        if start_time.is_none_or(|start_time| time < start_time) {
            start_time = Some(time);
        }
        if time > finish_time {
            finish_time = time;
        }
    }
    if let Some(start_time) = start_time
        && finish_time > start_time
    {
        let kbps = (bytes_sent as f64 / (finish_time - start_time) * 8.0 / 1000.0) as f32;
        if (current_kbps - kbps).abs() > 0.00001 {
            current_kbps + (kbps - current_kbps) * smoothing_factor
        } else {
            kbps
        }
    } else {
        current_kbps
    }
}

/// A reliable endpoint.
///
/// One endpoint per connection: a client has one, a server has one per client slot.
/// There is no locking inside: every operation takes `&mut self`, so the borrow checker
/// enforces the C library's caveat that an endpoint must not be used concurrently.
pub struct Endpoint {
    config: Config,
    time: f64,
    rtt: f32,
    rtt_min: f32,
    rtt_max: f32,
    rtt_avg: f32,
    jitter_avg_vs_min_rtt: f32,
    jitter_max_vs_min_rtt: f32,
    jitter_stddev_vs_avg_rtt: f32,
    packet_loss: f32,
    sent_bandwidth_kbps: f32,
    received_bandwidth_kbps: f32,
    acked_bandwidth_kbps: f32,
    acks: Vec<u16>,
    sequence: u16,
    rtt_history_buffer: Vec<f32>,
    // scratch buffer for outgoing packets, so the send path doesn't allocate.
    // sized for whichever is larger: a regular packet or a fragment
    transmit_buffer: Vec<u8>,
    sent_packets: SequenceBuffer<SentPacketData>,
    received_packets: SequenceBuffer<ReceivedPacketData>,
    fragment_reassembly: SequenceBuffer<FragmentReassemblyData>,
    counters: Counters,
}

impl Endpoint {
    /// Creates an endpoint with the given config and current time in seconds.
    ///
    /// # Panics
    ///
    /// Panics if the config is invalid: zero sizes, a packet buffer size above `16384`,
    /// `max_fragments > 256`, `fragment_above > max_packet_size`, insufficient fragment
    /// capacity, a fragment capacity or `packet_header_size` that makes a packet length
    /// overflow the `u32` the port carries lengths in, or a smoothing factor outside
    /// `[0.0, 1.0]` (which includes `NaN`).
    pub fn new(config: Config, time: f64) -> Self {
        assert!(config.max_packet_size > 0);
        assert!(config.fragment_above > 0);
        assert!(config.max_fragments > 0);
        assert!(config.max_fragments <= 256);
        assert!(config.fragment_size > 0);
        assert!(config.fragment_above <= config.max_packet_size);
        // max_fragments * fragment_size must cover max_packet_size. Compare using
        // division because the product could overflow usize.
        assert!(config.max_fragments > (config.max_packet_size - 1) / config.fragment_size);

        // C 1.4.3 (259f4c8), reliable.c:624:
        //     if ( (int64_t) config->max_fragments * config->fragment_size > (int64_t) INT_MAX - RELIABLE_MAX_PACKET_HEADER_BYTES )
        // the port allocates exactly this length as the reassembly buffer, and a
        // received fragment count is refused above max_fragments before it gets there,
        // so bounding it here bounds the buffer
        assert!(
            config
                .max_fragments
                .checked_mul(config.fragment_size)
                .and_then(|bytes| bytes.checked_add(MAX_PACKET_HEADER_BYTES))
                .is_some_and(|bytes| u32::try_from(bytes).is_ok()),
            "max_fragments * fragment_size must fit a u32 packet length"
        );
        assert!(config.ack_buffer_size > 0);
        // C reference (rel-buf-size-cap): the packet buffers are capped at 16384 entries
        assert!(config.sent_packets_buffer_size > 0);
        assert!(config.sent_packets_buffer_size <= 16384);
        assert!(config.received_packets_buffer_size > 0);
        assert!(config.received_packets_buffer_size <= 16384);
        assert!(config.fragment_reassembly_buffer_size > 0);
        assert!(config.fragment_reassembly_buffer_size <= 16384);
        assert!(config.rtt_history_size > 0);
        assert!(
            (0.0..=1.0).contains(&config.rtt_smoothing_factor),
            "rtt_smoothing_factor must be in [0.0, 1.0]"
        );
        assert!(
            (0.0..=1.0).contains(&config.packet_loss_smoothing_factor),
            "packet_loss_smoothing_factor must be in [0.0, 1.0]"
        );
        assert!(
            (0.0..=1.0).contains(&config.bandwidth_smoothing_factor),
            "bandwidth_smoothing_factor must be in [0.0, 1.0]"
        );

        // C 1.4.3 (6055a51), reliable.c:644:
        //     if ( (int64_t) config->packet_header_size + (int64_t) config->max_packet_size > INT_MAX )
        // C's bound is INT_MAX because its lengths are int. The port stores this sum as
        // the u32 the bandwidth counters carry, so u32 is the length it has to fit.
        // reliable.c:638, `packet_header_size < 0`, needs no check here: the field is a
        // usize and cannot be negative. A caller who casts a negative int into it lands
        // on a huge value, which this check refuses.
        let sent_packet_length = config
            .packet_header_size
            .checked_add(config.max_packet_size);
        assert!(
            sent_packet_length.is_some_and(|bytes| u32::try_from(bytes).is_ok()),
            "packet_header_size + max_packet_size must fit a u32 packet length"
        );

        // the receive path stores the same sum for a packet that arrives carrying both
        // headers, and that is the largest length either path can reach
        let received_packet_length =
            sent_packet_length.and_then(|bytes| bytes.checked_add(MAX_RECEIVED_PACKET_OVERHEAD));
        assert!(
            received_packet_length.is_some_and(|bytes| u32::try_from(bytes).is_ok()),
            "packet_header_size plus the largest receivable packet must fit a u32 packet length"
        );

        let transmit_buffer_size = (config.max_packet_size + MAX_PACKET_HEADER_BYTES)
            .max(FRAGMENT_HEADER_BYTES + MAX_PACKET_HEADER_BYTES + config.fragment_size);

        Self {
            time,
            rtt: 0.0,
            rtt_min: 0.0,
            rtt_max: 0.0,
            rtt_avg: 0.0,
            jitter_avg_vs_min_rtt: 0.0,
            jitter_max_vs_min_rtt: 0.0,
            jitter_stddev_vs_avg_rtt: 0.0,
            packet_loss: 0.0,
            sent_bandwidth_kbps: 0.0,
            received_bandwidth_kbps: 0.0,
            acked_bandwidth_kbps: 0.0,
            acks: Vec::with_capacity(config.ack_buffer_size),
            sequence: 0,
            rtt_history_buffer: vec![-1.0; config.rtt_history_size],
            transmit_buffer: vec![0; transmit_buffer_size],
            sent_packets: SequenceBuffer::new(config.sent_packets_buffer_size),
            received_packets: SequenceBuffer::new(config.received_packets_buffer_size),
            fragment_reassembly: SequenceBuffer::new(config.fragment_reassembly_buffer_size),
            counters: Counters::default(),
            config,
        }
    }

    /// The endpoint's configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the sequence number the next sent packet will have. Use it to map acked
    /// sequence numbers back to the contents of packets you sent.
    pub fn next_packet_sequence(&self) -> u16 {
        self.sequence
    }

    /// Sends a packet. The packet is handed to the `transmit` closure as
    /// `(sequence, packet_data)`, split into fragments first if larger than
    /// [`Config::fragment_above`]. The closure must not send packets on the same
    /// endpoint (the endpoint's transmit scratch buffer is in use while it runs).
    ///
    /// # Panics
    ///
    /// Panics if `packet_data` is empty.
    pub fn send_packet(&mut self, packet_data: &[u8], mut transmit: impl FnMut(u16, &[u8])) {
        assert!(!packet_data.is_empty());

        let packet_bytes = packet_data.len();

        if packet_bytes > self.config.max_packet_size {
            error!(
                "[{}] packet too large to send. packet is {} bytes, maximum is {}",
                self.config.name, packet_bytes, self.config.max_packet_size
            );
            self.counters.num_packets_too_large_to_send += 1;
            return;
        }

        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);

        let (ack, ack_bits) = self.received_packets.generate_ack_bits();

        debug!("[{}] sending packet {}", self.config.name, sequence);

        let time = self.time;
        // packet_bytes is at most max_packet_size (checked above), and
        // packet_header_size + max_packet_size is checked to fit a u32 at endpoint create
        let sent_packet_bytes = u32::try_from(self.config.packet_header_size + packet_bytes)
            .expect("sent packet length fits a u32, refused at endpoint create otherwise");
        let sent_packet_data = self
            .sent_packets
            .insert(sequence)
            .expect("sent packet data");
        sent_packet_data.time = time;
        sent_packet_data.packet_bytes = sent_packet_bytes;
        sent_packet_data.acked = false;

        if packet_bytes <= self.config.fragment_above {
            // regular packet

            debug!(
                "[{}] sending packet {} without fragmentation",
                self.config.name, sequence
            );

            let packet_header_bytes =
                write_packet_header(&mut self.transmit_buffer, sequence, ack, ack_bits);

            self.transmit_buffer[packet_header_bytes..packet_header_bytes + packet_bytes]
                .copy_from_slice(packet_data);

            transmit(
                sequence,
                &self.transmit_buffer[..packet_header_bytes + packet_bytes],
            );
        } else {
            // fragmented packet

            let mut packet_header = [0u8; MAX_PACKET_HEADER_BYTES];
            let packet_header_bytes =
                write_packet_header(&mut packet_header, sequence, ack, ack_bits);

            let num_fragments = packet_bytes.div_ceil(self.config.fragment_size);

            debug!(
                "[{}] sending packet {} as {} fragments",
                self.config.name, sequence, num_fragments
            );

            assert!(num_fragments >= 1);
            assert!(num_fragments <= self.config.max_fragments);

            let mut q = 0;

            for fragment_id in 0..num_fragments {
                let mut p = 0;

                self.transmit_buffer[p] = 1;
                p += 1;
                self.transmit_buffer[p..p + 2].copy_from_slice(&sequence.to_le_bytes());
                p += 2;
                self.transmit_buffer[p] = fragment_id as u8;
                p += 1;
                self.transmit_buffer[p] = (num_fragments - 1) as u8;
                p += 1;

                if fragment_id == 0 {
                    self.transmit_buffer[p..p + packet_header_bytes]
                        .copy_from_slice(&packet_header[..packet_header_bytes]);
                    p += packet_header_bytes;
                }

                let bytes_to_copy = self.config.fragment_size.min(packet_bytes - q);

                self.transmit_buffer[p..p + bytes_to_copy]
                    .copy_from_slice(&packet_data[q..q + bytes_to_copy]);
                p += bytes_to_copy;
                q += bytes_to_copy;

                transmit(sequence, &self.transmit_buffer[..p]);

                self.counters.num_fragments_sent += 1;
            }
        }

        self.counters.num_packets_sent += 1;
    }

    /// Call this for each packet received from your socket. Valid packets are passed to
    /// the `process` closure as `(sequence, packet_data)`; return true to accept and ack
    /// the packet, false to reject it (rejected packets are not acked and may be
    /// processed again if they arrive again). Stale and duplicate packets are dropped.
    ///
    /// The acks a packet carries for packets this endpoint sent are applied only when
    /// `process` accepts it: the acks in a rejected packet are discarded, and are
    /// reported only if a later accepted packet carries them again.
    pub fn receive_packet(
        &mut self,
        packet_data: &[u8],
        mut process: impl FnMut(u16, &[u8]) -> bool,
    ) {
        self.receive_packet_internal(packet_data, &mut process);
    }

    fn receive_packet_internal(
        &mut self,
        packet_data: &[u8],
        process: &mut dyn FnMut(u16, &[u8]) -> bool,
    ) {
        if packet_data.is_empty() {
            self.counters.num_packets_invalid += 1;
            return;
        }

        let packet_bytes = packet_data.len();

        if packet_bytes > self.config.max_packet_size + MAX_RECEIVED_PACKET_OVERHEAD {
            debug!(
                "[{}] packet too large to receive. packet is at least {} bytes, maximum is {}",
                self.config.name,
                packet_bytes - (MAX_PACKET_HEADER_BYTES + FRAGMENT_HEADER_BYTES),
                self.config.max_packet_size
            );
            self.counters.num_packets_too_large_to_receive += 1;
            return;
        }

        let prefix_byte = packet_data[0];

        if (prefix_byte & 1) == 0 {
            // regular packet

            self.counters.num_packets_received += 1;

            let Some(header) = read_packet_header(&self.config.name, packet_data) else {
                debug!(
                    "[{}] ignoring invalid packet. could not read packet header",
                    self.config.name
                );
                self.counters.num_packets_invalid += 1;
                return;
            };

            debug_assert!(header.bytes <= packet_bytes);

            let packet_payload_bytes = packet_bytes - header.bytes;

            if packet_payload_bytes > self.config.max_packet_size {
                debug!(
                    "[{}] packet too large to receive. packet is at {} bytes, maximum is {}",
                    self.config.name, packet_payload_bytes, self.config.max_packet_size
                );
                self.counters.num_packets_too_large_to_receive += 1;
                return;
            }

            if !self.received_packets.can_insert(header.sequence) {
                debug!(
                    "[{}] ignoring stale packet {}",
                    self.config.name, header.sequence
                );
                self.counters.num_packets_stale += 1;
                return;
            }

            if self.received_packets.exists(header.sequence) {
                debug!(
                    "[{}] ignoring duplicate packet {}",
                    self.config.name, header.sequence
                );
                self.counters.num_packets_duplicate += 1;
                return;
            }

            debug!(
                "[{}] processing packet {}",
                self.config.name, header.sequence
            );

            if process(header.sequence, &packet_data[header.bytes..]) {
                debug!(
                    "[{}] process packet {} successful",
                    self.config.name, header.sequence
                );

                let time = self.time;
                // packet_bytes is at most max_packet_size + MAX_RECEIVED_PACKET_OVERHEAD
                // (the receive gate above), and that sum plus packet_header_size is
                // checked to fit a u32 at endpoint create
                let received_packet_bytes = u32::try_from(
                    self.config.packet_header_size + packet_bytes,
                )
                .expect("received packet length fits a u32, refused at endpoint create otherwise");
                let received_packet_data = self
                    .received_packets
                    .insert(header.sequence)
                    .expect("received packet data");
                received_packet_data.time = time;
                received_packet_data.packet_bytes = received_packet_bytes;

                self.fragment_reassembly.advance(header.sequence);

                let mut ack_bits = header.ack_bits;
                for i in 0..32u16 {
                    if (ack_bits & 1) != 0 {
                        let ack_sequence = header.ack.wrapping_sub(i);

                        if let Some(sent_packet_data) = self.sent_packets.find_mut(ack_sequence)
                            && !sent_packet_data.acked
                        {
                            if self.acks.len() < self.config.ack_buffer_size {
                                debug!("[{}] acked packet {}", self.config.name, ack_sequence);
                                self.acks.push(ack_sequence);
                                self.counters.num_packets_acked += 1;
                                sent_packet_data.acked = true;

                                let rtt = ((self.time - sent_packet_data.time) as f32) * 1000.0;
                                let rtt = rtt.max(0.0);

                                let index = ack_sequence as usize % self.config.rtt_history_size;
                                self.rtt_history_buffer[index] = rtt;

                                if (self.rtt == 0.0 && rtt > 0.0)
                                    || (self.rtt - rtt).abs() < 0.00001
                                {
                                    self.rtt = rtt;
                                } else {
                                    self.rtt += (rtt - self.rtt) * self.config.rtt_smoothing_factor;
                                }
                            } else {
                                error!(
                                    "[{}] ack buffer is full. dropped ack for packet {}. make sure you call clear_acks",
                                    self.config.name, ack_sequence
                                );
                            }
                        }
                    }
                    ack_bits >>= 1;
                }
            } else {
                debug!("[{}] process packet failed", self.config.name);
            }
        } else {
            // fragment packet

            let Some(fragment_header) = read_fragment_header(
                &self.config.name,
                packet_data,
                self.config.max_fragments,
                self.config.fragment_size,
            ) else {
                debug!(
                    "[{}] ignoring invalid fragment. could not read fragment header",
                    self.config.name
                );
                self.counters.num_fragments_invalid += 1;
                return;
            };

            if self.received_packets.exists(fragment_header.sequence) {
                debug!(
                    "[{}] ignoring fragment {} of packet {}. packet already received",
                    self.config.name, fragment_header.fragment_id, fragment_header.sequence
                );
                return;
            }

            // a fragment outside the received window is stale and refused here, before
            // any reassembly entry exists, matching the regular receive path

            if !self.received_packets.can_insert(fragment_header.sequence) {
                debug!(
                    "[{}] ignoring stale fragment {} of packet {}",
                    self.config.name, fragment_header.fragment_id, fragment_header.sequence
                );
                self.counters.num_fragments_invalid += 1;
                return;
            }

            if !self.fragment_reassembly.exists(fragment_header.sequence) {
                let Some(reassembly_data) = self
                    .fragment_reassembly
                    .insert_advance_first(fragment_header.sequence)
                else {
                    debug!(
                        "[{}] ignoring invalid fragment. could not insert in reassembly buffer (stale)",
                        self.config.name
                    );
                    self.counters.num_fragments_invalid += 1;
                    return;
                };

                let packet_buffer_size = MAX_PACKET_HEADER_BYTES
                    + fragment_header.num_fragments * self.config.fragment_size;

                reassembly_data.num_fragments_total = fragment_header.num_fragments;
                reassembly_data.packet_data = vec![0; packet_buffer_size];

                // the received window moves when the reassembled packet is accepted
                // through the regular receive path, never when a fragment arrives
            }

            let reassembly_data = self
                .fragment_reassembly
                .find_mut(fragment_header.sequence)
                .expect("reassembly data");

            if fragment_header.num_fragments != reassembly_data.num_fragments_total {
                debug!(
                    "[{}] ignoring invalid fragment. fragment count mismatch. expected {}, got {}",
                    self.config.name,
                    reassembly_data.num_fragments_total,
                    fragment_header.num_fragments
                );
                self.counters.num_fragments_invalid += 1;
                return;
            }

            if reassembly_data.fragment_received[fragment_header.fragment_id] {
                debug!(
                    "[{}] ignoring fragment {} of packet {}. fragment already received",
                    self.config.name, fragment_header.fragment_id, fragment_header.sequence
                );
                return;
            }

            debug!(
                "[{}] received fragment {} of packet {} ({}/{})",
                self.config.name,
                fragment_header.fragment_id,
                fragment_header.sequence,
                reassembly_data.num_fragments_received + 1,
                fragment_header.num_fragments
            );

            if !reassembly_data.store_fragment(
                fragment_header.sequence,
                fragment_header.ack,
                fragment_header.ack_bits,
                fragment_header.fragment_id,
                self.config.fragment_size,
                &packet_data[fragment_header.bytes..],
            ) {
                error!(
                    "[{}] ignoring fragment {} of packet {}. could not store fragment data",
                    self.config.name, fragment_header.fragment_id, fragment_header.sequence
                );
                self.counters.num_fragments_invalid += 1;
                return;
            }

            reassembly_data.num_fragments_received += 1;
            reassembly_data.fragment_received[fragment_header.fragment_id] = true;

            if reassembly_data.num_fragments_received == reassembly_data.num_fragments_total {
                debug!(
                    "[{}] completed reassembly of packet {}",
                    self.config.name, fragment_header.sequence
                );

                let packet_header_bytes = reassembly_data.packet_header_bytes;
                let reassembled_packet_bytes = reassembly_data.packet_bytes;
                let reassembled_packet_data = std::mem::take(&mut reassembly_data.packet_data);

                self.receive_packet_internal(
                    &reassembled_packet_data[MAX_PACKET_HEADER_BYTES - packet_header_bytes
                        ..MAX_PACKET_HEADER_BYTES + reassembled_packet_bytes],
                    process,
                );

                self.fragment_reassembly.remove(fragment_header.sequence);
            }

            self.counters.num_fragments_received += 1;
        }
    }

    /// The sequence numbers of sent packets acked since the last call to
    /// [`clear_acks`](Self::clear_acks).
    pub fn acks(&self) -> &[u16] {
        &self.acks
    }

    /// Clears the ack array. Call this once per-frame after processing acks. If you
    /// don't, the ack buffer fills up and new acks are dropped.
    pub fn clear_acks(&mut self) {
        self.acks.clear();
    }

    /// Drains the ack array: yields the sequence numbers of sent packets acked since the
    /// last clear or drain, leaving the array empty. A one-call alternative to
    /// [`acks`](Self::acks) followed by [`clear_acks`](Self::clear_acks) that makes the
    /// clear impossible to forget.
    ///
    /// ```
    /// # use reliable::{Config, Endpoint};
    /// # let mut endpoint = Endpoint::new(Config::default(), 0.0);
    /// for _acked_sequence in endpoint.drain_acks() {
    ///     // resend-tracking for this packet can be released
    /// }
    /// assert!(endpoint.acks().is_empty());
    /// ```
    pub fn drain_acks(&mut self) -> impl Iterator<Item = u16> + '_ {
        self.acks.drain(..)
    }

    /// Resets the endpoint to its initial state: acks, counters, sequence number, all
    /// tracking buffers, the rtt history and every rtt, jitter, packet loss and
    /// bandwidth statistic are cleared. The config is kept, so the endpoint is
    /// immediately usable again.
    pub fn reset(&mut self) {
        self.acks.clear();
        self.sequence = 0;
        self.counters = Counters::default();

        // every value a getter can return goes back to what it was at create, so the
        // documented promise holds for the statistics as well as for the buffers

        self.rtt = 0.0;
        self.rtt_min = 0.0;
        self.rtt_max = 0.0;
        self.rtt_avg = 0.0;
        self.jitter_avg_vs_min_rtt = 0.0;
        self.jitter_max_vs_min_rtt = 0.0;
        self.jitter_stddev_vs_avg_rtt = 0.0;
        self.packet_loss = 0.0;
        self.sent_bandwidth_kbps = 0.0;
        self.received_bandwidth_kbps = 0.0;
        self.acked_bandwidth_kbps = 0.0;

        self.rtt_history_buffer.fill(-1.0);

        self.sent_packets.reset();
        self.received_packets.reset();
        self.fragment_reassembly.reset();
    }

    /// Updates rtt, jitter, packet loss and bandwidth stats. Call once per-frame with
    /// the current time in seconds. `time` should be monotonically non-decreasing.
    pub fn update(&mut self, time: f64) {
        self.time = time;

        // calculate min, max and average rtt
        {
            let mut min_rtt = f32::MAX;
            let mut max_rtt = 0.0_f32;
            let mut sum_rtt = 0.0_f32;
            let mut count = 0;
            for &rtt in &self.rtt_history_buffer {
                if rtt >= 0.0 {
                    if rtt < min_rtt {
                        min_rtt = rtt;
                    }
                    if rtt > max_rtt {
                        max_rtt = rtt;
                    }
                    sum_rtt += rtt;
                    count += 1;
                }
            }
            // the sample count, not the value of min_rtt, says whether the history is
            // empty. a sentinel compared against a real rtt reports 0 for a link slow
            // enough to reach it

            if count > 0 {
                self.rtt_min = min_rtt;
                self.rtt_max = max_rtt;
                self.rtt_avg = sum_rtt / count as f32;
            } else {
                self.rtt_min = 0.0;
                self.rtt_max = 0.0;
                self.rtt_avg = 0.0;
            }
        }

        // calculate average and max jitter vs. min rtt
        {
            let mut sum = 0.0_f32;
            let mut max = 0.0_f32;
            let mut count = 0;
            for &rtt in &self.rtt_history_buffer {
                if rtt >= 0.0 {
                    let difference = rtt - self.rtt_min;
                    sum += difference;
                    if difference > max {
                        max = difference;
                    }
                    count += 1;
                }
            }
            self.jitter_avg_vs_min_rtt = if count > 0 { sum / count as f32 } else { 0.0 };
            self.jitter_max_vs_min_rtt = max;
        }

        // calculate stddev jitter vs. avg rtt
        {
            let mut sum = 0.0_f32;
            let mut count = 0;
            for &rtt in &self.rtt_history_buffer {
                if rtt >= 0.0 {
                    let deviation = rtt - self.rtt_avg;
                    sum += deviation * deviation;
                    count += 1;
                }
            }
            self.jitter_stddev_vs_avg_rtt = if count > 0 {
                (sum / count as f32).sqrt()
            } else {
                0.0
            };
        }

        // calculate packet loss over the oldest half of the sent packet buffer,
        // where packets have had enough time to be acked
        {
            let base_sequence = self
                .sent_packets
                .sequence()
                .wrapping_sub(self.config.sent_packets_buffer_size as u16);
            let num_samples = self.config.sent_packets_buffer_size / 2;
            let mut num_sent = 0;
            let mut num_dropped = 0;
            for i in 0..num_samples {
                let sequence = base_sequence.wrapping_add(i as u16);
                if let Some(sent_packet_data) = self.sent_packets.find(sequence) {
                    num_sent += 1;
                    if !sent_packet_data.acked {
                        num_dropped += 1;
                    }
                }
            }
            if num_sent > 0 {
                let packet_loss = num_dropped as f32 / num_sent as f32 * 100.0;
                if (self.packet_loss - packet_loss).abs() > 0.00001 {
                    self.packet_loss +=
                        (packet_loss - self.packet_loss) * self.config.packet_loss_smoothing_factor;
                } else {
                    self.packet_loss = packet_loss;
                }
            } else {
                self.packet_loss = 0.0;
            }
        }

        // calculate sent, received and acked bandwidth

        self.sent_bandwidth_kbps = smoothed_bandwidth_kbps(
            &self.sent_packets,
            self.config.sent_packets_buffer_size,
            self.sent_bandwidth_kbps,
            self.config.bandwidth_smoothing_factor,
            |packet| Some((packet.time, packet.packet_bytes)),
        );

        self.received_bandwidth_kbps = smoothed_bandwidth_kbps(
            &self.received_packets,
            self.config.received_packets_buffer_size,
            self.received_bandwidth_kbps,
            self.config.bandwidth_smoothing_factor,
            |packet| Some((packet.time, packet.packet_bytes)),
        );

        self.acked_bandwidth_kbps = smoothed_bandwidth_kbps(
            &self.sent_packets,
            self.config.sent_packets_buffer_size,
            self.acked_bandwidth_kbps,
            self.config.bandwidth_smoothing_factor,
            |packet| packet.acked.then_some((packet.time, packet.packet_bytes)),
        );
    }

    /// Round trip time exponentially smoothed moving average, in milliseconds.
    pub fn rtt(&self) -> f32 {
        self.rtt
    }

    /// Minimum round trip time over the rtt history window, in milliseconds.
    pub fn rtt_min(&self) -> f32 {
        self.rtt_min
    }

    /// Maximum round trip time over the rtt history window, in milliseconds.
    pub fn rtt_max(&self) -> f32 {
        self.rtt_max
    }

    /// Average round trip time over the rtt history window, in milliseconds.
    pub fn rtt_avg(&self) -> f32 {
        self.rtt_avg
    }

    /// Average jitter relative to the minimum rtt, in milliseconds.
    pub fn jitter_avg_vs_min_rtt(&self) -> f32 {
        self.jitter_avg_vs_min_rtt
    }

    /// Maximum jitter relative to the minimum rtt, in milliseconds.
    pub fn jitter_max_vs_min_rtt(&self) -> f32 {
        self.jitter_max_vs_min_rtt
    }

    /// Standard deviation of jitter relative to the average rtt, in milliseconds.
    pub fn jitter_stddev_vs_avg_rtt(&self) -> f32 {
        self.jitter_stddev_vs_avg_rtt
    }

    /// Packet loss as a percentage.
    pub fn packet_loss(&self) -> f32 {
        self.packet_loss
    }

    /// Sent, received and acked bandwidth in kilobits per-second. See [`Bandwidth`] for
    /// what each figure counts.
    pub fn bandwidth(&self) -> Bandwidth {
        Bandwidth {
            sent_kbps: self.sent_bandwidth_kbps,
            received_kbps: self.received_bandwidth_kbps,
            acked_kbps: self.acked_bandwidth_kbps,
        }
    }

    /// The endpoint's counters.
    pub fn counters(&self) -> &Counters {
        &self.counters
    }
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("name", &self.config.name)
            .field("time", &self.time)
            .field("next_packet_sequence", &self.sequence)
            .field("num_acks", &self.acks.len())
            .field("counters", &self.counters)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[allow(clippy::needless_range_loop)]
mod tests {
    use super::*;

    const TEST_ACKS_NUM_ITERATIONS: usize = 256;
    const TEST_MAX_PACKET_BYTES: usize = 4 * 1024;

    fn test_config(name: &str) -> Config {
        Config {
            name: name.to_string(),
            ..Config::default()
        }
    }

    // each of these three pins its expected message to the create-time check it names:
    // a bare should_panic accepts any panic, including one from a layer below

    #[test]
    #[should_panic(expected = "config.fragment_above <= config.max_packet_size")]
    fn endpoint_rejects_fragment_threshold_above_max_packet() {
        Endpoint::new(
            Config {
                max_packet_size: 1000,
                fragment_above: 1001,
                ..test_config("invalid-threshold")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(
        expected = "config.max_fragments > (config.max_packet_size - 1) / config.fragment_size"
    )]
    fn endpoint_rejects_fragment_capacity_below_max_packet() {
        Endpoint::new(
            Config {
                max_packet_size: 1001,
                fragment_above: 1000,
                max_fragments: 4,
                fragment_size: 250,
                ..test_config("invalid-capacity")
            },
            0.0,
        );
    }

    // this one was passing on the assert inside SequenceBuffer::new, and stayed green
    // with the create-time check removed

    #[test]
    #[should_panic(expected = "config.fragment_reassembly_buffer_size > 0")]
    fn endpoint_rejects_zero_fragment_reassembly_buffer() {
        Endpoint::new(
            Config {
                fragment_reassembly_buffer_size: 0,
                ..test_config("invalid-reassembly-buffer")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "config.sent_packets_buffer_size <= 16384")]
    fn endpoint_rejects_sent_packets_buffer_size_above_maximum() {
        Endpoint::new(
            Config {
                sent_packets_buffer_size: 16385,
                ..test_config("oversized-sent-buffer")
            },
            1000.0,
        );
    }

    #[test]
    #[should_panic(expected = "config.sent_packets_buffer_size <= 16384")]
    fn endpoint_rejects_sent_packets_buffer_size_above_half_range() {
        Endpoint::new(
            Config {
                sent_packets_buffer_size: 32768,
                ..test_config("oversized-sent-buffer-half-range")
            },
            1000.0,
        );
    }

    #[test]
    #[should_panic(expected = "config.received_packets_buffer_size <= 16384")]
    fn endpoint_rejects_received_packets_buffer_size_above_maximum() {
        Endpoint::new(
            Config {
                received_packets_buffer_size: 16385,
                ..test_config("oversized-received-buffer")
            },
            1000.0,
        );
    }

    #[test]
    #[should_panic(expected = "config.received_packets_buffer_size <= 16384")]
    fn endpoint_rejects_received_packets_buffer_size_above_half_range() {
        Endpoint::new(
            Config {
                received_packets_buffer_size: 32768,
                ..test_config("oversized-received-buffer-half-range")
            },
            1000.0,
        );
    }

    #[test]
    #[should_panic(expected = "config.fragment_reassembly_buffer_size <= 16384")]
    fn endpoint_rejects_fragment_reassembly_buffer_size_above_maximum() {
        Endpoint::new(
            Config {
                fragment_reassembly_buffer_size: 16385,
                ..test_config("oversized-reassembly-buffer")
            },
            1000.0,
        );
    }

    #[test]
    #[should_panic(expected = "config.fragment_reassembly_buffer_size <= 16384")]
    fn endpoint_rejects_fragment_reassembly_buffer_size_above_half_range() {
        Endpoint::new(
            Config {
                fragment_reassembly_buffer_size: 32768,
                ..test_config("oversized-reassembly-buffer-half-range")
            },
            1000.0,
        );
    }

    #[test]
    fn endpoint_accepts_maximum_packet_buffer_sizes() {
        let config = Config {
            sent_packets_buffer_size: 16384,
            received_packets_buffer_size: 16384,
            fragment_reassembly_buffer_size: 16384,
            ..test_config("maximum-buffers")
        };

        let mut sender = Endpoint::new(config.clone(), 1000.0);
        let mut receiver = Endpoint::new(config, 1000.0);

        let packet = [0u8; 32];
        let mut received = Vec::new();
        sender.send_packet(&packet, |sequence, data| {
            receiver.receive_packet(data, |received_sequence, _| {
                assert_eq!(received_sequence, sequence);
                received.push(received_sequence);
                true
            });
        });

        assert_eq!(received, vec![0]);
        assert_eq!(receiver.counters().num_packets_received, 1);
        assert_eq!(receiver.counters().num_packets_stale, 0);
        assert_eq!(receiver.counters().num_packets_duplicate, 0);
    }

    // C 1.4.3 (259f4c8), reliable.c:624:
    //     if ( (int64_t) config->max_fragments * config->fragment_size > (int64_t) INT_MAX - RELIABLE_MAX_PACKET_HEADER_BYTES )
    // the port allocates exactly that length as the reassembly buffer

    #[test]
    #[should_panic(expected = "max_fragments * fragment_size must fit a u32 packet length")]
    fn endpoint_rejects_fragment_capacity_above_a_packet_length() {
        Endpoint::new(
            Config {
                max_fragments: 256,
                fragment_size: 16 * 1024 * 1024,
                ..test_config("overflowing-fragment-capacity")
            },
            0.0,
        );
    }

    // C 1.4.3 (6055a51), reliable.c:644:
    //     if ( (int64_t) config->packet_header_size + (int64_t) config->max_packet_size > INT_MAX )
    // the port stores that sum in the u32 the bandwidth counters carry, so u32 is the
    // length it has to fit

    #[test]
    #[should_panic(expected = "packet_header_size + max_packet_size must fit a u32 packet length")]
    fn endpoint_rejects_packet_header_size_plus_max_packet_size_above_u32() {
        Endpoint::new(
            Config {
                // the largest packet this fragment geometry carries, and the geometry
                // itself fits a u32 packet length, so only the sum below does not
                packet_header_size: 256,
                max_packet_size: 256 * (16 * 1024 * 1024 - 1),
                max_fragments: 256,
                fragment_size: 16 * 1024 * 1024 - 1,
                ..test_config("overflowing-header-size")
            },
            0.0,
        );
    }

    // the receive path stores the same sum for a packet that arrives carrying both
    // headers, so the port refuses what C's condition alone would still let through

    #[test]
    #[should_panic(
        expected = "packet_header_size plus the largest receivable packet must fit a u32 packet length"
    )]
    fn endpoint_rejects_packet_header_size_plus_largest_received_packet_above_u32() {
        Endpoint::new(
            Config {
                // packet_header_size + max_packet_size fits a u32 and passes the check
                // above; the packet and fragment headers a received packet may add do not
                packet_header_size: 250,
                max_packet_size: 256 * (16 * 1024 * 1024 - 1),
                max_fragments: 256,
                fragment_size: 16 * 1024 * 1024 - 1,
                ..test_config("overflowing-received-length")
            },
            0.0,
        );
    }

    #[test]
    fn endpoint_accepts_fragment_configuration_boundaries() {
        let mut endpoint = Endpoint::new(
            Config {
                max_packet_size: 1000,
                fragment_above: 999,
                max_fragments: 4,
                fragment_size: 250,
                ..test_config("valid-boundary")
            },
            0.0,
        );

        let packet = vec![0u8; 1000];
        let mut transmitted = Vec::new();
        endpoint.send_packet(&packet, |_, data| transmitted.push(data.to_vec()));
        assert_eq!(transmitted.len(), 4);
        assert_eq!(
            endpoint.config().max_fragments * endpoint.config().fragment_size,
            1000
        );
    }

    #[test]
    fn endpoint_accepts_smoothing_factor_boundaries() {
        for smoothing_factor in [0.0, 1.0] {
            Endpoint::new(
                Config {
                    rtt_smoothing_factor: smoothing_factor,
                    packet_loss_smoothing_factor: smoothing_factor,
                    bandwidth_smoothing_factor: smoothing_factor,
                    ..test_config("smoothing-boundary")
                },
                0.0,
            );
        }
    }

    #[test]
    #[should_panic(expected = "rtt_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_rtt_smoothing_factor_below_range() {
        Endpoint::new(
            Config {
                rtt_smoothing_factor: -0.1,
                ..test_config("rtt-smoothing-below-range")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "rtt_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_rtt_smoothing_factor_above_range() {
        Endpoint::new(
            Config {
                rtt_smoothing_factor: 1.1,
                ..test_config("rtt-smoothing-above-range")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "rtt_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_rtt_smoothing_factor_nan() {
        Endpoint::new(
            Config {
                rtt_smoothing_factor: f32::NAN,
                ..test_config("rtt-smoothing-nan")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "packet_loss_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_packet_loss_smoothing_factor_below_range() {
        Endpoint::new(
            Config {
                packet_loss_smoothing_factor: -0.1,
                ..test_config("packet-loss-smoothing-below-range")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "packet_loss_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_packet_loss_smoothing_factor_above_range() {
        Endpoint::new(
            Config {
                packet_loss_smoothing_factor: 1.1,
                ..test_config("packet-loss-smoothing-above-range")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "packet_loss_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_packet_loss_smoothing_factor_nan() {
        Endpoint::new(
            Config {
                packet_loss_smoothing_factor: f32::NAN,
                ..test_config("packet-loss-smoothing-nan")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "bandwidth_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_bandwidth_smoothing_factor_below_range() {
        Endpoint::new(
            Config {
                bandwidth_smoothing_factor: -0.1,
                ..test_config("bandwidth-smoothing-below-range")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "bandwidth_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_bandwidth_smoothing_factor_above_range() {
        Endpoint::new(
            Config {
                bandwidth_smoothing_factor: 1.1,
                ..test_config("bandwidth-smoothing-above-range")
            },
            0.0,
        );
    }

    #[test]
    #[should_panic(expected = "bandwidth_smoothing_factor must be in [0.0, 1.0]")]
    fn endpoint_rejects_bandwidth_smoothing_factor_nan() {
        Endpoint::new(
            Config {
                bandwidth_smoothing_factor: f32::NAN,
                ..test_config("bandwidth-smoothing-nan")
            },
            0.0,
        );
    }

    #[test]
    fn receive_empty_packet_increments_invalid_counter() {
        let mut endpoint = Endpoint::new(test_config("receiver"), 100.0);
        let before = endpoint.counters().num_packets_invalid;
        endpoint.receive_packet(&[], |_, _| true);
        assert_eq!(endpoint.counters().num_packets_invalid, before + 1);
    }

    fn generate_packet_data_with_size(sequence: u16, packet_bytes: usize) -> Vec<u8> {
        assert!(packet_bytes >= 2);
        assert!(packet_bytes <= TEST_MAX_PACKET_BYTES);
        let mut packet_data = vec![0u8; packet_bytes];
        packet_data[0] = (sequence & 0xFF) as u8;
        packet_data[1] = ((sequence >> 8) & 0xFF) as u8;
        for i in 2..packet_bytes {
            packet_data[i] = ((i + sequence as usize) % 256) as u8;
        }
        packet_data
    }

    fn generate_packet_data(sequence: u16) -> Vec<u8> {
        let packet_bytes = (sequence as usize * 1023) % (TEST_MAX_PACKET_BYTES - 2) + 2;
        generate_packet_data_with_size(sequence, packet_bytes)
    }

    fn validate_packet_data(packet_data: &[u8]) {
        assert!(packet_data.len() >= 2);
        assert!(packet_data.len() <= TEST_MAX_PACKET_BYTES);
        let sequence = u16::from_le_bytes([packet_data[0], packet_data[1]]);
        assert_eq!(
            packet_data.len(),
            (sequence as usize * 1023) % (TEST_MAX_PACKET_BYTES - 2) + 2
        );
        for i in 2..packet_data.len() {
            assert_eq!(packet_data[i], ((i + sequence as usize) % 256) as u8);
        }
    }

    #[test]
    fn acks() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let delta_time = 0.01;
        let dummy_packet = [0u8; 8];

        for _ in 0..TEST_ACKS_NUM_ITERATIONS {
            sender.send_packet(&dummy_packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });
            receiver.send_packet(&dummy_packet, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            sender.update(time);
            receiver.update(time);

            time += delta_time;
        }

        let mut sender_acked_packet = [false; TEST_ACKS_NUM_ITERATIONS];
        for &ack in sender.acks() {
            if (ack as usize) < TEST_ACKS_NUM_ITERATIONS {
                sender_acked_packet[ack as usize] = true;
            }
        }
        for i in 0..TEST_ACKS_NUM_ITERATIONS / 2 {
            assert!(sender_acked_packet[i]);
        }

        let mut receiver_acked_packet = [false; TEST_ACKS_NUM_ITERATIONS];
        for &ack in receiver.acks() {
            if (ack as usize) < TEST_ACKS_NUM_ITERATIONS {
                receiver_acked_packet[ack as usize] = true;
            }
        }
        for i in 0..TEST_ACKS_NUM_ITERATIONS / 2 {
            assert!(receiver_acked_packet[i]);
        }
    }

    #[test]
    fn acks_packet_loss() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let delta_time = 0.1;
        let dummy_packet = [0u8; 8];

        for i in 0..TEST_ACKS_NUM_ITERATIONS {
            let drop_packet = (i % 2) != 0;

            sender.send_packet(&dummy_packet, |_, data| {
                if !drop_packet {
                    receiver.receive_packet(data, |_, _| true);
                }
            });
            receiver.send_packet(&dummy_packet, |_, data| {
                if !drop_packet {
                    sender.receive_packet(data, |_, _| true);
                }
            });

            sender.update(time);
            receiver.update(time);

            time += delta_time;
        }

        let mut sender_acked_packet = [false; TEST_ACKS_NUM_ITERATIONS];
        for &ack in sender.acks() {
            if (ack as usize) < TEST_ACKS_NUM_ITERATIONS {
                sender_acked_packet[ack as usize] = true;
            }
        }
        for i in 0..TEST_ACKS_NUM_ITERATIONS / 2 {
            assert_eq!(sender_acked_packet[i], (i + 1) % 2 == 1);
        }

        let mut receiver_acked_packet = [false; TEST_ACKS_NUM_ITERATIONS];
        for &ack in receiver.acks() {
            if (ack as usize) < TEST_ACKS_NUM_ITERATIONS {
                receiver_acked_packet[ack as usize] = true;
            }
        }
        for i in 0..TEST_ACKS_NUM_ITERATIONS / 2 {
            assert_eq!(receiver_acked_packet[i], (i + 1) % 2 == 1);
        }
    }

    #[test]
    fn duplicate_packets() {
        const NUM_ITERATIONS: usize = 16;

        let mut sender = Endpoint::new(test_config("sender"), 100.0);
        let mut receiver = Endpoint::new(test_config("receiver"), 100.0);

        let mut num_processed = 0;
        let dummy_packet = [0u8; 8];

        for _ in 0..NUM_ITERATIONS {
            // deliver each packet to the receiver twice, simulating duplication on the network
            sender.send_packet(&dummy_packet, |_, data| {
                receiver.receive_packet(data, |_, _| {
                    num_processed += 1;
                    true
                });
                receiver.receive_packet(data, |_, _| {
                    num_processed += 1;
                    true
                });
            });
        }

        assert_eq!(num_processed, NUM_ITERATIONS);
        assert_eq!(
            receiver.counters().num_packets_received,
            2 * NUM_ITERATIONS as u64
        );
        assert_eq!(
            receiver.counters().num_packets_duplicate,
            NUM_ITERATIONS as u64
        );

        // duplicate fragments arriving after their packet was delivered must not restart reassembly

        let fragmented_sequence = sender.next_packet_sequence();

        let large_packet = [0u8; 2048];
        sender.send_packet(&large_packet, |_, data| {
            receiver.receive_packet(data, |_, _| {
                num_processed += 1;
                true
            });
            receiver.receive_packet(data, |_, _| {
                num_processed += 1;
                true
            });
        });

        assert_eq!(num_processed, NUM_ITERATIONS + 1);
        assert!(!receiver.fragment_reassembly.exists(fragmented_sequence));
    }

    #[test]
    fn duplicate_packet_detected_across_sequence_wrap() {
        let mut sender = Endpoint::new(test_config("sender"), 1000.0);
        let mut receiver = Endpoint::new(
            Config {
                sent_packets_buffer_size: 255,
                received_packets_buffer_size: 255,
                ..test_config("receiver")
            },
            1000.0,
        );

        let dummy_packet = [0u8; 8];
        let mut num_processed = 0;
        let mut max_sequence_packet = Vec::new();

        // send through the full sequence space, then wrap to zero

        for _ in 0..=u16::MAX {
            sender.send_packet(&dummy_packet, |sequence, data| {
                if sequence == u16::MAX {
                    max_sequence_packet = data.to_vec();
                }
                receiver.receive_packet(data, |_, _| {
                    num_processed += 1;
                    true
                });
            });
        }

        sender.send_packet(&dummy_packet, |_, data| {
            receiver.receive_packet(data, |_, _| {
                num_processed += 1;
                true
            });
        });

        assert_eq!(num_processed, u16::MAX as usize + 2);

        // replaying the last packet after the wrap must not deliver it a second time

        receiver.receive_packet(&max_sequence_packet, |_, _| {
            num_processed += 1;
            true
        });

        assert_eq!(num_processed, u16::MAX as usize + 2);
        assert_eq!(receiver.counters().num_packets_duplicate, 1);
        assert_eq!(receiver.counters().num_packets_stale, 0);

        // the receiver still reports an ack for the last packet before the wrap

        receiver.send_packet(&dummy_packet, |_, data| {
            sender.receive_packet(data, |_, _| true);
        });

        assert!(sender.acks().contains(&u16::MAX));
    }

    #[test]
    fn stale_packets() {
        const NUM_ITERATIONS: usize = 300;

        let mut sender = Endpoint::new(test_config("sender"), 100.0);
        let mut receiver = Endpoint::new(test_config("receiver"), 100.0);

        let mut first_packet: Vec<u8> = Vec::new();
        let mut num_processed = 0;
        let dummy_packet = [0u8; 8];

        // send enough packets that sequence 0 falls out of the receive window (256 entries)

        for _ in 0..NUM_ITERATIONS {
            sender.send_packet(&dummy_packet, |sequence, data| {
                if sequence == 0 && first_packet.is_empty() {
                    first_packet = data.to_vec();
                }
                receiver.receive_packet(data, |_, _| {
                    num_processed += 1;
                    true
                });
            });
        }

        assert_eq!(num_processed, NUM_ITERATIONS);
        assert!(!first_packet.is_empty());

        // replaying the first packet must be rejected as stale, not processed

        receiver.receive_packet(&first_packet, |_, _| {
            num_processed += 1;
            true
        });

        assert_eq!(num_processed, NUM_ITERATIONS);
        assert_eq!(receiver.counters().num_packets_stale, 1);
    }

    // C reliable PR 68 (merge dfd5541c): a fragment must not move the received
    // window before its reassembled packet is accepted. A fragment at a sequence
    // inside the window is held for reassembly only; one outside the window is
    // refused and counted NUM_FRAGMENTS_INVALID before any reassembly entry exists.

    #[test]
    fn unfinished_fragment_does_not_stale_packets() {
        // case A: sequence 512 is inside a cold receiver's window, so a lone last
        // fragment (zero and one payload byte) is accepted for reassembly without
        // moving the window; a genuine sequence 0 from a sender is still delivered

        for fragment in [&[1, 0, 2, 1, 1][..], &[1, 0, 2, 1, 1, 0][..]] {
            let mut receiver = Endpoint::new(test_config("receiver"), 100.0);
            let mut num_processed = 0;

            receiver.receive_packet(fragment, |_, _| {
                num_processed += 1;
                true
            });

            let mut sender = Endpoint::new(test_config("sender"), 100.0);
            sender.send_packet(&[0u8; 8], |_, data| {
                receiver.receive_packet(data, |sequence, _| {
                    assert_eq!(sequence, 0);
                    num_processed += 1;
                    true
                });
            });

            assert_eq!(num_processed, 1);
            assert_eq!(receiver.counters().num_packets_stale, 0);
        }

        // case B: sequence 32512 is outside a cold receiver's window. the lone last
        // fragment is refused and counted before any reassembly entry exists, and a
        // genuine sequence 0 is still delivered

        let mut receiver = Endpoint::new(test_config("receiver"), 100.0);
        let mut num_processed = 0;

        receiver.receive_packet(&[1, 0x00, 0x7F, 1, 1], |_, _| {
            num_processed += 1;
            true
        });

        assert_eq!(num_processed, 0);
        assert_eq!(receiver.counters().num_fragments_invalid, 1);
        assert!(!receiver.fragment_reassembly.exists(32512));

        let mut sender = Endpoint::new(test_config("sender"), 100.0);
        sender.send_packet(&[0u8; 8], |_, data| {
            receiver.receive_packet(data, |sequence, _| {
                assert_eq!(sequence, 0);
                num_processed += 1;
                true
            });
        });

        assert_eq!(num_processed, 1);
        assert_eq!(receiver.counters().num_packets_stale, 0);
    }

    #[test]
    fn ack_buffer_overflow() {
        const NUM_PACKETS: usize = 32;
        const BUFFER_SIZE: usize = 16;

        // undersized ack buffer on the sender, so a single received packet acking 32 sent packets overflows it

        let mut sender = Endpoint::new(
            Config {
                ack_buffer_size: BUFFER_SIZE,
                ..test_config("sender")
            },
            100.0,
        );
        let mut receiver = Endpoint::new(test_config("receiver"), 100.0);

        let dummy_packet = [0u8; 8];

        for _ in 0..NUM_PACKETS {
            sender.send_packet(&dummy_packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });
        }

        // one packet back from the receiver acks all 32, but only 16 fit in the ack buffer. the rest are dropped

        receiver.send_packet(&dummy_packet, |_, data| {
            sender.receive_packet(data, |_, _| true);
        });

        assert_eq!(sender.acks().len(), BUFFER_SIZE);
        assert_eq!(sender.counters().num_packets_acked, BUFFER_SIZE as u64);

        // once the caller clears acks, the dropped acks are reported on the next packet that covers them

        sender.clear_acks();

        receiver.send_packet(&dummy_packet, |_, data| {
            sender.receive_packet(data, |_, _| true);
        });

        assert_eq!(sender.acks().len(), NUM_PACKETS - BUFFER_SIZE);
        assert_eq!(sender.counters().num_packets_acked, NUM_PACKETS as u64);
    }

    #[test]
    fn packets() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(
            Config {
                fragment_above: 500,
                ..test_config("sender")
            },
            time,
        );
        let mut receiver = Endpoint::new(
            Config {
                fragment_above: 500,
                ..test_config("receiver")
            },
            time,
        );

        let delta_time = 0.1;

        for _ in 0..16 {
            for _ in 0..2 {
                let sequence = sender.next_packet_sequence();
                let packet_data = generate_packet_data(sequence);
                sender.send_packet(&packet_data, |_, data| {
                    receiver.receive_packet(data, |_, data| {
                        validate_packet_data(data);
                        true
                    });
                });
            }

            sender.update(time);
            receiver.update(time);

            sender.clear_acks();
            receiver.clear_acks();

            time += delta_time;
        }
    }

    fn generate_packet_data_large() -> Vec<u8> {
        let data_bytes = TEST_MAX_PACKET_BYTES - 2;
        let mut packet_data = vec![0u8; data_bytes + 2];
        packet_data[0] = (data_bytes & 0xFF) as u8;
        packet_data[1] = ((data_bytes >> 8) & 0xFF) as u8;
        for i in 2..data_bytes {
            packet_data[i] = (i % 256) as u8;
        }
        packet_data
    }

    fn validate_packet_data_large(packet_data: &[u8]) {
        assert!(packet_data.len() >= 2);
        assert!(packet_data.len() <= TEST_MAX_PACKET_BYTES);
        let data_bytes = u16::from_le_bytes([packet_data[0], packet_data[1]]) as usize;
        assert_eq!(packet_data.len(), data_bytes + 2);
        for i in 2..data_bytes {
            assert_eq!(packet_data[i], (i % 256) as u8);
        }
    }

    #[test]
    fn large_packets() {
        let time = 100.0;

        let large_config = |name: &str| Config {
            max_packet_size: TEST_MAX_PACKET_BYTES,
            fragment_above: TEST_MAX_PACKET_BYTES,
            ..test_config(name)
        };

        let mut sender = Endpoint::new(large_config("sender"), time);
        let mut receiver = Endpoint::new(large_config("receiver"), time);

        let packet_data = generate_packet_data_large();
        assert_eq!(packet_data.len(), TEST_MAX_PACKET_BYTES);
        sender.send_packet(&packet_data, |_, data| {
            receiver.receive_packet(data, |_, data| {
                validate_packet_data_large(data);
                true
            });
        });

        sender.update(time);
        receiver.update(time);

        sender.clear_acks();
        receiver.clear_acks();

        assert_eq!(receiver.counters().num_packets_too_large_to_receive, 0);
        assert_eq!(receiver.counters().num_packets_received, 1);
    }

    #[test]
    fn sequence_buffer_rollover() {
        let mut sender = Endpoint::new(
            Config {
                fragment_above: 500,
                ..test_config("sender")
            },
            100.0,
        );
        let mut receiver = Endpoint::new(
            Config {
                fragment_above: 500,
                ..test_config("receiver")
            },
            100.0,
        );

        let packet_data = [0u8; TEST_MAX_PACKET_BYTES];

        let mut num_packets_sent: u64 = 0;
        for _ in 0..=32767 {
            let packet_data = [0u8; 16];
            sender.send_packet(&packet_data, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });
            num_packets_sent += 1;
        }

        let mut final_packet_delivered = false;
        sender.send_packet(&packet_data, |_, data| {
            receiver.receive_packet(data, |sequence, data| {
                assert_eq!(sequence, 32768);
                assert_eq!(data, &packet_data[..]);
                final_packet_delivered = true;
                true
            });
        });
        num_packets_sent += 1;

        assert!(final_packet_delivered);
        assert_eq!(receiver.counters().num_packets_received, num_packets_sent);
        assert_eq!(receiver.counters().num_fragments_invalid, 0);
    }

    #[test]
    fn store_fragment_rejects_out_of_bounds_fragment() {
        let mut reassembly_data = FragmentReassemblyData {
            num_fragments_total: 2,
            packet_data: vec![0; MAX_PACKET_HEADER_BYTES],
            ..Default::default()
        };

        assert!(!reassembly_data.store_fragment(0, 0, 0, 1, 1024, &[0; 1024]));
    }

    #[test]
    fn store_fragment_accepts_in_bounds_fragment() {
        let mut reassembly_data = FragmentReassemblyData {
            num_fragments_total: 2,
            packet_data: vec![0; MAX_PACKET_HEADER_BYTES + 2 * 1024],
            ..Default::default()
        };

        assert!(reassembly_data.store_fragment(0, 0, 0, 1, 1024, &[0; 1024]));
    }

    #[test]
    fn rejected_fragment_does_not_count_as_received() {
        let mut receiver = Endpoint::new(test_config("receiver"), 100.0);

        let sequence = 0;
        let fragment_id = 1;
        let num_fragments = 2;
        let reassembly_data = receiver
            .fragment_reassembly
            .insert_advance_first(sequence)
            .expect("reassembly data");
        reassembly_data.num_fragments_total = num_fragments;
        reassembly_data.packet_data = vec![0; MAX_PACKET_HEADER_BYTES];

        let fragment_size = receiver.config().fragment_size;
        let mut packet = vec![0u8; FRAGMENT_HEADER_BYTES + fragment_size];
        packet[0] = 1;
        packet[1..3].copy_from_slice(&sequence.to_le_bytes());
        packet[3] = fragment_id as u8;
        packet[4] = (num_fragments - 1) as u8;

        receiver.receive_packet(&packet, |_, _| true);

        let reassembly_data = receiver
            .fragment_reassembly
            .find(sequence)
            .expect("reassembly data");
        assert_eq!(reassembly_data.num_fragments_received, 0);
        assert!(!reassembly_data.fragment_received[fragment_id]);

        assert_eq!(receiver.counters().num_fragments_received, 0);
        assert_eq!(receiver.counters().num_fragments_invalid, 1);
    }

    #[test]
    fn fragment_cleanup() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(
            Config {
                fragment_reassembly_buffer_size: 4,
                ..test_config("receiver")
            },
            time,
        );

        let delta_time = 0.1;

        let fragment_size = sender.config().fragment_size;
        let packet_sizes = [fragment_size + fragment_size / 2, 10, 10, 10, 10];

        // send more packets than the reassembly buffer holds, so the buffer wraps around.
        // only one transmit per send is allowed through, so the fragmented packet is only
        // partially delivered and its reassembly never completes.

        assert!(packet_sizes.len() > receiver.config().fragment_reassembly_buffer_size);

        for packet_size in packet_sizes {
            let mut allow_packets = 1;

            let sequence = sender.next_packet_sequence();
            let packet_data = generate_packet_data_with_size(sequence, packet_size);
            sender.send_packet(&packet_data, |_, data| {
                if allow_packets > 0 {
                    allow_packets -= 1;
                    receiver.receive_packet(data, |_, _| true);
                }
            });

            sender.update(time);
            receiver.update(time);

            sender.clear_acks();
            receiver.clear_acks();

            time += delta_time;
        }

        // the in-progress reassembly of packet 0 was evicted when the buffer wrapped
        // around, and eviction must have dropped its packet data (the Rust analog of the
        // C test's tracking-allocator leak check)

        assert!(!receiver.fragment_reassembly.exists(0));
        for index in 0..receiver.fragment_reassembly.num_entries() {
            let (entry_sequence, entry) = receiver.fragment_reassembly.raw_entry(index);
            if entry_sequence.is_none() {
                assert!(entry.packet_data.is_empty());
            }
        }
    }

    #[test]
    fn endpoint_reset() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(
            Config {
                fragment_above: 500,
                ..test_config("sender")
            },
            time,
        );
        let mut receiver = Endpoint::new(
            Config {
                fragment_above: 500,
                ..test_config("receiver")
            },
            time,
        );

        let dummy_packet = [0u8; 8];

        // exchange packets both ways so acks and counters accumulate

        for _ in 0..8 {
            sender.send_packet(&dummy_packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });
            receiver.send_packet(&dummy_packet, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            sender.update(time);
            receiver.update(time);

            time += 0.01;
        }

        assert!(!sender.acks().is_empty());
        assert!(sender.counters().num_packets_sent > 0);

        // leave a fragment reassembly in progress on the receiver by delivering only the
        // first fragment of a large packet

        let mut allow_packets = 1;
        let large_packet = [0u8; 1500];
        sender.send_packet(&large_packet, |_, data| {
            if allow_packets > 0 {
                allow_packets -= 1;
                receiver.receive_packet(data, |_, _| true);
            }
        });

        sender.reset();
        receiver.reset();

        assert_eq!(sender.next_packet_sequence(), 0);
        assert_eq!(receiver.next_packet_sequence(), 0);

        assert!(sender.acks().is_empty());

        assert_eq!(*sender.counters(), Counters::default());
        assert_eq!(*receiver.counters(), Counters::default());

        // reset must have dropped the in-progress reassembly data (the Rust analog of
        // the C test's tracking-allocator leak check)

        for index in 0..receiver.fragment_reassembly.num_entries() {
            let (entry_sequence, entry) = receiver.fragment_reassembly.raw_entry(index);
            assert_eq!(entry_sequence, None);
            assert!(entry.packet_data.is_empty());
        }

        // the endpoints must work normally after reset

        for _ in 0..8 {
            sender.send_packet(&dummy_packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });
            receiver.send_packet(&dummy_packet, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            sender.update(time);
            receiver.update(time);

            time += 0.01;
        }

        assert!(!sender.acks().is_empty());
        assert!(receiver.counters().num_packets_received > 0);
    }

    // RL-02: a round trip long enough to reach any fixed sentinel must still be reported

    #[test]
    fn rtt_min_large() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let packet = [0u8; 8];

        sender.send_packet(&packet, |_, data| {
            receiver.receive_packet(data, |_, _| true);
        });

        // ten seconds pass before the acknowledgment comes back, so the one rtt sample
        // is 10,000 ms

        time += 10.0;

        sender.update(time);
        receiver.update(time);

        receiver.send_packet(&packet, |_, data| {
            sender.receive_packet(data, |_, _| true);
        });

        sender.update(time);

        assert_eq!(sender.acks().len(), 1);

        assert_eq!(sender.rtt_min(), 10000.0);
        assert_eq!(sender.rtt_max(), 10000.0);
        assert_eq!(sender.rtt_avg(), 10000.0);
        assert_eq!(sender.jitter_avg_vs_min_rtt(), 0.0);
        assert_eq!(sender.jitter_max_vs_min_rtt(), 0.0);

        // and an endpoint with no samples at all still reports zero

        assert_eq!(receiver.rtt_min(), 0.0);
    }

    // RL-03: reset clears every field a getter can return, the rtt history included

    #[test]
    fn endpoint_reset_clears_stats() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        // enough packets that the bandwidth window, which samples half the sent packets
        // buffer, lands on packets that were actually sent

        for _ in 0..300 {
            let packet = [0u8; 64];

            // the reply comes back a step later, so the acknowledgment carries a real
            // round trip

            sender.send_packet(&packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });

            time += 0.1;
            sender.update(time);
            receiver.update(time);

            receiver.send_packet(&packet, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            time += 0.1;
            sender.update(time);
            receiver.update(time);

            sender.clear_acks();
            receiver.clear_acks();
        }

        assert!(sender.rtt() > 0.0);
        assert!(sender.rtt_min() > 0.0);
        assert!(sender.rtt_max() > 0.0);
        assert!(sender.rtt_avg() > 0.0);

        let bandwidth = sender.bandwidth();
        assert!(bandwidth.sent_kbps > 0.0);
        assert!(bandwidth.received_kbps > 0.0);
        assert!(bandwidth.acked_kbps > 0.0);

        sender.reset();

        assert_eq!(sender.rtt(), 0.0);
        assert_eq!(sender.rtt_min(), 0.0);
        assert_eq!(sender.rtt_max(), 0.0);
        assert_eq!(sender.rtt_avg(), 0.0);
        assert_eq!(sender.jitter_avg_vs_min_rtt(), 0.0);
        assert_eq!(sender.jitter_max_vs_min_rtt(), 0.0);
        assert_eq!(sender.jitter_stddev_vs_avg_rtt(), 0.0);
        assert_eq!(sender.packet_loss(), 0.0);

        let bandwidth = sender.bandwidth();
        assert_eq!(bandwidth.sent_kbps, 0.0);
        assert_eq!(bandwidth.received_kbps, 0.0);
        assert_eq!(bandwidth.acked_kbps, 0.0);

        // the rtt history is part of the state, so recomputing the statistics after a
        // reset must not resurrect the samples that were in it

        time += 0.1;
        sender.update(time);

        assert_eq!(sender.rtt_min(), 0.0);
        assert_eq!(sender.rtt_max(), 0.0);
        assert_eq!(sender.rtt_avg(), 0.0);
        assert_eq!(sender.jitter_avg_vs_min_rtt(), 0.0);
        assert_eq!(sender.jitter_max_vs_min_rtt(), 0.0);
        assert_eq!(sender.jitter_stddev_vs_avg_rtt(), 0.0);
    }

    #[test]
    fn rtt_history_statistics() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let packet = [0u8; 8];

        // one sample per round trip delay, in milliseconds

        let delays_ms: [f64; 4] = [10.0, 20.0, 30.0, 40.0];

        for delay_ms in delays_ms {
            sender.update(time);
            receiver.update(time);

            sender.send_packet(&packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });

            time += delay_ms / 1000.0;

            sender.update(time);
            receiver.update(time);

            receiver.send_packet(&packet, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            sender.update(time);

            sender.clear_acks();
            receiver.clear_acks();
        }

        // deltas from the 10ms minimum are 0, 10, 20 and 30ms, averaging 15ms with a
        // 30ms maximum. against the 25ms mean, the squared deviations are 225, 25, 25
        // and 225, whose mean square root is 11.18ms.

        assert!((sender.rtt_min() - 10.0).abs() < 0.01);
        assert!((sender.rtt_max() - 40.0).abs() < 0.01);
        assert!((sender.rtt_avg() - 25.0).abs() < 0.01);
        assert!((sender.jitter_avg_vs_min_rtt() - 15.0).abs() < 0.01);
        assert!((sender.jitter_max_vs_min_rtt() - 30.0).abs() < 0.01);
        assert!((sender.jitter_stddev_vs_avg_rtt() - 11.180_34).abs() < 0.01);
    }

    #[test]
    fn rtt_samples_are_clamped_to_zero() {
        let mut sender = Endpoint::new(test_config("sender"), 100.0);
        let mut receiver = Endpoint::new(test_config("receiver"), 100.0);

        let packet = [0u8; 8];

        sender.send_packet(&packet, |_, data| {
            receiver.receive_packet(data, |_, _| true);
        });

        // the ack arrives after the caller's clock has stepped backwards

        sender.update(99.0);

        receiver.send_packet(&packet, |_, data| {
            sender.receive_packet(data, |_, _| true);
        });

        assert!(sender.rtt() >= 0.0);
    }

    #[test]
    fn packet_loss_statistic() {
        let mut time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let packet = [0u8; 64];
        let ack_packet = [0u8; 4];

        // drop every second packet, in both directions

        for sequence in 0..400u16 {
            let deliver = sequence % 2 == 0;

            sender.send_packet(&packet, |_, data| {
                if deliver {
                    receiver.receive_packet(data, |_, _| true);
                }
            });

            receiver.send_packet(&ack_packet, |_, data| {
                if deliver {
                    sender.receive_packet(data, |_, _| true);
                }
            });

            time += 0.01;

            sender.update(time);
            receiver.update(time);

            sender.clear_acks();
            receiver.clear_acks();
        }

        // the oldest half of the sent packet window holds an even mix of acked and
        // dropped packets, so the smoothed loss has settled at fifty percent

        assert!((sender.packet_loss() - 50.0).abs() < 0.1);
    }

    #[test]
    fn bandwidth_statistics() {
        let mut config = test_config("sender");
        config.sent_packets_buffer_size = 64;
        config.received_packets_buffer_size = 64;
        config.bandwidth_smoothing_factor = 1.0;

        let mut time = 100.0;

        let mut sender = Endpoint::new(config.clone(), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let payload = [0u8; 100];
        let ack_payload = [0u8; 100];

        // one packet each way every 10ms. the four byte header carries the two byte
        // sequence, a one byte ack offset and no ack bits, since every packet is
        // received.

        let delta_time = 0.01;
        let num_packets = 200usize;

        for _ in 0..num_packets {
            time += delta_time;

            sender.update(time);
            receiver.update(time);

            sender.send_packet(&payload, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });

            receiver.send_packet(&ack_payload, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            sender.update(time);
            receiver.update(time);

            sender.clear_acks();
            receiver.clear_acks();
        }

        // the window is the oldest half of the 64 entry buffers: 32 packets spanning
        // 31 intervals. sent and acked bytes include the configured header overhead;
        // received bytes also include the wire header on the arriving packet.

        let window_packets = 32.0_f64;
        let window_seconds = 31.0 * delta_time;
        let header_bytes = config.packet_header_size as f64;
        let sent_bytes = window_packets * (header_bytes + payload.len() as f64);
        let received_bytes = window_packets * (header_bytes + 4.0 + ack_payload.len() as f64);

        let expected_sent = (sent_bytes * 8.0 / 1000.0 / window_seconds) as f32;
        let expected_received = (received_bytes * 8.0 / 1000.0 / window_seconds) as f32;

        let bandwidth = sender.bandwidth();

        assert!((bandwidth.sent_kbps - expected_sent).abs() < 0.01);
        assert!((bandwidth.received_kbps - expected_received).abs() < 0.01);
        assert!((bandwidth.acked_kbps - expected_sent).abs() < 0.01);
    }

    // C samples bandwidth over the oldest half of the configured buffer size, the same
    // window it samples packet loss over, not over the rounded-up capacity

    #[test]
    fn bandwidth_statistics_non_power_of_two_buffer_size() {
        let mut config = test_config("sender");
        config.sent_packets_buffer_size = 100;
        config.received_packets_buffer_size = 100;
        config.bandwidth_smoothing_factor = 1.0;

        let mut time = 100.0;

        let mut sender = Endpoint::new(config.clone(), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let payload = [0u8; 100];
        let ack_payload = [0u8; 100];

        let delta_time = 0.01;
        let num_packets = 200usize;

        for _ in 0..num_packets {
            time += delta_time;

            sender.update(time);
            receiver.update(time);

            sender.send_packet(&payload, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });

            receiver.send_packet(&ack_payload, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            sender.update(time);
            receiver.update(time);

            sender.clear_acks();
            receiver.clear_acks();
        }

        // the window is the oldest half of the configured 100 entries: 50 packets
        // spanning 49 intervals, although the buffers hold 128

        let window_packets = 50.0_f64;
        let window_seconds = 49.0 * delta_time;
        let header_bytes = config.packet_header_size as f64;
        let sent_bytes = window_packets * (header_bytes + payload.len() as f64);
        let received_bytes = window_packets * (header_bytes + 4.0 + ack_payload.len() as f64);

        let expected_sent = (sent_bytes * 8.0 / 1000.0 / window_seconds) as f32;
        let expected_received = (received_bytes * 8.0 / 1000.0 / window_seconds) as f32;

        let bandwidth = sender.bandwidth();

        assert!((bandwidth.sent_kbps - expected_sent).abs() < 0.01);
        assert!((bandwidth.received_kbps - expected_received).abs() < 0.01);
        assert!((bandwidth.acked_kbps - expected_sent).abs() < 0.01);
    }

    // the sequence number crosses 65535 -> 0

    #[test]
    fn test_sequence_wrap() {
        let time = 100.0;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let num_iterations: usize = 65536 + 64;
        let mut acked = [false; 65536];
        let dummy_packet = [0u8; 8];

        for _ in 0..num_iterations {
            sender.send_packet(&dummy_packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });
            receiver.send_packet(&dummy_packet, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            for &ack in sender.acks() {
                acked[ack as usize] = true;
            }

            sender.clear_acks();
            receiver.clear_acks();
        }

        assert_eq!(sender.next_packet_sequence(), num_iterations as u16);

        // the sequences either side of the wrap were acked like any others

        assert!(acked[65533]);
        assert!(acked[65534]);
        assert!(acked[65535]);
        assert!(acked[0]);
        assert!(acked[1]);
        assert!(acked[2]);

        for i in 0..65536 {
            assert!(acked[i]);
        }

        assert_eq!(
            receiver.counters().num_packets_received,
            num_iterations as u64
        );
    }

    // fragment counts at both ends of the range, and a payload that is an exact
    // multiple of the fragment size

    fn test_fragment_case(
        fragment_size: usize,
        max_fragments: usize,
        packet_bytes: usize,
        expected_fragments: usize,
    ) {
        let mut num_processed = 0;
        let mut processed: Vec<u8> = Vec::new();

        let config = |name: &str| Config {
            fragment_size,
            max_fragments,
            max_packet_size: fragment_size * max_fragments,
            fragment_above: fragment_size,
            ..test_config(name)
        };

        let mut sender = Endpoint::new(config("sender"), 100.0);
        let mut receiver = Endpoint::new(config("receiver"), 100.0);

        let packet: Vec<u8> = (0..packet_bytes).map(|i| ((i * 31) + 7) as u8).collect();

        sender.send_packet(&packet, |_, data| {
            receiver.receive_packet(data, |_, data| {
                num_processed += 1;
                processed = data.to_vec();
                true
            });
        });

        assert_eq!(num_processed, 1);
        assert_eq!(processed.len(), packet_bytes);
        assert_eq!(processed, packet);

        let fragments_sent = sender.counters().num_fragments_sent;
        let fragments_received = receiver.counters().num_fragments_received;

        if expected_fragments == 0 {
            // below the threshold: sent whole, no fragments at all
            assert_eq!(fragments_sent, 0);
            assert_eq!(fragments_received, 0);
        } else {
            assert_eq!(fragments_sent, expected_fragments as u64);
            assert_eq!(fragments_received, expected_fragments as u64);
        }
    }

    #[test]
    fn test_fragment_counts() {
        // an exact multiple of the fragment size, where the last fragment is full rather
        // than a remainder
        test_fragment_case(512, 16, 512 * 4, 4);

        // the largest packet the config allows, again an exact multiple
        test_fragment_case(512, 16, 512 * 16, 16);

        // one fragment: above the threshold by a single byte
        test_fragment_case(512, 16, 513, 2);
        test_fragment_case(64, 256, 65, 2);

        // 256 fragments, the maximum the wire format can express
        test_fragment_case(64, 256, 64 * 256, 256);
        test_fragment_case(64, 256, 64 * 255 + 1, 256);

        // at or below the threshold the packet is not fragmented
        test_fragment_case(512, 16, 512, 0);
        test_fragment_case(512, 16, 1, 0);
    }

    // truncated packets and fragments are rejected rather than acted on

    #[test]
    fn test_truncated_packets() {
        let mut num_processed = 0;
        let mut captured: Vec<Vec<u8>> = Vec::new();

        let config = |name: &str| Config {
            fragment_size: 256,
            max_fragments: 16,
            max_packet_size: 256 * 16,
            fragment_above: 256,
            ..test_config(name)
        };

        let mut sender = Endpoint::new(config("sender"), 100.0);
        let mut receiver = Endpoint::new(config("receiver"), 100.0);

        // an unfragmented packet, captured on the wire

        let packet = [0xABu8; 200];
        sender.send_packet(&packet, |_, data| captured.push(data.to_vec()));
        assert_eq!(captured.len(), 1);

        let whole_bytes = captured[0].len();

        // every truncation of it shorter than the header is rejected, and none is processed

        for truncated_bytes in 1..4 {
            receiver.receive_packet(&captured[0][..truncated_bytes], |_, _| {
                num_processed += 1;
                true
            });
        }

        assert_eq!(receiver.counters().num_packets_invalid, 3);
        assert_eq!(num_processed, 0);

        // the whole packet still arrives

        receiver.receive_packet(&captured[0][..whole_bytes], |_, _| {
            num_processed += 1;
            true
        });
        assert_eq!(num_processed, 1);

        // now a fragmented packet

        captured.clear();

        let large_packet = [0xCDu8; 1024];
        sender.send_packet(&large_packet, |_, data| captured.push(data.to_vec()));
        assert_eq!(captured.len(), 4);

        // a fragment truncated inside its header is rejected

        for truncated_bytes in 1..FRAGMENT_HEADER_BYTES {
            receiver.receive_packet(&captured[1][..truncated_bytes], |_, _| {
                num_processed += 1;
                true
            });
        }

        assert_eq!(receiver.counters().num_fragments_received, 0);
        assert_eq!(
            receiver.counters().num_fragments_invalid,
            (FRAGMENT_HEADER_BYTES - 1) as u64
        );

        // a fragment that is not the last one must carry exactly fragment_size bytes, so
        // a truncated body is rejected too

        let fragment_one_bytes = captured[1].len();
        receiver.receive_packet(&captured[1][..fragment_one_bytes - 1], |_, _| {
            num_processed += 1;
            true
        });
        assert_eq!(receiver.counters().num_fragments_received, 0);
        assert_eq!(
            receiver.counters().num_fragments_invalid,
            FRAGMENT_HEADER_BYTES as u64
        );
        assert_eq!(num_processed, 1);

        // the intact fragments reassemble

        for fragment in &captured {
            receiver.receive_packet(fragment, |_, _| {
                num_processed += 1;
                true
            });
        }

        assert_eq!(receiver.counters().num_fragments_received, 4);
        assert_eq!(num_processed, 2);
    }

    #[test]
    fn test_rtt() {
        let mut time = 100.0;
        let delta_time = 0.01;

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);

        let dummy_packet = [0u8; 8];

        // step time between the send and the reply so each acknowledgment carries a real
        // round trip rather than a zero sample

        for _ in 0..1000 {
            sender.send_packet(&dummy_packet, |_, data| {
                receiver.receive_packet(data, |_, _| true);
            });

            time += delta_time;
            sender.update(time);
            receiver.update(time);

            receiver.send_packet(&dummy_packet, |_, data| {
                sender.receive_packet(data, |_, _| true);
            });

            time += delta_time;
            sender.update(time);
            receiver.update(time);

            sender.clear_acks();
            receiver.clear_acks();
        }

        let rtt = sender.rtt();
        let rtt_min = sender.rtt_min();
        let rtt_max = sender.rtt_max();
        let rtt_avg = sender.rtt_avg();

        assert!(rtt.is_finite() && rtt > 0.0);
        assert!(rtt_min >= 0.0 && rtt_min <= rtt_avg && rtt_avg <= rtt_max);
        assert!(rtt_max < 1000.0); // rtt is in milliseconds
    }

    // captures log records on the current thread only, so tests running in parallel
    // neither see each other's records nor pay for formatting when not capturing

    mod capture {
        use std::cell::RefCell;
        use std::sync::Once;

        thread_local! {
            static RECORDS: RefCell<Option<Vec<(log::Level, String)>>> = const { RefCell::new(None) };
        }

        struct CaptureLogger;

        impl log::Log for CaptureLogger {
            fn enabled(&self, _: &log::Metadata) -> bool {
                RECORDS.with(|r| r.borrow().is_some())
            }

            fn log(&self, record: &log::Record) {
                RECORDS.with(|r| {
                    if let Some(records) = r.borrow_mut().as_mut() {
                        records.push((record.level(), record.args().to_string()));
                    }
                });
            }

            fn flush(&self) {}
        }

        static LOGGER: CaptureLogger = CaptureLogger;
        static INIT: Once = Once::new();

        pub fn records(f: impl FnOnce()) -> Vec<(log::Level, String)> {
            INIT.call_once(|| {
                log::set_logger(&LOGGER).expect("no other logger is installed in tests");
                log::set_max_level(log::LevelFilter::Trace);
            });
            RECORDS.with(|r| *r.borrow_mut() = Some(Vec::new()));
            f();
            RECORDS.with(|r| r.borrow_mut().take().expect("capture records"))
        }
    }

    fn assert_logged_at_debug(records: &[(log::Level, String)], message: &str) {
        assert!(
            records
                .iter()
                .any(|(level, text)| *level == log::Level::Debug && text.contains(message)),
            "expected a debug record containing {message:?}, got {records:?}"
        );
        assert!(
            records.iter().all(|(level, _)| *level != log::Level::Error),
            "expected no error records, got {records:?}"
        );
    }

    fn send_fragments(sender: &mut Endpoint, packet_bytes: usize) -> Vec<Vec<u8>> {
        let packet_data = vec![0x5a; packet_bytes];
        let mut fragments = Vec::new();
        sender.send_packet(&packet_data, |_, data| fragments.push(data.to_vec()));
        fragments
    }

    #[test]
    fn ordinary_receive_events_log_at_debug() {
        let time = 1000.0;

        // payload above max_packet_size, inside the receive gate

        let mut receiver = Endpoint::new(test_config("receiver"), time);
        let mut packet = vec![0u8; MAX_PACKET_HEADER_BYTES];
        let header_bytes = write_packet_header(&mut packet, 0, 0, 0);
        packet.truncate(header_bytes);
        packet.resize(header_bytes + receiver.config.max_packet_size + 1, 0x5a);
        let records = capture::records(|| receiver.receive_packet(&packet, |_, _| true));
        assert_logged_at_debug(&records, "packet too large to receive");
        assert_eq!(receiver.counters().num_packets_too_large_to_receive, 1);

        // packet rejected by the process closure

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);
        let mut packets = Vec::new();
        sender.send_packet(&[1, 2, 3], |_, data| packets.push(data.to_vec()));
        let records = capture::records(|| receiver.receive_packet(&packets[0], |_, _| false));
        assert_logged_at_debug(&records, "process packet failed");

        // fragment of a packet too old for the reassembly buffer

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);
        let reassembly_size = receiver.config.fragment_reassembly_buffer_size;
        let old_fragments = send_fragments(&mut sender, 3000);
        for _ in 1..reassembly_size {
            send_fragments(&mut sender, 3000);
        }
        let new_fragments = send_fragments(&mut sender, 3000);
        receiver.receive_packet(&new_fragments[0], |_, _| true);
        let records = capture::records(|| receiver.receive_packet(&old_fragments[0], |_, _| true));
        assert_logged_at_debug(&records, "could not insert in reassembly buffer");

        // fragment whose count disagrees with the reassembly in progress

        let mut three_fragments = Endpoint::new(test_config("sender-a"), time);
        let mut two_fragments = Endpoint::new(test_config("sender-b"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);
        let fragments_a = send_fragments(&mut three_fragments, 3000);
        let fragments_b = send_fragments(&mut two_fragments, 2000);
        assert_eq!(fragments_a.len(), 3);
        assert_eq!(fragments_b.len(), 2);
        receiver.receive_packet(&fragments_a[0], |_, _| true);
        let records = capture::records(|| receiver.receive_packet(&fragments_b[1], |_, _| true));
        assert_logged_at_debug(&records, "fragment count mismatch");

        // fragment received twice

        let mut sender = Endpoint::new(test_config("sender"), time);
        let mut receiver = Endpoint::new(test_config("receiver"), time);
        let fragments = send_fragments(&mut sender, 3000);
        receiver.receive_packet(&fragments[0], |_, _| true);
        let records = capture::records(|| receiver.receive_packet(&fragments[0], |_, _| true));
        assert_logged_at_debug(&records, "fragment already received");
    }
}
