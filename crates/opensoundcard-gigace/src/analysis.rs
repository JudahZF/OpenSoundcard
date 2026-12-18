use std::{cmp::Ordering, collections::BTreeMap, error::Error, fmt, fs, io, path::Path, str};

pub use crate::decoder::GIGAACE_ETHERTYPE as GIGAACE_SLINK_ETHERTYPE;
use crate::decoder::{decode_wire, DecodeError, AUDIO_SLOTS, FRAME_SIZE, FRAME_SIZE_WITH_FCS};

pub const GIGAACE_CARD_ETHERTYPE: u16 = 0x00e1;
pub const BROADCAST_MAC: [u8; 6] = [0xff; 6];
pub const RECORDER_AUDIO_BASE_OFFSET_CANDIDATE: usize = 22;
pub const CANONICAL_AUDIO_BASE_OFFSET: usize = 24;
pub const BYTES_PER_SAMPLE: usize = 3;
pub const DEFAULT_PROBE_CHANNELS: usize = 64;
pub const MIN_LIVE_AUDIO_FRAME_SIZE: usize = FRAME_SIZE;

const COUNTER_OFFSET: usize = 19;
const ETHERNET_HEADER_BYTES: usize = 14;
const PCM24_SCALE: f32 = 8_388_608.0;
const NEAR_ZERO_THRESHOLD: f32 = 16.0 / PCM24_SCALE;
const CLIPPING_THRESHOLD: f32 = 0.999;
const PCAP_LINKTYPE_ETHERNET: u32 = 1;
const PCAP_GLOBAL_HEADER_BYTES: usize = 24;
const PCAP_PACKET_HEADER_BYTES: usize = 16;
const PCAPNG_SECTION_HEADER_BLOCK: [u8; 4] = [0x0a, 0x0d, 0x0d, 0x0a];
const PCAPNG_IDB: u32 = 1;
const PCAPNG_SPB: u32 = 3;
const PCAPNG_EPB: u32 = 6;

#[derive(Clone, Debug, PartialEq)]
pub struct DecodeProbeReport {
    pub frame_count: u64,
    pub audio_frame_count: u64,
    pub audio_peak: f32,
    pub short_gigaace_frame_count: u64,
    pub invalid_gigaace_frame_count: u64,
    pub ethertype_counts: Vec<EtherTypeCount>,
    pub mac_pairs: Vec<MacPairCount>,
    pub frame_lengths: Vec<FrameLengthCount>,
    pub candidates: Vec<DecodeCandidateScore>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EtherTypeCount {
    pub ethertype: u16,
    pub count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MacPairCount {
    pub dst_mac: [u8; 6],
    pub src_mac: [u8; 6],
    pub count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrameLengthCount {
    pub len: usize,
    pub count: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodeCandidateScore {
    pub audio_base_offset: usize,
    pub decode_mode: SampleDecodeMode,
    pub score: f32,
    pub rms: f32,
    pub peak: f32,
    pub dc_offset: f32,
    pub clipping_ratio: f32,
    pub zero_ratio: f32,
    pub counter_continuity: f32,
    pub frame_count: u64,
    pub sample_count: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleDecodeMode {
    BigEndianRaw,
    LittleEndianRaw,
    ByteReverse24,
    NibbleSwap24,
    NibbleThenByteReverse24,
}

impl SampleDecodeMode {
    pub const ALL: [Self; 5] = [
        Self::BigEndianRaw,
        Self::LittleEndianRaw,
        Self::ByteReverse24,
        Self::NibbleSwap24,
        Self::NibbleThenByteReverse24,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::BigEndianRaw => "be-raw",
            Self::LittleEndianRaw => "le-raw",
            Self::ByteReverse24 => "byte-reverse24",
            Self::NibbleSwap24 => "nibble-swap24",
            Self::NibbleThenByteReverse24 => "nibble-byte-reverse24",
        }
    }

    fn sort_key(self) -> usize {
        match self {
            Self::BigEndianRaw => 0,
            Self::LittleEndianRaw => 1,
            Self::ByteReverse24 => 2,
            Self::NibbleSwap24 => 3,
            Self::NibbleThenByteReverse24 => 4,
        }
    }
}

impl fmt::Display for SampleDecodeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LiveAudioRejectReason {
    FrameTooShort { len: usize, min_len: usize },
    NonBroadcastDestination { dst_mac: [u8; 6] },
    UnsupportedEtherType { ethertype: u16 },
}

impl fmt::Display for LiveAudioRejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooShort { len, min_len } => {
                write!(f, "frame is {len} bytes, expected at least {min_len}")
            }
            Self::NonBroadcastDestination { dst_mac } => {
                write!(f, "destination is not broadcast: {}", format_mac(*dst_mac))
            }
            Self::UnsupportedEtherType { ethertype } => {
                write!(f, "EtherType 0x{ethertype:04x} is not GX/SLink 0x04ee")
            }
        }
    }
}

#[derive(Debug)]
pub enum CaptureAnalysisError {
    Io(io::Error),
    MalformedCapture(&'static str),
    UnsupportedPcapLinkType { linktype: u32 },
    UnrecognizedCaptureFormat,
}

impl fmt::Display for CaptureAnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::MalformedCapture(reason) => write!(f, "malformed capture: {reason}"),
            Self::UnsupportedPcapLinkType { linktype } => {
                write!(f, "unsupported pcap linktype {linktype}; expected Ethernet")
            }
            Self::UnrecognizedCaptureFormat => {
                write!(
                    f,
                    "unrecognized capture format; expected pcap, pcapng, or hex dump"
                )
            }
        }
    }
}

impl Error for CaptureAnalysisError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for CaptureAnalysisError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

pub fn analyze_capture_file(
    path: impl AsRef<Path>,
    max_channels: usize,
) -> Result<DecodeProbeReport, CaptureAnalysisError> {
    let bytes = fs::read(path)?;
    let frames = parse_capture_frames(&bytes)?;
    Ok(analyze_ethernet_frames(
        frames.iter().map(Vec::as_slice),
        max_channels,
    ))
}

pub fn parse_capture_frames(data: &[u8]) -> Result<Vec<Vec<u8>>, CaptureAnalysisError> {
    if let Some(frames) = parse_pcap(data)? {
        return Ok(frames);
    }

    if let Some(frames) = parse_pcapng(data)? {
        return Ok(frames);
    }

    if let Some(frames) = parse_hex_dump(data) {
        return Ok(frames);
    }

    Err(CaptureAnalysisError::UnrecognizedCaptureFormat)
}

pub fn analyze_ethernet_frames<I, F>(frames: I, max_channels: usize) -> DecodeProbeReport
where
    I: IntoIterator<Item = F>,
    F: AsRef<[u8]>,
{
    let max_channels = max_channels.clamp(1, AUDIO_SLOTS);
    let mut frame_count = 0;
    let mut audio_frame_count = 0;
    let mut audio_peak = 0.0_f32;
    let mut short_gigaace_frame_count = 0;
    let mut invalid_gigaace_frame_count = 0;
    let mut ethertype_counts = BTreeMap::<u16, u64>::new();
    let mut mac_pairs = BTreeMap::<([u8; 6], [u8; 6]), u64>::new();
    let mut frame_lengths = BTreeMap::<usize, u64>::new();
    let mut candidates = candidate_accumulators(max_channels);

    for frame in frames {
        let frame = frame.as_ref();
        frame_count += 1;
        *frame_lengths.entry(frame.len()).or_default() += 1;

        if frame.len() >= ETHERNET_HEADER_BYTES {
            let dst_mac = read_mac(&frame[..6]);
            let src_mac = read_mac(&frame[6..12]);
            let ethertype = read_u16_be(frame, 12);

            *ethertype_counts.entry(ethertype).or_default() += 1;
            *mac_pairs.entry((dst_mac, src_mac)).or_default() += 1;

            if dst_mac == BROADCAST_MAC && ethertype == GIGAACE_SLINK_ETHERTYPE {
                match decode_wire(frame) {
                    Ok(decoded) => {
                        audio_frame_count += 1;
                        for sample in &decoded.audio[..max_channels] {
                            audio_peak = audio_peak.max(sample.to_f32().abs());
                        }
                        for candidate in &mut candidates {
                            candidate.observe_frame(frame);
                        }
                    }
                    Err(DecodeError::FrameTooShort { .. }) => short_gigaace_frame_count += 1,
                    Err(_) => invalid_gigaace_frame_count += 1,
                }
            }
        }
    }

    let mut candidates: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| candidate.frame_count > 0)
        .map(CandidateAccumulator::finish)
        .collect();
    candidates.sort_by(compare_candidate_scores);

    let mut ethertype_counts: Vec<_> = ethertype_counts
        .into_iter()
        .map(|(ethertype, count)| EtherTypeCount { ethertype, count })
        .collect();
    ethertype_counts.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.ethertype.cmp(&right.ethertype))
    });
    let mut mac_pairs: Vec<_> = mac_pairs
        .into_iter()
        .map(|((dst_mac, src_mac), count)| MacPairCount {
            dst_mac,
            src_mac,
            count,
        })
        .collect();
    mac_pairs.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.dst_mac.cmp(&right.dst_mac))
            .then_with(|| left.src_mac.cmp(&right.src_mac))
    });
    let mut frame_lengths: Vec<_> = frame_lengths
        .into_iter()
        .map(|(len, count)| FrameLengthCount { len, count })
        .collect();
    frame_lengths.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.len.cmp(&right.len))
    });

    DecodeProbeReport {
        frame_count,
        audio_frame_count,
        audio_peak,
        short_gigaace_frame_count,
        invalid_gigaace_frame_count,
        ethertype_counts,
        mac_pairs,
        frame_lengths,
        candidates,
    }
}

pub fn live_audio_reject_reason(frame: &[u8]) -> Option<LiveAudioRejectReason> {
    if frame.len() < MIN_LIVE_AUDIO_FRAME_SIZE {
        return Some(LiveAudioRejectReason::FrameTooShort {
            len: frame.len(),
            min_len: MIN_LIVE_AUDIO_FRAME_SIZE,
        });
    }

    let dst_mac = read_mac(&frame[..6]);
    if dst_mac != BROADCAST_MAC {
        return Some(LiveAudioRejectReason::NonBroadcastDestination { dst_mac });
    }

    let ethertype = read_u16_be(frame, 12);
    if ethertype != GIGAACE_SLINK_ETHERTYPE {
        return Some(LiveAudioRejectReason::UnsupportedEtherType { ethertype });
    }

    None
}

pub fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

fn candidate_accumulators(max_channels: usize) -> Vec<CandidateAccumulator> {
    [
        RECORDER_AUDIO_BASE_OFFSET_CANDIDATE,
        CANONICAL_AUDIO_BASE_OFFSET,
    ]
    .into_iter()
    .flat_map(|audio_base_offset| {
        SampleDecodeMode::ALL.into_iter().map(move |decode_mode| {
            CandidateAccumulator::new(audio_base_offset, decode_mode, max_channels)
        })
    })
    .collect()
}

fn compare_candidate_scores(left: &DecodeCandidateScore, right: &DecodeCandidateScore) -> Ordering {
    right
        .score
        .partial_cmp(&left.score)
        .unwrap_or(Ordering::Equal)
        .then_with(|| canonical_offset_sort_key(left).cmp(&canonical_offset_sort_key(right)))
        .then_with(|| {
            left.decode_mode
                .sort_key()
                .cmp(&right.decode_mode.sort_key())
        })
}

fn canonical_offset_sort_key(candidate: &DecodeCandidateScore) -> usize {
    usize::from(candidate.audio_base_offset != CANONICAL_AUDIO_BASE_OFFSET)
}

struct CandidateAccumulator {
    audio_base_offset: usize,
    decode_mode: SampleDecodeMode,
    max_channels: usize,
    frame_count: u64,
    sample_count: u64,
    zero_count: u64,
    clipping_count: u64,
    sum: f64,
    sum_squares: f64,
    peak: f32,
    previous_counter: Option<u8>,
    counter_transitions: u64,
    continuous_counter_transitions: u64,
}

impl CandidateAccumulator {
    fn new(audio_base_offset: usize, decode_mode: SampleDecodeMode, max_channels: usize) -> Self {
        Self {
            audio_base_offset,
            decode_mode,
            max_channels,
            frame_count: 0,
            sample_count: 0,
            zero_count: 0,
            clipping_count: 0,
            sum: 0.0,
            sum_squares: 0.0,
            peak: 0.0,
            previous_counter: None,
            counter_transitions: 0,
            continuous_counter_transitions: 0,
        }
    }

    fn observe_frame(&mut self, frame: &[u8]) {
        if frame.len() < self.audio_base_offset + BYTES_PER_SAMPLE {
            return;
        }

        self.frame_count += 1;
        self.observe_counter(frame);

        let available_audio = frame.len().saturating_sub(self.audio_base_offset);
        let channel_count = (available_audio / BYTES_PER_SAMPLE).min(self.max_channels);

        for channel in 0..channel_count {
            let offset = self.audio_base_offset + channel * BYTES_PER_SAMPLE;
            let sample =
                decode_pcm24_to_float(&frame[offset..offset + BYTES_PER_SAMPLE], self.decode_mode);
            let abs_sample = sample.abs();

            self.sample_count += 1;
            self.sum += sample as f64;
            self.sum_squares += (sample as f64) * (sample as f64);
            self.peak = self.peak.max(abs_sample);
            if abs_sample <= NEAR_ZERO_THRESHOLD {
                self.zero_count += 1;
            }
            if abs_sample >= CLIPPING_THRESHOLD {
                self.clipping_count += 1;
            }
        }
    }

    fn observe_counter(&mut self, frame: &[u8]) {
        if frame.len() <= COUNTER_OFFSET {
            return;
        }

        let counter = frame[COUNTER_OFFSET] & 0x1f;
        if let Some(previous) = self.previous_counter {
            self.counter_transitions += 1;
            if counter == previous.wrapping_add(1) & 0x1f {
                self.continuous_counter_transitions += 1;
            }
        }
        self.previous_counter = Some(counter);
    }

    fn finish(self) -> DecodeCandidateScore {
        let sample_count = self.sample_count.max(1) as f64;
        let mean = self.sum / sample_count;
        let rms = (self.sum_squares / sample_count).sqrt() as f32;
        let dc_offset = mean as f32;
        let clipping_ratio = self.clipping_count as f32 / sample_count as f32;
        let zero_ratio = self.zero_count as f32 / sample_count as f32;
        let counter_continuity = if self.counter_transitions == 0 {
            1.0
        } else {
            self.continuous_counter_transitions as f32 / self.counter_transitions as f32
        };
        let score = candidate_score(
            self.audio_base_offset,
            self.decode_mode,
            self.sample_count,
            rms,
            self.peak,
            dc_offset,
            clipping_ratio,
            zero_ratio,
            counter_continuity,
        );

        DecodeCandidateScore {
            audio_base_offset: self.audio_base_offset,
            decode_mode: self.decode_mode,
            score,
            rms,
            peak: self.peak,
            dc_offset,
            clipping_ratio,
            zero_ratio,
            counter_continuity,
            frame_count: self.frame_count,
            sample_count: self.sample_count,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn candidate_score(
    audio_base_offset: usize,
    decode_mode: SampleDecodeMode,
    sample_count: u64,
    rms: f32,
    peak: f32,
    dc_offset: f32,
    clipping_ratio: f32,
    zero_ratio: f32,
    counter_continuity: f32,
) -> f32 {
    if sample_count == 0 {
        return 0.0;
    }

    let activity_score = if peak <= NEAR_ZERO_THRESHOLD {
        0.35
    } else if peak < 0.95 {
        1.0
    } else {
        1.0 - ((peak - 0.95) / 0.05).clamp(0.0, 1.0) * 0.8
    };
    let rms_score = if rms <= NEAR_ZERO_THRESHOLD {
        0.45
    } else if rms < 0.45 {
        1.0
    } else {
        1.0 - ((rms - 0.45) / 0.55).clamp(0.0, 1.0) * 0.75
    };
    let dc_score = if rms <= NEAR_ZERO_THRESHOLD {
        0.75
    } else {
        1.0 - (dc_offset.abs() / (rms * 3.0 + 0.000_001)).clamp(0.0, 1.0)
    };
    let clipping_score = 1.0 - (clipping_ratio * 25.0).clamp(0.0, 1.0);
    let zero_score = if zero_ratio <= 0.95 {
        1.0
    } else {
        1.0 - ((zero_ratio - 0.95) / 0.05).clamp(0.0, 1.0) * 0.5
    };
    let canonical_bonus = match (audio_base_offset, decode_mode) {
        (CANONICAL_AUDIO_BASE_OFFSET, SampleDecodeMode::BigEndianRaw) => 0.03,
        (CANONICAL_AUDIO_BASE_OFFSET, _) => 0.01,
        _ => 0.0,
    };

    (activity_score * 0.20
        + rms_score * 0.20
        + dc_score * 0.25
        + clipping_score * 0.20
        + zero_score * 0.10
        + counter_continuity * 0.05
        + canonical_bonus)
        .clamp(0.0, 1.0)
}

fn decode_pcm24_to_float(packed: &[u8], mode: SampleDecodeMode) -> f32 {
    decode_pcm24(packed, mode) as f32 / PCM24_SCALE
}

fn decode_pcm24(packed: &[u8], mode: SampleDecodeMode) -> i32 {
    let raw = match mode {
        SampleDecodeMode::BigEndianRaw => read_be24(packed),
        SampleDecodeMode::LittleEndianRaw => read_le24(packed),
        SampleDecodeMode::ByteReverse24 => byte_reverse24(read_be24(packed)),
        SampleDecodeMode::NibbleSwap24 => nibble_swap24(read_be24(packed)),
        SampleDecodeMode::NibbleThenByteReverse24 => {
            byte_reverse24(nibble_swap24(read_be24(packed)))
        }
    };
    sign_extend24(raw)
}

fn read_be24(packed: &[u8]) -> u32 {
    ((packed[0] as u32) << 16) | ((packed[1] as u32) << 8) | packed[2] as u32
}

fn read_le24(packed: &[u8]) -> u32 {
    ((packed[2] as u32) << 16) | ((packed[1] as u32) << 8) | packed[0] as u32
}

fn byte_reverse24(sample24: u32) -> u32 {
    ((sample24 & 0x0000ff) << 16) | (sample24 & 0x00ff00) | ((sample24 & 0xff0000) >> 16)
}

fn nibble_swap24(sample24: u32) -> u32 {
    ((sample24 & 0xf0f0f0) >> 4) | ((sample24 & 0x0f0f0f) << 4)
}

fn sign_extend24(sample24: u32) -> i32 {
    let sample24 = sample24 & 0x00ff_ffff;
    if sample24 & 0x0080_0000 != 0 {
        (sample24 | 0xff00_0000) as i32
    } else {
        sample24 as i32
    }
}

fn parse_pcap(data: &[u8]) -> Result<Option<Vec<Vec<u8>>>, CaptureAnalysisError> {
    let Some(endian) = pcap_endian(data) else {
        return Ok(None);
    };

    if data.len() < PCAP_GLOBAL_HEADER_BYTES {
        return Err(CaptureAnalysisError::MalformedCapture(
            "pcap global header is incomplete",
        ));
    }

    let linktype = read_u32(data, 20, endian);
    if linktype != PCAP_LINKTYPE_ETHERNET {
        return Err(CaptureAnalysisError::UnsupportedPcapLinkType { linktype });
    }

    let mut frames = Vec::new();
    let mut offset = PCAP_GLOBAL_HEADER_BYTES;
    while offset < data.len() {
        if data.len() - offset < PCAP_PACKET_HEADER_BYTES {
            return Err(CaptureAnalysisError::MalformedCapture(
                "pcap packet header is incomplete",
            ));
        }

        let captured_len = read_u32(data, offset + 8, endian) as usize;
        let packet_start = offset + PCAP_PACKET_HEADER_BYTES;
        let packet_end = packet_start.checked_add(captured_len).ok_or(
            CaptureAnalysisError::MalformedCapture("pcap packet length overflow"),
        )?;
        if packet_end > data.len() {
            return Err(CaptureAnalysisError::MalformedCapture(
                "pcap packet data is incomplete",
            ));
        }

        frames.push(data[packet_start..packet_end].to_vec());
        offset = packet_end;
    }

    Ok(Some(frames))
}

fn pcap_endian(data: &[u8]) -> Option<Endian> {
    match data.get(..4)? {
        [0xd4, 0xc3, 0xb2, 0xa1] | [0x4d, 0x3c, 0xb2, 0xa1] => Some(Endian::Little),
        [0xa1, 0xb2, 0xc3, 0xd4] | [0xa1, 0xb2, 0x3c, 0x4d] => Some(Endian::Big),
        _ => None,
    }
}

fn parse_pcapng(data: &[u8]) -> Result<Option<Vec<Vec<u8>>>, CaptureAnalysisError> {
    if data.get(..4) != Some(&PCAPNG_SECTION_HEADER_BLOCK) {
        return Ok(None);
    }

    let mut frames = Vec::new();
    let mut interfaces = Vec::<u32>::new();
    let mut offset = 0;
    let mut endian = None;

    while offset < data.len() {
        if data.len() - offset < 12 {
            return Err(CaptureAnalysisError::MalformedCapture(
                "pcapng block header is incomplete",
            ));
        }

        let block_is_section = data.get(offset..offset + 4) == Some(&PCAPNG_SECTION_HEADER_BLOCK);
        let block_endian = if block_is_section {
            pcapng_section_endian(data, offset)?
        } else {
            endian.ok_or(CaptureAnalysisError::MalformedCapture(
                "pcapng data block appeared before a section header",
            ))?
        };
        let block_type = read_u32(data, offset, block_endian);
        let block_total_len = read_u32(data, offset + 4, block_endian) as usize;

        if block_total_len < 12 || !block_total_len.is_multiple_of(4) {
            return Err(CaptureAnalysisError::MalformedCapture(
                "pcapng block length is invalid",
            ));
        }
        let block_end =
            offset
                .checked_add(block_total_len)
                .ok_or(CaptureAnalysisError::MalformedCapture(
                    "pcapng block length overflow",
                ))?;
        if block_end > data.len() {
            return Err(CaptureAnalysisError::MalformedCapture(
                "pcapng block is incomplete",
            ));
        }

        let repeated_len = read_u32(data, block_end - 4, block_endian) as usize;
        if repeated_len != block_total_len {
            return Err(CaptureAnalysisError::MalformedCapture(
                "pcapng repeated block length does not match",
            ));
        }

        let body = &data[offset + 8..block_end - 4];
        match block_type {
            0x0a0d0d0a => {
                endian = Some(block_endian);
                interfaces.clear();
            }
            PCAPNG_IDB => {
                if body.len() < 8 {
                    return Err(CaptureAnalysisError::MalformedCapture(
                        "pcapng interface block is incomplete",
                    ));
                }
                interfaces.push(read_u16(body, 0, block_endian) as u32);
            }
            PCAPNG_EPB => {
                parse_pcapng_epb(body, block_endian, &interfaces, &mut frames)?;
            }
            PCAPNG_SPB => {
                parse_pcapng_spb(body, block_endian, &interfaces, &mut frames)?;
            }
            _ => {}
        }

        offset = block_end;
    }

    Ok(Some(frames))
}

fn pcapng_section_endian(data: &[u8], offset: usize) -> Result<Endian, CaptureAnalysisError> {
    match data.get(offset + 8..offset + 12) {
        Some([0x4d, 0x3c, 0x2b, 0x1a]) => Ok(Endian::Little),
        Some([0x1a, 0x2b, 0x3c, 0x4d]) => Ok(Endian::Big),
        _ => Err(CaptureAnalysisError::MalformedCapture(
            "pcapng byte-order magic is missing",
        )),
    }
}

fn parse_pcapng_epb(
    body: &[u8],
    endian: Endian,
    interfaces: &[u32],
    frames: &mut Vec<Vec<u8>>,
) -> Result<(), CaptureAnalysisError> {
    if body.len() < 20 {
        return Err(CaptureAnalysisError::MalformedCapture(
            "pcapng enhanced packet block is incomplete",
        ));
    }

    let interface_id = read_u32(body, 0, endian) as usize;
    if interfaces
        .get(interface_id)
        .is_some_and(|linktype| *linktype != PCAP_LINKTYPE_ETHERNET)
    {
        return Ok(());
    }

    let captured_len = read_u32(body, 12, endian) as usize;
    let packet_start: usize = 20;
    let packet_end =
        packet_start
            .checked_add(captured_len)
            .ok_or(CaptureAnalysisError::MalformedCapture(
                "pcapng packet length overflow",
            ))?;
    if packet_end > body.len() {
        return Err(CaptureAnalysisError::MalformedCapture(
            "pcapng packet data is incomplete",
        ));
    }

    frames.push(body[packet_start..packet_end].to_vec());
    Ok(())
}

fn parse_pcapng_spb(
    body: &[u8],
    endian: Endian,
    interfaces: &[u32],
    frames: &mut Vec<Vec<u8>>,
) -> Result<(), CaptureAnalysisError> {
    if body.len() < 4 {
        return Err(CaptureAnalysisError::MalformedCapture(
            "pcapng simple packet block is incomplete",
        ));
    }
    if interfaces
        .first()
        .is_some_and(|linktype| *linktype != PCAP_LINKTYPE_ETHERNET)
    {
        return Ok(());
    }

    let original_len = read_u32(body, 0, endian) as usize;
    let captured_len = original_len.min(body.len() - 4);
    frames.push(body[4..4 + captured_len].to_vec());
    Ok(())
}

fn parse_hex_dump(data: &[u8]) -> Option<Vec<Vec<u8>>> {
    let text = str::from_utf8(data).ok()?;
    let mut frames = Vec::new();
    let mut current = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_hex_frame(&mut frames, &mut current);
            continue;
        }

        if let Some(bytes) = parse_offset_hex_line(trimmed) {
            current.extend(bytes);
            continue;
        }

        if let Some(bytes) = parse_raw_hex_line(trimmed) {
            // ah-gigaace publishes SQ-5 and Avantis captures as one complete frame per line.
            if current.is_empty() && matches!(bytes.len(), FRAME_SIZE | FRAME_SIZE_WITH_FCS) {
                frames.push(bytes);
                continue;
            }
            current.extend(bytes);
            continue;
        }

        flush_hex_frame(&mut frames, &mut current);
    }

    flush_hex_frame(&mut frames, &mut current);
    (!frames.is_empty()).then_some(frames)
}

fn flush_hex_frame(frames: &mut Vec<Vec<u8>>, current: &mut Vec<u8>) {
    if current.len() >= ETHERNET_HEADER_BYTES {
        frames.push(std::mem::take(current));
    } else {
        current.clear();
    }
}

fn parse_offset_hex_line(line: &str) -> Option<Vec<u8>> {
    let (offset, rest) = line.split_once(':')?;
    let offset = offset.trim().trim_start_matches("0x");
    if offset.is_empty() || offset.len() > 8 || !offset.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    parse_hex_words(rest)
}

fn parse_raw_hex_line(line: &str) -> Option<Vec<u8>> {
    if !line
        .chars()
        .all(|ch| ch.is_ascii_hexdigit() || ch.is_ascii_whitespace())
    {
        return None;
    }
    parse_hex_words(line)
}

fn parse_hex_words(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for token in text.split_whitespace() {
        let token = token.trim_matches(|ch: char| ch == ',' || ch == ';');
        if !token.chars().all(|ch| ch.is_ascii_hexdigit()) || token.len() % 2 != 0 {
            continue;
        }
        for chunk_start in (0..token.len()).step_by(2) {
            let chunk = &token[chunk_start..chunk_start + 2];
            bytes.push(u8::from_str_radix(chunk, 16).ok()?);
        }
    }
    (!bytes.is_empty()).then_some(bytes)
}

fn read_mac(bytes: &[u8]) -> [u8; 6] {
    let mut mac = [0; 6];
    mac.copy_from_slice(bytes);
    mac
}

fn read_u16_be(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u16(bytes: &[u8], offset: usize, endian: Endian) -> u16 {
    let bytes = [bytes[offset], bytes[offset + 1]];
    match endian {
        Endian::Little => u16::from_le_bytes(bytes),
        Endian::Big => u16::from_be_bytes(bytes),
    }
}

fn read_u32(bytes: &[u8], offset: usize, endian: Endian) -> u32 {
    let bytes = [
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ];
    match endian {
        Endian::Little => u32::from_le_bytes(bytes),
        Endian::Big => u32::from_be_bytes(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::decode_frame;

    const SRC_MAC: [u8; 6] = [0x00, 0x04, 0xc4, 0x0b, 0xa5, 0x28];

    #[test]
    fn synthetic_04ee_frame_decodes_at_canonical_offset() {
        let frame = synthetic_frame(
            0x04ee,
            0,
            &[0, 0x010000, -0x010000],
            WireEncoding::BigEndian,
        );

        let decoded = decode_frame(&frame, 3).expect("synthetic frame should decode");

        assert_eq!(decoded.ethertype, 0x04ee);
        assert_eq!(decoded.channel_count, 3);
        assert_eq!(decoded.pcm[1], 65_536.0 / PCM24_SCALE);
        assert_eq!(decoded.pcm[2], -65_536.0 / PCM24_SCALE);
    }

    #[test]
    fn analyzer_counts_ethertypes_mac_pairs_and_lengths() {
        let gx = synthetic_frame(0x04ee, 0, &[0], WireEncoding::BigEndian);
        let card = synthetic_frame(0x00e1, 1, &[0], WireEncoding::BigEndian);

        let report = analyze_ethernet_frames([gx.as_slice(), card.as_slice()], 64);

        assert_eq!(report.frame_count, 2);
        assert_eq!(
            report
                .ethertype_counts
                .iter()
                .find(|count| count.ethertype == 0x04ee)
                .map(|count| count.count),
            Some(1)
        );
        assert_eq!(
            report
                .ethertype_counts
                .iter()
                .find(|count| count.ethertype == 0x00e1)
                .map(|count| count.count),
            Some(1)
        );
        assert_eq!(report.mac_pairs[0].dst_mac, BROADCAST_MAC);
        assert_eq!(report.frame_lengths.len(), 1);
    }

    #[test]
    fn canonical_offset_ranks_above_recorder_offset_for_aligned_frame() {
        let samples: Vec<i32> = (0_i32..64).map(|channel| (channel - 32) * 32_768).collect();
        let mut frame = synthetic_frame(0x04ee, 0, &samples, WireEncoding::BigEndian);
        frame[22] = 0x7f;
        frame[23] = 0x7f;

        let report = analyze_ethernet_frames([frame.as_slice()], 64);
        let canonical = score_for(
            &report,
            CANONICAL_AUDIO_BASE_OFFSET,
            SampleDecodeMode::BigEndianRaw,
        );
        let recorder = score_for(
            &report,
            RECORDER_AUDIO_BASE_OFFSET_CANDIDATE,
            SampleDecodeMode::BigEndianRaw,
        );

        assert_eq!(
            report.candidates[0].audio_base_offset,
            CANONICAL_AUDIO_BASE_OFFSET
        );
        assert_eq!(
            report.candidates[0].decode_mode,
            SampleDecodeMode::BigEndianRaw
        );
        assert!(canonical.score > recorder.score);
    }

    #[test]
    fn probe_detects_nibble_byte_reversed_payload_without_changing_decoder() {
        let samples: Vec<i32> = (0_i32..64).map(|channel| (channel - 32) * 16_384).collect();
        let frame = synthetic_frame(0x04ee, 0, &samples, WireEncoding::NibbleThenByteReverse);

        let report = analyze_ethernet_frames([frame.as_slice()], 64);
        let best = &report.candidates[0];
        let decoded = decode_frame(&frame, 64).expect("canonical decoder still sees a frame");

        assert_eq!(best.audio_base_offset, CANONICAL_AUDIO_BASE_OFFSET);
        assert_eq!(best.decode_mode, SampleDecodeMode::NibbleThenByteReverse24);
        assert!((decoded.pcm[1] - samples[1] as f32 / PCM24_SCALE).abs() > 0.01);
    }

    #[test]
    fn live_filter_rejects_non_gx_ethertype_but_analyzer_counts_it() {
        let frame = synthetic_frame(0x00e1, 0, &[0], WireEncoding::BigEndian);
        let report = analyze_ethernet_frames([frame.as_slice()], 64);

        assert_eq!(
            live_audio_reject_reason(&frame),
            Some(LiveAudioRejectReason::UnsupportedEtherType { ethertype: 0x00e1 })
        );
        assert_eq!(
            report
                .ethertype_counts
                .iter()
                .find(|count| count.ethertype == 0x00e1)
                .map(|count| count.count),
            Some(1)
        );
        assert!(report
            .candidates
            .iter()
            .all(|candidate| candidate.sample_count == 0));
    }

    #[test]
    fn analyzer_separates_short_and_invalid_frames_and_excludes_the_tail() {
        let mut frame = synthetic_frame(0x04ee, 0, &[0], WireEncoding::BigEndian);
        frame[CANONICAL_AUDIO_BASE_OFFSET + AUDIO_SLOTS * BYTES_PER_SAMPLE..].fill(0xff);
        let mut invalid = frame.clone();
        invalid[19] = 32;
        let report = analyze_ethernet_frames([&frame[..64], &invalid, &frame], usize::MAX);

        assert_eq!(report.frame_count, 3);
        assert_eq!(report.audio_frame_count, 1);
        assert_eq!(report.audio_peak, 0.0);
        assert_eq!(report.short_gigaace_frame_count, 1);
        assert_eq!(report.invalid_gigaace_frame_count, 1);
        let canonical = score_for(
            &report,
            CANONICAL_AUDIO_BASE_OFFSET,
            SampleDecodeMode::BigEndianRaw,
        );
        assert_eq!(canonical.sample_count, AUDIO_SLOTS as u64);
        assert_eq!(canonical.peak, 0.0);
    }

    #[test]
    fn parser_preserves_one_frame_per_line_in_upstream_hex_vectors() {
        let line = "00".repeat(FRAME_SIZE);
        let parsed = parse_capture_frames(format!("{line}\n{line}\n").as_bytes()).unwrap();
        assert_eq!(parsed, vec![vec![0; FRAME_SIZE]; 2]);
    }

    #[test]
    fn parser_reads_classic_pcap_ethernet_packets() {
        let frame = synthetic_frame(0x04ee, 0, &[0], WireEncoding::BigEndian);
        let capture = synthetic_pcap(&frame);

        let parsed = parse_capture_frames(&capture).expect("synthetic pcap should parse");

        assert_eq!(parsed, vec![frame]);
    }

    #[test]
    fn parser_reads_tcpdump_hex_packets() {
        let text = "\
12:00:00.000000
0x0000:  ffff ffff ffff 0004 c40b a528 04ee 0000
0x0010:  0000 0000 0002 0001 0002 0003
";

        let parsed = parse_capture_frames(text.as_bytes()).expect("hex dump should parse");

        assert_eq!(parsed.len(), 1);
        assert_eq!(&parsed[0][..6], &BROADCAST_MAC);
        assert_eq!(read_u16_be(&parsed[0], 12), 0x04ee);
    }

    fn score_for(
        report: &DecodeProbeReport,
        offset: usize,
        mode: SampleDecodeMode,
    ) -> &DecodeCandidateScore {
        report
            .candidates
            .iter()
            .find(|candidate| {
                candidate.audio_base_offset == offset && candidate.decode_mode == mode
            })
            .expect("candidate should exist")
    }

    #[derive(Clone, Copy)]
    enum WireEncoding {
        BigEndian,
        NibbleThenByteReverse,
    }

    fn synthetic_frame(
        ethertype: u16,
        counter: u8,
        samples: &[i32],
        encoding: WireEncoding,
    ) -> Vec<u8> {
        let mut frame = vec![0; FRAME_SIZE];
        frame[..6].copy_from_slice(&BROADCAST_MAC);
        frame[6..12].copy_from_slice(&SRC_MAC);
        frame[12..14].copy_from_slice(&ethertype.to_be_bytes());
        frame[19] = counter;
        frame[20] = 0x02;

        for (channel, sample) in samples.iter().enumerate() {
            let offset = CANONICAL_AUDIO_BASE_OFFSET + channel * BYTES_PER_SAMPLE;
            frame[offset..offset + BYTES_PER_SAMPLE]
                .copy_from_slice(&encode_pcm24(*sample, encoding));
        }

        frame
    }

    fn encode_pcm24(sample: i32, encoding: WireEncoding) -> [u8; 3] {
        let mut raw = sample as u32 & 0x00ff_ffff;
        if matches!(encoding, WireEncoding::NibbleThenByteReverse) {
            raw = nibble_swap24(byte_reverse24(raw));
        }
        [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
    }

    fn synthetic_pcap(frame: &[u8]) -> Vec<u8> {
        let mut capture = Vec::new();
        capture.extend_from_slice(&[0xd4, 0xc3, 0xb2, 0xa1]);
        capture.extend_from_slice(&2_u16.to_le_bytes());
        capture.extend_from_slice(&4_u16.to_le_bytes());
        capture.extend_from_slice(&0_i32.to_le_bytes());
        capture.extend_from_slice(&0_u32.to_le_bytes());
        capture.extend_from_slice(&65_535_u32.to_le_bytes());
        capture.extend_from_slice(&PCAP_LINKTYPE_ETHERNET.to_le_bytes());
        capture.extend_from_slice(&0_u32.to_le_bytes());
        capture.extend_from_slice(&0_u32.to_le_bytes());
        capture.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        capture.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        capture.extend_from_slice(frame);
        capture
    }
}
