//! One CoreAudio block can span several RTP streams. All streams in a
//! block share one media clock. Their packet sequence numbers are independent.
use opensoundcard_aes67::control::{
    decode_packet, encode_packet, Control, ControlConfig, ControlError, PacketInfo, StreamConfig,
};
use opensoundcard_aes67::{control::MAX_LANES, MAX_CHANNELS};

const DELAY_NS: u64 = 4_000_000;
const SLOTS: usize = 64; // 8 ms at 125 us per packet
pub const OSC_AES67_MAX_PACKET_FRAMES: usize = 96;

#[derive(Default, Clone, Copy)]
#[repr(C)]
pub struct OscAes67PlayoutStats {
    pub late_packets: u64,
    pub duplicate_packets: u64,
    pub reordered_packets: u64,
    pub concealed_frames: u64,
    pub decoded_frames: u64,
}

pub struct Session {
    pub control: Control,
    tx: Vec<StreamConfig>,
    refresh_in: usize,
    scratch: Vec<f32>,
    rx: Playout,
}

impl Session {
    pub fn new(config: ControlConfig) -> Option<Self> {
        let channels = usize::from(config.channel_count);
        let width = usize::from(config.tx_stream.channel_count);
        if width == 0 || !channels.is_multiple_of(width) || !matches!(channels / width, 1 | 2 | 4) {
            return None;
        }
        let control = Control::new(config);
        let tx = control.tx_streams();
        if tx.len() != channels / width {
            return None;
        }
        Some(Self {
            control,
            tx,
            refresh_in: 0,
            scratch: vec![0.0; OSC_AES67_MAX_PACKET_FRAMES * usize::from(MAX_CHANNELS)],
            rx: Playout::new(channels, channels / width),
        })
    }

    /// Returns the size of each contiguous Ethernet frame in the output.
    pub fn encode(&mut self, input: &[f32], out: &mut [u8]) -> Result<usize, ControlError> {
        let frames = usize::from(self.tx[0].samples_per_packet);
        let width = usize::from(self.tx[0].channel_count);
        if frames > OSC_AES67_MAX_PACKET_FRAMES || input.len() != frames * self.rx.channels {
            return Err(ControlError::Unsupported);
        }
        // Discovery can move a conflicting group. Keep sequence and time continuous.
        if self.refresh_in == 0 {
            for (active, route) in self.tx.iter_mut().zip(self.control.tx_streams()) {
                active.dst_ip = route.dst_ip;
                active.dst_port = route.dst_port;
            }
            self.refresh_in = self.tx[0].sample_rate.hz() as usize / 10;
        }
        let mut offset = 0;
        for (index, stream) in self.tx.iter().enumerate() {
            let pcm = if width == self.rx.channels {
                input
            } else {
                let selected = &mut self.scratch[..frames * width];
                for (frame, lane) in input
                    .chunks_exact(self.rx.channels)
                    .zip(selected.chunks_exact_mut(width))
                {
                    lane.copy_from_slice(&frame[index * width..][..width]);
                }
                selected
            };
            let (length, _) = encode_packet(stream, pcm, frames, &mut out[offset..])?;
            offset += length;
        }
        for stream in &mut self.tx {
            stream.sequence_number = stream.sequence_number.wrapping_add(1);
            stream.timestamp = stream
                .timestamp
                .wrapping_add(u32::from(stream.samples_per_packet));
        }
        self.refresh_in = self.refresh_in.saturating_sub(frames);
        Ok(offset / self.tx.len())
    }

    pub fn ingest(&mut self, frame: &[u8], now: u64) -> Result<(), ControlError> {
        // The capture includes unrelated multicast, PTP and the local transmitter.
        let Ok(Some((lane, stream))) = self.control.observe_lane(frame) else {
            return Ok(());
        };
        let config = stream.stream_config([0; 6]);
        let info = decode_packet(&config, frame, &mut self.scratch)?;
        if self.tx.len() > 1 && info.frame_count != config.samples_per_packet {
            return Err(ControlError::StreamMismatch);
        }
        self.rx.push(lane, info, &self.scratch, now)
    }

    pub fn read(&mut self, now: u64, out: &mut [f32]) -> (usize, OscAes67PlayoutStats) {
        (self.rx.pop(now, out), self.rx.stats)
    }
}

#[derive(Clone, Copy)]
struct Source {
    ssrc: u32,
    ip: std::net::Ipv4Addr,
    latest: u32,
}

struct Playout {
    channels: usize,
    streams: usize,
    sources: [Option<Source>; MAX_LANES],
    frames: usize,
    period: u64,
    next_time: u64,
    next_timestamp: u32,
    head: usize,
    received: [u8; SLOTS],
    pcm: Vec<f32>,
    stats: OscAes67PlayoutStats,
}

impl Playout {
    fn new(channels: usize, streams: usize) -> Self {
        Self {
            channels,
            streams,
            sources: [None; MAX_LANES],
            frames: 0,
            period: 0,
            next_time: 0,
            next_timestamp: 0,
            head: 0,
            received: [0; SLOTS],
            pcm: Vec::new(),
            stats: OscAes67PlayoutStats::default(),
        }
    }

    fn push(
        &mut self,
        lane: usize,
        info: PacketInfo,
        samples: &[f32],
        now: u64,
    ) -> Result<(), ControlError> {
        let frames = usize::from(info.frame_count);
        let width = usize::from(info.channel_count);
        if lane >= self.streams
            || !(1..=OSC_AES67_MAX_PACKET_FRAMES).contains(&frames)
            || (self.streams > 1 && width * self.streams > self.channels)
        {
            return Err(ControlError::Unsupported);
        }
        let timestamp = info.timestamp;
        let mut delta = timestamp.wrapping_sub(self.next_timestamp) as i32;
        let changed =
            self.sources[lane].is_some_and(|s| s.ssrc != info.ssrc || s.ip != info.src_ip);
        if frames != self.frames || changed || delta.unsigned_abs() as usize >= SLOTS * frames {
            self.frames = frames;
            self.period = frames as u64 * 1_000_000_000 / u64::from(info.sample_rate);
            self.next_time = now + DELAY_NS;
            self.next_timestamp = timestamp;
            self.received.fill(0);
            self.sources.fill(None);
            self.pcm.resize(SLOTS * frames * self.channels, 0.0);
            delta = 0;
        }
        if delta < 0 {
            self.stats.late_packets += 1;
            return Ok(());
        }
        if !(delta as usize).is_multiple_of(frames) {
            return Err(ControlError::StreamMismatch);
        }
        let slot = (self.head + delta as usize / frames) % SLOTS;
        if self.received[slot] & (1 << lane) != 0 {
            self.stats.duplicate_packets += 1;
            return Ok(());
        }
        if self.sources[lane].is_some_and(|s| (timestamp.wrapping_sub(s.latest) as i32) < 0) {
            self.stats.reordered_packets += 1;
        } else {
            self.sources[lane] = Some(Source {
                ssrc: info.ssrc,
                ip: info.src_ip,
                latest: timestamp,
            });
        }
        let count = frames * self.channels;
        let block = &mut self.pcm[slot * count..][..count];
        if self.received[slot] == 0 {
            // Missing lanes remain silent even when reusing a slot.
            block.fill(0.0);
            self.stats.decoded_frames += frames as u64;
        }
        let copied = width.min(self.channels);
        for (src, dst) in samples
            .chunks_exact(width)
            .zip(block.chunks_exact_mut(self.channels))
        {
            dst[lane * width..][..copied].copy_from_slice(&src[..copied]);
        }
        self.received[slot] |= 1 << lane;
        Ok(())
    }

    fn pop(&mut self, now: u64, out: &mut [f32]) -> usize {
        let count = self.channels * self.frames;
        if self.frames == 0 || now < self.next_time || out.len() < count {
            return 0;
        }
        let mask = self.received[self.head];
        if mask == 0 {
            out[..count].fill(0.0);
        } else {
            out[..count].copy_from_slice(&self.pcm[self.head * count..][..count]);
        }
        if mask != (1 << self.streams) - 1 {
            self.stats.concealed_frames += self.frames as u64;
        }
        self.received[self.head] = 0;
        self.head = (self.head + 1) % SLOTS;
        self.next_timestamp = self.next_timestamp.wrapping_add(self.frames as u32);
        self.next_time += self.period;
        // A sleeping host should never cause an unbounded burst of silence.
        if now.saturating_sub(self.next_time) > self.period * SLOTS as u64 {
            self.frames = 0;
        }
        count / self.channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensoundcard_aes67::{control::DiscoverySource, sdp::AudioStream, SampleRate};
    use std::net::Ipv4Addr;

    fn card(id: u8, rate: SampleRate, channels: u8, width: u8) -> Session {
        let ip = Ipv4Addr::new(192, 0, 2, id);
        let mut config = ControlConfig::new(ip, [2, 0, 0, 0, 0, id], channels);
        let tx = &mut config.tx_stream;
        tx.sample_rate = rate;
        tx.channel_count = width;
        tx.dst_ip = Ipv4Addr::new(239, 69, 0, id * 10);
        tx.timestamp = u32::MAX - 5;
        tx.sequence_number = u16::MAX;
        tx.fit_to_mtu(1500).unwrap();
        Session::new(config).unwrap()
    }

    fn announce(sender: &Session, receiver: &Session) {
        for (lane, tx) in sender.tx.iter().enumerate().rev() {
            let first = lane * usize::from(tx.channel_count);
            let last = first + usize::from(tx.channel_count);
            let name = format!("OpenSoundcard AES67 TX {}-{last}", first + 1);
            let mut stream = AudioStream::new(name, tx.src_ip, tx.dst_ip);
            stream.channels = tx.channel_count;
            stream.sample_rate = tx.sample_rate.hz();
            stream.ptime_ms = f32::from(tx.samples_per_packet) * 1000.0 / stream.sample_rate as f32;
            receiver
                .control
                .register_discovered(stream, tx.src_ip, DiscoverySource::Sap);
        }
    }

    #[test]
    fn full_width_blocks_cross_rtp_wrap_and_preserve_channel_order() {
        for (rate, channels, width) in [
            (SampleRate::Hz48000, 128, 64),
            (SampleRate::Hz96000, 128, 32),
            (SampleRate::Hz96000, 64, 32),
            (SampleRate::Hz96000, 2, 2),
        ] {
            let mut sender = card(1, rate, channels, width);
            let mut receiver = card(2, rate, channels, width);
            announce(&sender, &receiver);
            let frames = usize::from(sender.tx[0].samples_per_packet);
            let period = frames as u64 * 1_000_000_000 / u64::from(rate.hz());
            let mut output = vec![0.0; frames * usize::from(channels)];
            let mut bytes = vec![0; 1500 * sender.tx.len()];
            for block in 0..3 {
                let input: Vec<_> = (0..output.len())
                    .map(|i| (i + block * output.len()) as f32 / 8192.0 - 0.5)
                    .collect();
                let length = sender.encode(&input, &mut bytes).unwrap();
                assert!(length <= 1500);
                let now = block as u64 * period;
                for packet in bytes[..length * sender.tx.len()].chunks_exact(length).rev() {
                    receiver.ingest(packet, now).unwrap();
                }
                assert_eq!(receiver.read(now + DELAY_NS - 1, &mut output).0, 0);
                let (count, stats) = receiver.read(now + DELAY_NS, &mut output);
                assert_eq!(count, frames);
                assert_eq!(stats.decoded_frames, ((block + 1) * frames) as u64);
                assert_eq!(stats.concealed_frames, 0);
                assert_eq!(output, input);
            }
        }
    }

    #[test]
    fn loss_on_one_stream_silences_only_its_channels() {
        let mut sender = card(1, SampleRate::Hz96000, 128, 32);
        let mut receiver = card(2, SampleRate::Hz96000, 128, 32);
        announce(&sender, &receiver);
        let mut bytes = [0; 6000];
        let mut output = [0.0; 128 * 12];
        for block in 0..=SLOTS {
            let now = block as u64 * 125_000;
            let length = sender.encode(&[0.5; 128 * 12], &mut bytes).unwrap();
            for lane in [2, 0, 1, 3] {
                if block == SLOTS && lane == 1 {
                    continue;
                }
                let packet = &bytes[lane * length..][..length];
                receiver.ingest(packet, now).unwrap();
                if block == SLOTS && lane == 0 {
                    receiver.ingest(packet, now).unwrap();
                }
            }
            assert_eq!(receiver.read(now + DELAY_NS, &mut output).0, 12);
        }
        assert_eq!(receiver.rx.stats.concealed_frames, 12);
        assert_eq!(receiver.rx.stats.duplicate_packets, 1);
        for (i, sample) in output.iter().enumerate() {
            let missing = (32..64).contains(&(i % 128));
            assert_eq!(*sample, if missing { 0.0 } else { 0.5 });
        }
    }
}
