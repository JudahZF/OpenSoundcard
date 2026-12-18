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

pub fn parse(packet: &[u8]) -> Result<RtpPacket<'_>, RtpError> {
    if packet.len() < FIXED_HEADER_LEN {
        return Err(RtpError::TooShort(packet.len()));
    }

    let version = packet[0] >> 6;
    if version != RTP_VERSION {
        return Err(RtpError::UnsupportedVersion(version));
    }

    let padding = packet[0] & 0x20 != 0;
    let extension = packet[0] & 0x10 != 0;
    let csrc_count = packet[0] & 0x0f;
    let marker = packet[1] & 0x80 != 0;
    let payload_type = packet[1] & 0x7f;
    let sequence_number = u16::from_be_bytes([packet[2], packet[3]]);
    let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);

    let mut header_len = FIXED_HEADER_LEN + csrc_count as usize * 4;
    if header_len > packet.len() {
        return Err(RtpError::CsrcOverflow);
    }

    if extension {
        if header_len + 4 > packet.len() {
            return Err(RtpError::ExtensionOverflow);
        }
        let extension_words =
            u16::from_be_bytes([packet[header_len + 2], packet[header_len + 3]]) as usize;
        header_len = header_len
            .checked_add(4 + extension_words * 4)
            .ok_or(RtpError::ExtensionOverflow)?;
        if header_len > packet.len() {
            return Err(RtpError::ExtensionOverflow);
        }
    }

    let mut payload_end = packet.len();
    if padding {
        let padding_len = *packet.last().ok_or(RtpError::PaddingOverflow)? as usize;
        if padding_len == 0 || padding_len > payload_end.saturating_sub(header_len) {
            return Err(RtpError::PaddingOverflow);
        }
        payload_end -= padding_len;
    }

    Ok(RtpPacket {
        header: RtpHeader {
            marker,
            payload_type,
            sequence_number,
            timestamp,
            ssrc,
            csrc_count,
            extension,
            padding,
            header_len,
        },
        payload: &packet[header_len..payload_end],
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
    if output.len() < FIXED_HEADER_LEN {
        return Err(RtpError::OutputTooSmall);
    }
    output[0] = RTP_VERSION << 6;
    output[1] = (if config.marker { 0x80 } else { 0 }) | (config.payload_type & 0x7f);
    output[2..4].copy_from_slice(&config.sequence_number.to_be_bytes());
    output[4..8].copy_from_slice(&config.timestamp.to_be_bytes());
    output[8..12].copy_from_slice(&config.ssrc.to_be_bytes());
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
    pub fn new(samples_per_packet: u16) -> Self {
        let packet_period =
            Duration::from_secs_f64(samples_per_packet as f64 / crate::AES67_SAMPLE_RATE as f64);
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

    #[test]
    fn wraps_sequence_and_timestamp() {
        assert_eq!(next_sequence(u16::MAX), 0);
        assert_eq!(increment_timestamp(u32::MAX - 1, 48), 46);
    }

    #[test]
    fn jitter_buffer_reorders_deduplicates_and_conceals_to_deadline() {
        let start = Instant::now();
        let mut jitter = JitterBuffer::new(48);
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
