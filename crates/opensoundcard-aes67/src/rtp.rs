use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const RTP_VERSION: u8 = 2;
pub const FIXED_HEADER_LEN: usize = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtpHeader {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub csrc_count: u8,
    pub extension: bool,
    pub padding: bool,
    pub header_len: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtpPacket<'a> {
    pub header: RtpHeader,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtpBuildConfig {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum RtpError {
    #[error("RTP packet too short ({0} bytes)")]
    TooShort(usize),
    #[error("unsupported RTP version {0}")]
    UnsupportedVersion(u8),
    #[error("RTP CSRC list exceeds packet length")]
    CsrcOverflow,
    #[error("RTP extension exceeds packet length")]
    ExtensionOverflow,
    #[error("RTP padding exceeds packet length")]
    PaddingOverflow,
    #[error("output buffer too small")]
    OutputTooSmall,
}

/// Parses an RTP datagram. The fixed header, CSRC, extension and padding
/// rules come from `quanta_aes67::rtp` (RFC 3550 section 5.1); this
/// function keeps the OpenSoundcard error variants and header metadata.
pub fn parse(packet: &[u8]) -> Result<RtpPacket<'_>, RtpError> {
    let (header, payload) = quanta_aes67::rtp::RtpHeader::parse(packet).map_err(|error| {
        use quanta_aes67::rtp::RtpError as Upstream;
        match error {
            Upstream::Truncated if packet.len() < FIXED_HEADER_LEN => {
                RtpError::TooShort(packet.len())
            }
            Upstream::Truncated
                if FIXED_HEADER_LEN + usize::from(packet[0] & 0x0f) * 4 > packet.len() =>
            {
                RtpError::CsrcOverflow
            }
            Upstream::Truncated => RtpError::ExtensionOverflow,
            Upstream::Version(version) => RtpError::UnsupportedVersion(version),
            Upstream::Padding => RtpError::PaddingOverflow,
        }
    })?;
    // The payload is a subslice of `packet`, so its offset is the header length.
    let header_len = payload.as_ptr() as usize - packet.as_ptr() as usize;

    Ok(RtpPacket {
        header: RtpHeader {
            marker: header.marker,
            payload_type: header.payload_type,
            sequence_number: header.sequence,
            timestamp: header.timestamp,
            ssrc: header.ssrc,
            csrc_count: packet[0] & 0x0f,
            extension: packet[0] & 0x10 != 0,
            padding: packet[0] & 0x20 != 0,
            header_len,
        },
        payload,
    })
}

pub fn build(config: RtpBuildConfig, payload: &[u8], output: &mut [u8]) -> Result<usize, RtpError> {
    let needed = FIXED_HEADER_LEN + payload.len();
    if output.len() < needed {
        return Err(RtpError::OutputTooSmall);
    }

    build_header(config, output)?;
    output[FIXED_HEADER_LEN..needed].copy_from_slice(payload);
    Ok(needed)
}

pub fn build_header(config: RtpBuildConfig, output: &mut [u8]) -> Result<(), RtpError> {
    let output = output
        .first_chunk_mut::<FIXED_HEADER_LEN>()
        .ok_or(RtpError::OutputTooSmall)?;
    quanta_aes67::rtp::RtpHeader {
        marker: config.marker,
        payload_type: config.payload_type,
        sequence: config.sequence_number,
        timestamp: config.timestamp,
        ssrc: config.ssrc,
    }
    .write(output);
    Ok(())
}

pub fn next_sequence(sequence: u16) -> u16 {
    sequence.wrapping_add(1)
}

pub fn increment_timestamp(timestamp: u32, samples_per_packet: u16) -> u32 {
    timestamp.wrapping_add(samples_per_packet as u32)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JitterStats {
    pub late_packets: u64,
    pub duplicate_packets: u64,
    pub reordered_packets: u64,
    pub concealed_frames: u64,
    pub discontinuities: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JitterOutput<T> {
    Packet {
        extended_sequence: u64,
        timestamp: u32,
        payload: T,
    },
    Conceal {
        extended_sequence: u64,
        timestamp: u32,
        frame_count: u16,
    },
}

/// A bounded-time RTP reorder buffer. Call `pop_ready` from the audio bridge
/// using a monotonic `Instant`; missing packets become silence at their
/// scheduled deadline instead of stalling the stream.
pub struct JitterBuffer<T> {
    delay: Duration,
    packet_period: Duration,
    samples_per_packet: u16,
    ssrc: Option<u32>,
    pending: BTreeMap<u64, (u32, T)>,
    expected: Option<u64>,
    highest: Option<u64>,
    next_timestamp: u32,
    next_deadline: Option<Instant>,
    stats: JitterStats,
}

impl<T> JitterBuffer<T> {
    pub fn new(samples_per_packet: u16, sample_rate: crate::SampleRate) -> Self {
        let packet_period =
            Duration::from_secs_f64(samples_per_packet as f64 / sample_rate.hz() as f64);
        Self {
            delay: Duration::from_millis(4),
            packet_period,
            samples_per_packet,
            ssrc: None,
            pending: BTreeMap::new(),
            expected: None,
            highest: None,
            next_timestamp: 0,
            next_deadline: None,
            stats: JitterStats::default(),
        }
    }

    pub fn push(&mut self, ssrc: u32, sequence: u16, timestamp: u32, payload: T, now: Instant) {
        if self.ssrc != Some(ssrc) {
            if self.ssrc.is_some() {
                self.stats.discontinuities += 1;
            }
            self.reset(ssrc, sequence, timestamp, now);
        }

        let extended = extend_sequence(self.highest, sequence);
        if let Some(expected) = self.expected {
            if extended < expected {
                self.stats.late_packets += 1;
                return;
            }
            if extended.saturating_sub(expected) > 4096 {
                self.stats.discontinuities += 1;
                self.reset(ssrc, sequence, timestamp, now);
            }
        }
        let extended = extend_sequence(self.highest, sequence);
        if self.pending.contains_key(&extended) {
            self.stats.duplicate_packets += 1;
            return;
        }
        if self.highest.is_some_and(|highest| extended < highest) {
            self.stats.reordered_packets += 1;
        }
        self.highest = Some(
            self.highest
                .map_or(extended, |highest| highest.max(extended)),
        );
        self.pending.insert(extended, (timestamp, payload));
    }

    pub fn pop_ready(&mut self, now: Instant) -> Option<JitterOutput<T>> {
        let deadline = self.next_deadline?;
        if now < deadline {
            return None;
        }
        let sequence = self.expected?;
        let timestamp = self.next_timestamp;
        let output = if let Some((packet_timestamp, payload)) = self.pending.remove(&sequence) {
            self.next_timestamp = packet_timestamp.wrapping_add(self.samples_per_packet as u32);
            JitterOutput::Packet {
                extended_sequence: sequence,
                timestamp: packet_timestamp,
                payload,
            }
        } else {
            self.next_timestamp = timestamp.wrapping_add(self.samples_per_packet as u32);
            self.stats.concealed_frames += self.samples_per_packet as u64;
            JitterOutput::Conceal {
                extended_sequence: sequence,
                timestamp,
                frame_count: self.samples_per_packet,
            }
        };
        self.expected = Some(sequence + 1);
        self.next_deadline = Some(deadline + self.packet_period);
        Some(output)
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    fn reset(&mut self, ssrc: u32, sequence: u16, timestamp: u32, now: Instant) {
        self.ssrc = Some(ssrc);
        self.pending.clear();
        let extended = sequence as u64;
        self.expected = Some(extended);
        self.highest = None;
        self.next_timestamp = timestamp;
        self.next_deadline = Some(now + self.delay);
    }
}

fn extend_sequence(highest: Option<u64>, sequence: u16) -> u64 {
    let Some(highest) = highest else {
        return sequence as u64;
    };
    let cycle = highest & !0xffff;
    let candidate = cycle | sequence as u64;
    if candidate + 0x8000 < highest {
        candidate + 0x1_0000
    } else if candidate > highest + 0x8000 {
        candidate.saturating_sub(0x1_0000)
    } else {
        candidate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_builds_v2_header() {
        let payload = [1, 2, 3, 4];
        let mut bytes = [0; 16];
        let len = build(
            RtpBuildConfig {
                marker: true,
                payload_type: 97,
                sequence_number: 0x1234,
                timestamp: 0x0102_0304,
                ssrc: 0xaabb_ccdd,
            },
            &payload,
            &mut bytes,
        )
        .unwrap();

        let packet = parse(&bytes[..len]).unwrap();
        assert!(packet.header.marker);
        assert_eq!(packet.header.payload_type, 97);
        assert_eq!(packet.header.sequence_number, 0x1234);
        assert_eq!(packet.header.timestamp, 0x0102_0304);
        assert_eq!(packet.header.ssrc, 0xaabb_ccdd);
        assert_eq!(packet.payload, payload);
    }

    #[test]
    fn skips_csrc_and_extension() {
        let bytes = [
            0x91, 97, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 1, 2, 3, 4, 0xbe, 0xde, 0, 1, 9, 8, 7, 6, 5, 4,
        ];
        let packet = parse(&bytes).unwrap();
        assert_eq!(packet.header.csrc_count, 1);
        assert!(packet.header.extension);
        assert_eq!(packet.header.header_len, 24);
        assert_eq!(packet.payload, [5, 4]);
    }

    /// Core maps these variants to FFI results, so the upstream parser's
    /// errors must keep landing on the same ones.
    #[test]
    fn keeps_error_variants() {
        let fixed = [0x80, 97, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
        assert_eq!(parse(&fixed[..11]), Err(RtpError::TooShort(11)));
        let mut version = fixed;
        version[0] = 0x40;
        assert_eq!(parse(&version), Err(RtpError::UnsupportedVersion(1)));
        let mut csrc = fixed;
        csrc[0] |= 0x01;
        assert_eq!(parse(&csrc), Err(RtpError::CsrcOverflow));
        let mut extension = fixed.to_vec();
        extension[0] |= 0x10;
        extension.extend_from_slice(&[0xbe, 0xde, 0, 2, 0, 0, 0, 0]);
        assert_eq!(parse(&extension), Err(RtpError::ExtensionOverflow));
        let mut padding = fixed.to_vec();
        padding[0] |= 0x20;
        padding.extend_from_slice(&[1, 3]);
        assert_eq!(parse(&padding), Err(RtpError::PaddingOverflow));
        padding[13] = 2;
        assert_eq!(parse(&padding).unwrap().payload, []);
        let mut output = [0; 11];
        assert_eq!(
            build_header(
                RtpBuildConfig {
                    marker: false,
                    payload_type: 97,
                    sequence_number: 0,
                    timestamp: 0,
                    ssrc: 0,
                },
                &mut output,
            ),
            Err(RtpError::OutputTooSmall)
        );
    }

    #[test]
    fn wraps_sequence_and_timestamp() {
        assert_eq!(next_sequence(u16::MAX), 0);
        assert_eq!(increment_timestamp(u32::MAX - 1, 48), 46);
    }

    #[test]
    fn jitter_buffer_reorders_deduplicates_and_conceals_to_deadline() {
        let start = Instant::now();
        let mut jitter = JitterBuffer::new(48, crate::SampleRate::Hz48000);
        jitter.push(7, 10, 1000, "ten", start);
        jitter.push(7, 12, 1096, "twelve", start);
        jitter.push(7, 12, 1096, "duplicate", start);
        jitter.push(7, 11, 1048, "eleven", start);
        assert_eq!(jitter.stats().duplicate_packets, 1);
        assert_eq!(jitter.stats().reordered_packets, 1);
        assert!(jitter.pop_ready(start + Duration::from_millis(3)).is_none());
        assert!(matches!(
            jitter.pop_ready(start + Duration::from_millis(4)),
            Some(JitterOutput::Packet { payload: "ten", .. })
        ));
        assert!(matches!(
            jitter.pop_ready(start + Duration::from_millis(5)),
            Some(JitterOutput::Packet {
                payload: "eleven",
                ..
            })
        ));
        assert!(matches!(
            jitter.pop_ready(start + Duration::from_millis(6)),
            Some(JitterOutput::Packet {
                payload: "twelve",
                ..
            })
        ));
        assert!(matches!(
            jitter.pop_ready(start + Duration::from_millis(7)),
            Some(JitterOutput::Conceal {
                frame_count: 48,
                ..
            })
        ));
        assert_eq!(jitter.stats().concealed_frames, 48);
    }

    #[test]
    fn extends_sequence_across_wrap() {
        assert_eq!(extend_sequence(Some(0xffff), 0), 0x1_0000);
        assert_eq!(extend_sequence(Some(0x1_0000), 0xffff), 0xffff);
    }
}
