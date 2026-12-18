use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::mdns::{BrowseEvent, Responder, Service};
use crate::packet::{self, UdpFrameConfig};
use crate::pcm::{self, Encoding};
use crate::ptp::{PtpStatus, PtpTracker};
use crate::rtp::{self, RtpBuildConfig};
use crate::rtsp::{self, SessionTarget, Sessions};
use crate::sap::{SapKind, SapListener, SapPacket, SapSender, SAP_GROUP, SAP_PORT};
use crate::sdp::AudioStream;
use crate::SampleRate;
use quanta_aes67::time::PacketTime;

const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(30);
const LISTEN_TICK: Duration = Duration::from_millis(500);
const DISCOVERY_STALE_AFTER: Duration = Duration::from_secs(90);
const RTP_JITTER_ALPHA: f64 = 1.0 / 16.0;
/// Most flows one device direction is split into (128 channels at 32 wide).
pub const MAX_LANES: usize = 4;
const MAX_PENDING_SAP_DELETES: usize = 16;
const MAX_MDNS_SERVICES: usize = 64;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DiscoverySource {
    #[default]
    None = 0,
    Sap = 1,
    MdnsRtsp = 2,
    ObservedRtp = 4,
}

impl DiscoverySource {
    pub fn bits(self) -> u32 {
        self as u32
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamConfig {
    pub encoding: Encoding,
    pub sample_rate: SampleRate,
    pub channel_count: u8,
    pub samples_per_packet: u16,
    pub payload_type: u8,
    pub ssrc: u32,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub src_mac: [u8; 6],
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
    pub vlan_tci: Option<u16>,
    pub ttl: u8,
}

impl StreamConfig {
    pub fn default_tx(src_mac: [u8; 6], src_ip: Ipv4Addr, channel_count: u8) -> Self {
        Self {
            encoding: Encoding::L24,
            sample_rate: SampleRate::Hz48000,
            channel_count: channel_count.clamp(1, crate::MAX_CHANNELS),
            samples_per_packet: crate::DEFAULT_SAMPLES_PER_PACKET,
            payload_type: crate::DEFAULT_PAYLOAD_TYPE,
            ssrc: default_ssrc(src_mac, src_ip),
            sequence_number: 0,
            timestamp: 0,
            src_mac,
            src_ip,
            dst_ip: crate::DEFAULT_MULTICAST_IP,
            src_port: crate::DEFAULT_RTP_PORT,
            dst_port: crate::DEFAULT_RTP_PORT,
            vlan_tci: None,
            ttl: 32,
        }
    }

    /// A stream at a rate this crate does not support falls back to 48 kHz;
    /// [`Control`] never selects such a stream.
    pub fn from_audio_stream(stream: &AudioStream, src_mac: [u8; 6], ssrc: u32) -> Self {
        Self {
            encoding: stream.encoding,
            sample_rate: SampleRate::from_hz(stream.sample_rate).unwrap_or(SampleRate::Hz48000),
            channel_count: stream.channels.clamp(1, crate::MAX_CHANNELS),
            samples_per_packet: stream.samples_per_packet(),
            payload_type: stream.payload_type,
            ssrc,
            sequence_number: 0,
            timestamp: stream.sync_time.unwrap_or(0),
            src_mac,
            src_ip: stream.origin_addr,
            dst_ip: stream.dst_addr,
            src_port: stream.dst_port,
            dst_port: stream.dst_port,
            vlan_tci: None,
            ttl: stream.ttl,
        }
    }

    pub fn fit_to_mtu(&mut self, mtu: usize) -> Result<(), ControlError> {
        self.samples_per_packet =
            select_samples_per_packet(mtu, self.encoding, self.channel_count, self.sample_rate)?;
        Ok(())
    }
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self::default_tx([0x02, 0x4f, 0x53, 0x43, 0, 1], Ipv4Addr::UNSPECIFIED, 2)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PacketInfo {
    pub sample_rate: u32,
    pub channel_count: u8,
    pub frame_count: u16,
    pub encoding: Encoding,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
    pub packet_len: usize,
    pub rtp_payload_len: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredStream {
    pub session_name: String,
    pub source_ip: Ipv4Addr,
    pub stream: AudioStream,
    pub discovery_sources: u32,
    pub last_seen: Instant,
    pub ssrc: u32,
}

impl DiscoveredStream {
    pub fn stream_config(&self, src_mac: [u8; 6]) -> StreamConfig {
        StreamConfig::from_audio_stream(&self.stream, src_mac, self.ssrc)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlConfig {
    pub interface_ip: Ipv4Addr,
    pub interface_mac: [u8; 6],
    pub channel_count: u8,
    pub tx_stream: StreamConfig,
    pub rtsp_port: u16,
    pub enable_sap: bool,
    pub enable_mdns: bool,
    pub enable_rtsp: bool,
}

impl ControlConfig {
    pub fn new(interface_ip: Ipv4Addr, interface_mac: [u8; 6], channel_count: u8) -> Self {
        Self {
            interface_ip,
            interface_mac,
            channel_count: channel_count.clamp(1, crate::MAX_CHANNELS),
            tx_stream: StreamConfig::default_tx(interface_mac, interface_ip, channel_count),
            rtsp_port: 8554,
            enable_sap: true,
            enable_mdns: true,
            enable_rtsp: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ControlSnapshot {
    pub running: bool,
    pub selected_stream: Option<DiscoveredStream>,
    /// Receive lanes in use; 1 for a single flow, 0 when nothing is selected.
    pub selected_lane_count: usize,
    pub discovered_count: usize,
    pub discovery_source: DiscoverySource,
    pub sap_running: bool,
    pub mdns_running: bool,
    pub rtsp_running: bool,
    pub ptp: PtpStatus,
    pub rtp_loss_count: u64,
    pub rtp_sequence_reset_count: u64,
    pub rtp_timestamp_jump_count: u64,
    pub rtp_jitter_samples: f64,
    pub tx_stream: StreamConfig,
}

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("packet error: {0}")]
    Packet(#[from] packet::PacketError),
    #[error("RTP error: {0}")]
    Rtp(#[from] rtp::RtpError),
    #[error("PCM error: {0}")]
    Pcm(#[from] pcm::PcmError),
    #[error("stream does not match selected AES67 config")]
    StreamMismatch,
    #[error("unsupported AES67 packet")]
    Unsupported,
    #[error("AES67 IP packet needs {required} bytes but interface MTU is {mtu}")]
    MtuTooSmall { mtu: usize, required: usize },
}

pub struct Control {
    config: ControlConfig,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

#[derive(Clone, Debug, PartialEq)]
enum Announcement {
    Sap {
        source: Ipv4Addr,
        origin: String,
    },
    Mdns(String),
    Manual {
        source: DiscoverySource,
        source_ip: Ipv4Addr,
    },
}

#[derive(Clone, Debug)]
struct State {
    running: bool,
    sap_running: bool,
    mdns_running: bool,
    rtsp_running: bool,
    announcements: Vec<(Announcement, DiscoveredStream)>,
    discovered_by_flow: HashMap<(Ipv4Addr, u16), DiscoveredStream>,
    observed_fallback: Option<DiscoveredStream>,
    ptp: PtpTracker,
    /// Cached receive selection, rebuilt only when discovery changes so the
    /// per-packet path never sorts. Lane 0 is the single-flow selection.
    rx_lanes: Vec<DiscoveredStream>,
    lane_health: [RtpHealth; MAX_LANES],
    /// Ordered transmit lanes (1..=MAX_LANES); lane 0 is the single flow.
    tx_streams: Vec<StreamConfig>,
    local_sdps: Vec<String>,
    /// Increment only the moved lane's SDP version so an old delete cannot
    /// withdraw its replacement.
    session_versions: [u64; MAX_LANES],
}

impl State {
    fn new(config: &ControlConfig) -> Self {
        let mut state = Self {
            running: false,
            sap_running: false,
            mdns_running: false,
            rtsp_running: false,
            announcements: Vec::new(),
            discovered_by_flow: HashMap::new(),
            observed_fallback: None,
            ptp: PtpTracker::default(),
            rx_lanes: Vec::new(),
            lane_health: [RtpHealth::default(); MAX_LANES],
            tx_streams: tx_lanes(config),
            local_sdps: Vec::new(),
            session_versions: [0; MAX_LANES],
        };
        state.resolve_tx_conflict();
        state.local_sdps = local_sdps(&state.tx_streams, &state.session_versions);
        state
    }

    fn upsert(&mut self, stream: AudioStream, id: Announcement) {
        let key = (stream.dst_addr, stream.dst_port);
        if self
            .observed_fallback
            .as_ref()
            .is_some_and(|fallback| flow_key(fallback) == key)
        {
            self.observed_fallback = None;
        }
        let (source, source_ip) = match &id {
            Announcement::Sap { source, .. } => (DiscoverySource::Sap, *source),
            Announcement::Mdns(_)
            | Announcement::Manual {
                source: DiscoverySource::MdnsRtsp,
                ..
            } => (DiscoverySource::MdnsRtsp, stream.origin_addr),
            Announcement::Manual { source, source_ip } => (*source, *source_ip),
        };
        self.announcements.retain(|(old, entry)| match &id {
            Announcement::Mdns(_) => old != &id,
            Announcement::Sap { source, origin } => {
                // The Delete for an older version of this session can be lost.
                let superseded = matches!(
                    old,
                    Announcement::Sap { source: by, origin: previous }
                        if by == source
                            && session_identity(previous)
                                .is_some_and(|identity| Some(identity) == session_identity(origin))
                ) && entry.session_name == stream.session_name
                    && entry.stream.session_version < stream.session_version;
                !superseded && (old != &id || flow_key(entry) != key)
            }
            Announcement::Manual { .. } => {
                flow_key(entry) != key || entry.discovery_sources != source.bits()
            }
        });
        self.announcements.push((
            id,
            DiscoveredStream {
                session_name: stream.session_name.clone(),
                source_ip,
                stream,
                discovery_sources: source.bits(),
                last_seen: Instant::now(),
                ssrc: 0,
            },
        ));
        self.rebuild_registry();
        self.resolve_tx_conflict();
    }

    fn remove(&mut self, id: &Announcement) {
        let before = self.announcements.len();
        self.announcements.retain(|(old, _)| old != id);
        if self.announcements.len() != before {
            self.rebuild_registry();
        }
    }

    fn expire(&mut self, now: Instant) {
        let before = self.announcements.len();
        self.announcements.retain(|(_, entry)| {
            entry.discovery_sources == DiscoverySource::MdnsRtsp.bits()
                || now.duration_since(entry.last_seen) < DISCOVERY_STALE_AFTER
        });
        if self.announcements.len() != before {
            self.rebuild_registry();
        }
        self.expire_fallback(now);
    }

    fn expire_fallback(&mut self, now: Instant) {
        if self
            .observed_fallback
            .as_ref()
            .is_some_and(|stream| now.duration_since(stream.last_seen) >= DISCOVERY_STALE_AFTER)
        {
            self.observed_fallback = None;
            self.refresh_rx();
        }
    }

    /// Newest metadata wins, while each source keeps its own lifetime.
    fn rebuild_registry(&mut self) {
        self.discovered_by_flow.clear();
        let sap = DiscoverySource::Sap.bits();
        for (_, stream) in self.announcements.iter().rev() {
            let current = self
                .discovered_by_flow
                .entry(flow_key(stream))
                .or_insert_with(|| stream.clone());
            // A SAP packet comes from the sender. An SDP origin can name
            // another address, and it must not split a set by arrival order.
            if stream.discovery_sources == sap && current.discovery_sources & sap == 0 {
                current.source_ip = stream.source_ip;
            }
            current.discovery_sources |= stream.discovery_sources;
        }
        self.refresh_rx();
    }

    fn rx_template(&self) -> StreamConfig {
        self.tx_streams[0]
    }

    fn best_single(&self) -> Option<DiscoveredStream> {
        let rate = self.rx_template().sample_rate.hz();
        self.discovered_by_flow
            .values()
            .filter(|stream| {
                stream.stream.sample_rate == rate
                    && (self.tx_streams.len() == 1
                        || (stream.stream.channels <= self.rx_template().channel_count
                            && split_channel_range(&stream.session_name).1.is_none()))
            })
            .min_by(|left, right| {
                (
                    priority(left.discovery_sources),
                    &left.session_name,
                    left.source_ip,
                )
                    .cmp(&(
                        priority(right.discovery_sources),
                        &right.session_name,
                        right.source_ip,
                    ))
            })
            .cloned()
            .or_else(|| self.observed_fallback.clone())
    }

    /// Only select complete sets. A missing announcement must never shift
    /// the channels of later streams into the missing range.
    fn coherent_set(&self) -> Option<Vec<DiscoveredStream>> {
        let template = self.rx_template();
        let count = self.tx_streams.len();
        let mut groups: HashMap<(Ipv4Addr, &str, &str), Vec<&DiscoveredStream>> = HashMap::new();
        for stream in self.discovered_by_flow.values().filter(|stream| {
            stream.stream.sample_rate == template.sample_rate.hz()
                && stream.stream.channels == template.channel_count
                && stream.stream.samples_per_packet() == template.samples_per_packet
        }) {
            let (set_name, _) = split_channel_range(&stream.session_name);
            groups
                .entry((stream.source_ip, stream.stream.encoding.name(), set_name))
                .or_default()
                .push(stream);
        }
        let width = u32::from(template.channel_count);
        groups
            .into_iter()
            .filter_map(|(key, mut lanes)| {
                if lanes.len() < count {
                    return None;
                }
                lanes.sort_by_key(|stream| {
                    let range = split_channel_range(&stream.session_name).1;
                    (
                        range,
                        range.map(|_| Reverse(stream.last_seen)),
                        stream.stream.session_id,
                        flow_key(stream),
                    )
                });
                lanes.dedup_by(|a, b| {
                    let range = split_channel_range(&a.session_name).1;
                    range.is_some() && range == split_channel_range(&b.session_name).1
                });
                if lanes.len() < count {
                    return None;
                }
                lanes.truncate(count);
                let named = split_channel_range(&lanes[0].session_name).1.is_some();
                for (index, lane) in lanes.iter().enumerate() {
                    let first = index as u32 * width + 1;
                    if split_channel_range(&lane.session_name).1
                        != named.then_some((first, first + width - 1))
                    {
                        return None;
                    }
                }
                let rank = lanes
                    .iter()
                    .map(|lane| priority(lane.discovery_sources))
                    .min();
                Some(((rank, key), lanes))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, lanes)| lanes.into_iter().cloned().collect())
    }

    fn select_lanes(&self) -> Vec<DiscoveredStream> {
        if self.tx_streams.len() > 1 {
            if let Some(lanes) = self.coherent_set() {
                return lanes;
            }
        }
        self.best_single().into_iter().collect()
    }

    fn refresh_rx(&mut self) {
        let mut lanes = self.select_lanes();
        let mut learned_source = None;
        for (index, lane) in lanes.iter().enumerate() {
            let same = self.rx_lanes.get(index).is_some_and(|old| {
                flow_key(old) == flow_key(lane)
                    && old.stream.origin_addr == lane.stream.origin_addr
                    && old.stream.session_id == lane.stream.session_id
                    && old.session_name == lane.session_name
                    && (lane.source_ip.is_unspecified() || old.source_ip == lane.source_ip)
            });
            if !same {
                self.lane_health[index].restart();
            } else if lane.source_ip.is_unspecified() {
                learned_source = Some(self.rx_lanes[index].source_ip);
            }
        }
        if let Some(source) = learned_source {
            for lane in &mut lanes {
                lane.source_ip = source;
            }
        }
        self.rx_lanes = lanes;
    }

    fn snapshot(&self) -> ControlSnapshot {
        let selected = self.rx_lanes.first().cloned();
        let discovery_source = selected
            .as_ref()
            .map(|stream| {
                if stream.discovery_sources & DiscoverySource::Sap.bits() != 0 {
                    DiscoverySource::Sap
                } else if stream.discovery_sources & DiscoverySource::MdnsRtsp.bits() != 0 {
                    DiscoverySource::MdnsRtsp
                } else {
                    DiscoverySource::ObservedRtp
                }
            })
            .unwrap_or_default();
        let health = &self.lane_health;
        ControlSnapshot {
            running: self.running,
            selected_stream: selected,
            selected_lane_count: self.rx_lanes.len(),
            discovered_count: self.discovered_by_flow.len()
                + usize::from(self.observed_fallback.is_some()),
            discovery_source,
            sap_running: self.sap_running,
            mdns_running: self.mdns_running,
            rtsp_running: self.rtsp_running,
            ptp: self.ptp.status(),
            rtp_loss_count: health.iter().map(|lane| lane.loss_count).sum(),
            rtp_sequence_reset_count: health.iter().map(|lane| lane.sequence_reset_count).sum(),
            rtp_timestamp_jump_count: health.iter().map(|lane| lane.timestamp_jump_count).sum(),
            rtp_jitter_samples: health[..self.rx_lanes.len()]
                .iter()
                .map(|lane| lane.jitter_samples)
                .fold(0.0, f64::max),
            tx_stream: self.tx_streams[0],
        }
    }

    /// Moves any TX lane whose group another stream or an earlier lane uses.
    /// Earlier lanes keep their group; only the colliding lane moves.
    fn resolve_tx_conflict(&mut self) {
        let mut changed = false;
        for lane in 0..self.tx_streams.len() {
            let current = self.tx_streams[lane].dst_ip;
            // A stream at a different rate still owns its multicast group.
            let discovered = |candidate| {
                self.discovered_by_flow
                    .values()
                    .chain(self.observed_fallback.iter())
                    .any(|stream| {
                        // Simultaneous OpenSoundcard starts must not chase each
                        // other through identical groups. Only the lower IP moves.
                        let same_peer = split_channel_range(&stream.session_name).0
                            == crate::DEFAULT_SESSION_NAME;
                        stream.stream.dst_addr == candidate
                            && (candidate != current
                                || !same_peer
                                || self.tx_streams[lane].src_ip < stream.source_ip)
                    })
            };
            let earlier = |candidate| {
                self.tx_streams[..lane]
                    .iter()
                    .any(|tx| tx.dst_ip == candidate)
            };
            if !discovered(current) && !earlier(current) {
                continue;
            }
            let others = |candidate| {
                self.tx_streams
                    .iter()
                    .enumerate()
                    .any(|(index, tx)| index != lane && tx.dst_ip == candidate)
            };
            let next = next_free_multicast(current, |candidate| {
                discovered(candidate) || others(candidate)
            });
            self.tx_streams[lane].dst_ip = next;
            if !self.local_sdps.is_empty() {
                self.session_versions[lane] += 1;
                changed = true;
            }
        }
        if changed {
            self.local_sdps = local_sdps(&self.tx_streams, &self.session_versions);
        }
    }

    fn sap_updates(
        &self,
        announced: &mut Vec<String>,
        periodic: bool,
    ) -> (Vec<String>, Vec<String>) {
        let retired = announced
            .extract_if(.., |sdp| !self.local_sdps.contains(sdp))
            .collect();
        let pending = self
            .local_sdps
            .iter()
            .filter(|sdp| periodic || !announced.contains(sdp))
            .cloned()
            .collect();
        (retired, pending)
    }

    fn rx_groups(&self) -> Vec<Ipv4Addr> {
        self.rx_lanes
            .iter()
            .map(|lane| lane.stream.dst_addr)
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RtpHealth {
    last_packet: Option<(rtp::RtpHeader, Instant)>,
    loss_count: u64,
    sequence_reset_count: u64,
    timestamp_jump_count: u64,
    jitter_samples: f64,
}

impl RtpHealth {
    /// Forgets the last packet so a new flow on this lane is not counted as
    /// loss; counters stay cumulative.
    fn restart(&mut self) {
        self.last_packet = None;
        self.jitter_samples = 0.0;
    }

    fn observe(
        &mut self,
        header: rtp::RtpHeader,
        arrival: Instant,
        samples_per_packet: u16,
        rate: u32,
    ) {
        let Some((previous, last_arrival)) = self.last_packet.replace((header, arrival)) else {
            return;
        };
        if previous.ssrc != header.ssrc {
            self.jitter_samples = 0.0;
            return;
        }
        let gap = header
            .sequence_number
            .wrapping_sub(previous.sequence_number.wrapping_add(1));
        match gap {
            0 => {}
            1..0x8000 => self.loss_count += u64::from(gap),
            _ => self.sequence_reset_count += 1,
        }
        let increment = header.timestamp.wrapping_sub(previous.timestamp) as i32;
        if increment != i32::from(samples_per_packet) {
            self.timestamp_jump_count += 1;
        }
        let elapsed = arrival.duration_since(last_arrival).as_secs_f64() * f64::from(rate);
        let delta = (elapsed - f64::from(increment)).abs();
        self.jitter_samples += (delta - self.jitter_samples) * RTP_JITTER_ALPHA;
    }
}

impl Control {
    pub fn new(config: ControlConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::new(&config))),
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
            config,
        }
    }

    pub fn start(&mut self) {
        if self.snapshot().running {
            return;
        }
        self.stop.store(false, Ordering::Relaxed);
        if let Ok(mut state) = self.state.lock() {
            state.running = true;
        }
        if self.config.enable_sap {
            self.spawn_sap();
        }
        if self.config.enable_mdns {
            self.spawn_mdns();
        }
        if self.config.enable_rtsp {
            self.spawn_rtsp();
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut state) = self.state.lock() {
            state.running = false;
            state.sap_running = false;
            state.mdns_running = false;
            state.rtsp_running = false;
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }

    // Without a SAP listener there may be no periodic expiry tick.
    fn rx_state(&self) -> Option<MutexGuard<'_, State>> {
        let mut state = self.state.lock().ok()?;
        state.expire(Instant::now());
        Some(state)
    }

    pub fn snapshot(&self) -> ControlSnapshot {
        self.rx_state()
            .map(|state| state.snapshot())
            .unwrap_or_default()
    }

    pub fn discovered_streams(&self) -> Vec<DiscoveredStream> {
        let Some(state) = self.rx_state() else {
            return Vec::new();
        };
        let mut streams: Vec<_> = state.discovered_by_flow.values().cloned().collect();
        if let Some(fallback) = &state.observed_fallback {
            streams.push(fallback.clone());
        }
        streams.sort_by(|left, right| left.session_name.cmp(&right.session_name));
        streams
    }

    /// Receive lane 0, or the single selected flow.
    pub fn selected_stream(&self) -> Option<DiscoveredStream> {
        self.rx_state()?.rx_lanes.first().cloned()
    }

    /// Ordered receive lanes; index matches [`Control::observe_lane`].
    pub fn selected_lanes(&self) -> Vec<DiscoveredStream> {
        self.rx_state()
            .map(|state| state.rx_lanes.clone())
            .unwrap_or_default()
    }

    /// Playout asks once per block, so this must not clone the lanes.
    pub fn selected_lane_count(&self) -> usize {
        self.rx_state().map_or(0, |state| state.rx_lanes.len())
    }

    /// Ordered transmit lanes. Each lane has its own group and SSRC and the
    /// same initial sequence number and timestamp. A group can move when a
    /// peer claims it, so re-read this after discovery changes.
    pub fn tx_streams(&self) -> Vec<StreamConfig> {
        self.state
            .lock()
            .map(|state| state.tx_streams.clone())
            .unwrap_or_else(|_| tx_lanes(&self.config))
    }

    pub fn observe_packet(&self, frame: &[u8]) -> Result<Option<DiscoveredStream>, ControlError> {
        Ok(self.observe(frame, false)?.map(|(_, stream)| stream))
    }

    /// Like [`Control::observe_packet`] but matches any selected lane and
    /// returns its 0-based index. Use one of the two per frame, not both:
    /// they share the per-lane RTP health counters.
    pub fn observe_lane(
        &self,
        frame: &[u8],
    ) -> Result<Option<(usize, DiscoveredStream)>, ControlError> {
        self.observe(frame, true)
    }

    fn observe(
        &self,
        frame: &[u8],
        any_lane: bool,
    ) -> Result<Option<(usize, DiscoveredStream)>, ControlError> {
        let udp = packet::parse_udp_frame(frame)?;
        if udp.dst_port == 319 || udp.dst_port == 320 || udp.src_port == 319 || udp.src_port == 320
        {
            if let Ok(mut state) = self.state.lock() {
                let _ = state.ptp.observe(udp.payload);
            }
            return Ok(None);
        }

        // A promiscuous capture includes the manager's own transmitter.
        if udp.src_ip == self.config.interface_ip {
            return Err(ControlError::StreamMismatch);
        }
        let arrival = Instant::now();
        let rtp = rtp::parse(udp.payload)?;
        let mut state = self.state.lock().map_err(|_| ControlError::Unsupported)?;
        state.expire_fallback(arrival);
        if !state.rx_lanes.is_empty() {
            let searched = if any_lane { state.rx_lanes.len() } else { 1 };
            let index = state.rx_lanes[..searched]
                .iter()
                .position(|lane| {
                    lane.stream.dst_addr == udp.dst_ip && lane.stream.dst_port == udp.dst_port
                })
                .ok_or(ControlError::StreamMismatch)?;
            let lane = &state.rx_lanes[index];
            if lane.stream.payload_type != rtp.header.payload_type
                || (lane.ssrc != 0 && lane.ssrc != rtp.header.ssrc)
            {
                return Err(ControlError::StreamMismatch);
            }
            let samples_per_packet = lane.stream.samples_per_packet();
            let rate = lane.stream.sample_rate;
            if state.tx_streams.len() > 1 {
                // An unspecified SDP origin leaves the whole set unpinned.
                if lane.source_ip.is_unspecified() {
                    let expected = pcm::encoded_len(
                        lane.stream.encoding,
                        usize::from(lane.stream.channels),
                        usize::from(samples_per_packet),
                    )?;
                    if udp.src_ip.is_unspecified() || rtp.payload.len() != expected {
                        return Err(ControlError::StreamMismatch);
                    }
                    for lane in &mut state.rx_lanes {
                        lane.source_ip = udp.src_ip;
                    }
                } else if lane.source_ip != udp.src_ip {
                    return Err(ControlError::StreamMismatch);
                }
            } else if lane.discovery_sources == DiscoverySource::ObservedRtp.bits() {
                if lane.source_ip != udp.src_ip {
                    return Err(ControlError::StreamMismatch);
                }
                // Only whole PCM frames keep the fallback alive.
                let frame_len =
                    pcm::encoded_len(lane.stream.encoding, usize::from(lane.stream.channels), 1)?;
                let whole = !rtp.payload.is_empty() && rtp.payload.len().is_multiple_of(frame_len);
                if let Some(fallback) = state.observed_fallback.as_mut().filter(|_| whole) {
                    fallback.last_seen = arrival;
                    state.rx_lanes[index].last_seen = arrival;
                }
            }
            state.lane_health[index].observe(rtp.header, arrival, samples_per_packet, rate);
            return Ok(Some((index, state.rx_lanes[index].clone())));
        }

        // Bare RTP carries no group identity or channel range.
        if state.tx_streams.len() > 1
            || state
                .discovered_by_flow
                .contains_key(&(udp.dst_ip, udp.dst_port))
        {
            return Err(ControlError::StreamMismatch);
        }
        if state.observed_fallback.is_some() {
            // A fallback that the lane width rejected.
            return Err(ControlError::StreamMismatch);
        }
        let template = state.rx_template();
        let Some(stream) = observed_stream_from_rtp(&udp, &rtp, template.sample_rate) else {
            return Ok(None);
        };
        state.observed_fallback = Some(stream);
        state.resolve_tx_conflict();
        state.refresh_rx();
        let Some(lane) = state.rx_lanes.first() else {
            return Err(ControlError::StreamMismatch);
        };
        let samples_per_packet = lane.stream.samples_per_packet();
        let rate = lane.stream.sample_rate;
        state.lane_health[0].observe(rtp.header, arrival, samples_per_packet, rate);
        Ok(Some((0, state.rx_lanes[0].clone())))
    }

    pub fn register_discovered(
        &self,
        stream: AudioStream,
        source_ip: Ipv4Addr,
        source: DiscoverySource,
    ) {
        if let Ok(mut state) = self.state.lock() {
            let id = match source {
                DiscoverySource::Sap => Announcement::Sap {
                    source: source_ip,
                    origin: format!(
                        "o=- {} {} IN IP4 {}",
                        stream.session_id, stream.session_version, stream.origin_addr
                    ),
                },
                _ => Announcement::Manual { source, source_ip },
            };
            state.upsert(stream, id);
        }
    }

    fn spawn_sap(&mut self) {
        let state = Arc::clone(&self.state);
        let stop = Arc::clone(&self.stop);
        let local_ip = self.config.interface_ip;
        let handle = thread::spawn(move || {
            let listen = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, SAP_PORT));
            if let Ok(socket) = listen {
                let _ = socket.join_multicast_v4(&SAP_GROUP, &local_ip);
                let _ = socket.set_read_timeout(Some(LISTEN_TICK));
                if let Ok(mut state) = state.lock() {
                    state.sap_running = true;
                }
                let mut listener = SapListener::new(socket);
                while !stop.load(Ordering::Relaxed) {
                    match listener.recv() {
                        Ok(Some(packet)) => handle_sap_packet(&state, packet, local_ip),
                        Ok(None) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                    if let Ok(mut state) = state.lock() {
                        state.expire(Instant::now());
                    }
                }
            }
            if let Ok(mut state) = state.lock() {
                state.sap_running = false;
            }
        });
        self.threads.push(handle);

        let state = Arc::clone(&self.state);
        let stop = Arc::clone(&self.stop);
        let local_ip = self.config.interface_ip;
        let handle = thread::spawn(move || {
            let Ok(socket) = UdpSocket::bind(SocketAddrV4::new(local_ip, 0)) else {
                return;
            };
            let _ = socket.set_multicast_ttl_v4(32);
            let _ = socket.set_multicast_loop_v4(false);
            let sender = SapSender::to_default_group(socket, local_ip);
            // Ask IGMP-snooping switches to forward every selected RTP group
            // on this NIC. Audio still comes from the packet capture.
            let membership = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
            let mut joined: Vec<Ipv4Addr> = Vec::with_capacity(MAX_LANES);
            let mut last_announce = Instant::now() - ANNOUNCE_INTERVAL;
            let mut announced = Vec::new();
            let mut withdrawing: Vec<String> = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let periodic = last_announce.elapsed() >= ANNOUNCE_INTERVAL;
                let (groups, (retired, pending)) = match state.lock() {
                    Ok(mut state) => {
                        state.expire_fallback(Instant::now());
                        (
                            state.rx_groups(),
                            state.sap_updates(&mut announced, periodic),
                        )
                    }
                    Err(_) => break,
                };
                if let Some(socket) = &membership {
                    joined.retain(|group| {
                        groups.contains(group)
                            || socket.leave_multicast_v4(group, &local_ip).is_err()
                    });
                    for group in groups {
                        if !joined.contains(&group)
                            && socket.join_multicast_v4(&group, &local_ip).is_ok()
                        {
                            joined.push(group);
                        }
                    }
                }
                // Retry a failed Delete on the next pass. Keep the list bounded.
                withdrawing.extend(retired);
                withdrawing.retain(|sdp| sender.delete(sdp).is_err());
                let excess = withdrawing.len().saturating_sub(MAX_PENDING_SAP_DELETES);
                withdrawing.drain(..excess);
                for sdp in pending {
                    if sender.announce(&sdp).is_ok() && !announced.contains(&sdp) {
                        announced.push(sdp);
                    }
                }
                if periodic {
                    last_announce = Instant::now();
                }
                thread::sleep(Duration::from_millis(100));
            }
            for sdp in withdrawing.iter().chain(&announced) {
                let _ = sender.delete(sdp);
            }
        });
        self.threads.push(handle);
    }

    fn spawn_mdns(&mut self) {
        let state = Arc::clone(&self.state);
        let stop = Arc::clone(&self.stop);
        let config = self.config;
        let names = tx_session_names(&tx_lanes(&config));
        let handle = thread::spawn(move || {
            let responder = match Responder::new() {
                Ok(responder) => responder,
                Err(error) => {
                    eprintln!("opensoundcard aes67 mdns: {error}");
                    return;
                }
            };
            let fullnames: Vec<String> = names
                .iter()
                .filter_map(|name| {
                    responder
                        .register(&Service::ravenna_session(name.as_str(), config.rtsp_port))
                        .ok()
                })
                .collect();
            let browse = responder.browse("_ravenna_session._sub._rtsp._tcp.local.");
            if fullnames.is_empty() {
                if let Err(error) = &browse {
                    eprintln!(
                        "opensoundcard aes67 mdns: registration and browsing failed: {error}"
                    );
                    return;
                }
            }
            if let Ok(mut state) = state.lock() {
                state.mdns_running = true;
            }

            if let Ok(events) = browse {
                follow_mdns_services(
                    &events,
                    &state,
                    &stop,
                    config.interface_ip,
                    ANNOUNCE_INTERVAL,
                );
            } else {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(LISTEN_TICK);
                }
            }

            for fullname in &fullnames {
                let _ = responder.unregister(fullname);
            }
            if let Ok(mut state) = state.lock() {
                state.mdns_running = false;
                state
                    .announcements
                    .retain(|(id, _)| !matches!(id, Announcement::Mdns(_)));
                state.rebuild_registry();
            }
        });
        self.threads.push(handle);
    }

    fn spawn_rtsp(&mut self) {
        let Ok(listener) = TcpListener::bind((Ipv4Addr::UNSPECIFIED, self.config.rtsp_port)) else {
            return;
        };
        if let Ok(mut state) = self.state.lock() {
            state.rtsp_running = true;
        }
        let sessions: Arc<dyn Sessions> = Arc::new(LocalSessions {
            state: Arc::clone(&self.state),
            names: tx_session_names(&tx_lanes(&self.config)),
        });
        let state = Arc::clone(&self.state);
        let stop = Arc::clone(&self.stop);
        let handle = thread::spawn(move || {
            rtsp::serve_until(listener, sessions, stop);
            if let Ok(mut state) = state.lock() {
                state.rtsp_running = false;
            }
        });
        self.threads.push(handle);
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.stop();
    }
}

struct LocalSessions {
    state: Arc<Mutex<State>>,
    names: Vec<String>,
}

impl Sessions for LocalSessions {
    fn describe(&self, target: &SessionTarget) -> Option<String> {
        let lane = match target {
            SessionTarget::ById(id) => usize::try_from(*id).ok()?,
            SessionTarget::ByName(name) => self.names.iter().position(|lane| lane == name)?,
        };
        self.state.lock().ok()?.local_sdps.get(lane).cloned()
    }
}

pub fn decode_packet(
    config: &StreamConfig,
    frame: &[u8],
    output: &mut [f32],
) -> Result<PacketInfo, ControlError> {
    let udp = packet::parse_udp_frame(frame)?;
    if !udp.dst_ip.is_multicast() || udp.dst_ip != config.dst_ip || udp.dst_port != config.dst_port
    {
        return Err(ControlError::StreamMismatch);
    }
    let rtp = rtp::parse(udp.payload)?;
    if rtp.header.payload_type != config.payload_type {
        return Err(ControlError::StreamMismatch);
    }
    if config.ssrc != 0 && rtp.header.ssrc != config.ssrc {
        return Err(ControlError::StreamMismatch);
    }

    let frame_count = pcm::decode_interleaved(
        config.encoding,
        config.channel_count as usize,
        rtp.payload,
        output,
    )?;
    Ok(PacketInfo {
        sample_rate: config.sample_rate.hz(),
        channel_count: config.channel_count,
        frame_count: frame_count as u16,
        encoding: config.encoding,
        payload_type: rtp.header.payload_type,
        sequence_number: rtp.header.sequence_number,
        timestamp: rtp.header.timestamp,
        ssrc: rtp.header.ssrc,
        src_ip: udp.src_ip,
        dst_ip: udp.dst_ip,
        src_port: udp.src_port,
        dst_port: udp.dst_port,
        packet_len: frame.len(),
        rtp_payload_len: rtp.payload.len(),
    })
}

pub fn encode_packet(
    config: &StreamConfig,
    input: &[f32],
    frame_count: usize,
    output: &mut [u8],
) -> Result<(usize, PacketInfo), ControlError> {
    let pcm_len = pcm::encoded_len(config.encoding, config.channel_count as usize, frame_count)?;
    let rtp_offset = packet::udp_payload_offset(config.vlan_tci);
    let pcm_offset = rtp_offset + rtp::FIXED_HEADER_LEN;
    let required = pcm_offset
        .checked_add(pcm_len)
        .ok_or(ControlError::Unsupported)?;
    if output.len() < required {
        return Err(packet::PacketError::OutputTooSmall.into());
    }

    pcm::encode_interleaved(
        config.encoding,
        config.channel_count as usize,
        input,
        frame_count,
        &mut output[pcm_offset..required],
    )?;
    rtp::build_header(
        RtpBuildConfig {
            marker: false,
            payload_type: config.payload_type,
            sequence_number: config.sequence_number,
            timestamp: config.timestamp,
            ssrc: config.ssrc,
        },
        &mut output[rtp_offset..pcm_offset],
    )?;

    let len = packet::build_udp_frame_in_place(
        UdpFrameConfig {
            dst_mac: packet::multicast_mac(config.dst_ip),
            src_mac: config.src_mac,
            vlan_tci: config.vlan_tci,
            src_ip: config.src_ip,
            dst_ip: config.dst_ip,
            src_port: config.src_port,
            dst_port: config.dst_port,
            identification: config.sequence_number,
            ttl: config.ttl,
        },
        rtp::FIXED_HEADER_LEN + pcm_len,
        output,
    )?;

    Ok((
        len,
        PacketInfo {
            sample_rate: config.sample_rate.hz(),
            channel_count: config.channel_count,
            frame_count: frame_count as u16,
            encoding: config.encoding,
            payload_type: config.payload_type,
            sequence_number: config.sequence_number,
            timestamp: config.timestamp,
            ssrc: config.ssrc,
            src_ip: config.src_ip,
            dst_ip: config.dst_ip,
            src_port: config.src_port,
            dst_port: config.dst_port,
            packet_len: len,
            rtp_payload_len: pcm_len,
        },
    ))
}

pub fn packet_frame_len(
    vlan_tagged: bool,
    encoding: Encoding,
    channel_count: u8,
    samples_per_packet: u16,
) -> Result<usize, ControlError> {
    Ok(packet::ethernet_header_len(vlan_tagged.then_some(0))
        + ip_packet_len(encoding, channel_count, samples_per_packet)?)
}

fn ip_packet_len(
    encoding: Encoding,
    channel_count: u8,
    samples_per_packet: u16,
) -> Result<usize, ControlError> {
    let pcm_len = pcm::encoded_len(
        encoding,
        channel_count as usize,
        samples_per_packet as usize,
    )?;
    Ok(packet::IPV4_HEADER_LEN + packet::UDP_HEADER_LEN + rtp::FIXED_HEADER_LEN + pcm_len)
}

/// `mtu` limits the IP packet. Ethernet and VLAN headers do not count.
pub fn select_samples_per_packet(
    mtu: usize,
    encoding: Encoding,
    channel_count: u8,
    sample_rate: SampleRate,
) -> Result<u16, ControlError> {
    let [one_ms, short] = [PacketTime::Ms1, PacketTime::Us125]
        .map(|packet_time| packet_time.frames(sample_rate) as u16);
    if ip_packet_len(encoding, channel_count, one_ms)? <= mtu {
        return Ok(one_ms);
    }
    let required = ip_packet_len(encoding, channel_count, short)?;
    if required <= mtu {
        Ok(short)
    } else {
        Err(ControlError::MtuTooSmall { mtu, required })
    }
}

/// A present mDNS service and the time of its next DESCRIBE.
struct FollowedService {
    url: String,
    due: Instant,
}

/// Follow browse results until `stop` is set or the browse ends.
///
/// mDNS reports presence only. A peer can change its SDP, for example when
/// it moves a group, without a new Found event. So each present service is
/// described again every `refresh`.
fn follow_mdns_services(
    events: &Receiver<BrowseEvent>,
    state: &Mutex<State>,
    stop: &AtomicBool,
    local_ip: Ipv4Addr,
    refresh: Duration,
) {
    let mut present: HashMap<String, FollowedService> = HashMap::new();
    while !stop.load(Ordering::Relaxed) {
        // Wake for the next due DESCRIBE, and often enough to see `stop`.
        let now = Instant::now();
        let wait = present
            .values()
            .map(|service| service.due.saturating_duration_since(now))
            .min()
            .map_or(LISTEN_TICK, |next| next.min(LISTEN_TICK));
        match events.recv_timeout(wait) {
            Ok(BrowseEvent::Found(service)) => {
                let host = service
                    .hosts
                    .first()
                    .filter(|_| !service.hosts.contains(&local_ip));
                if let Some(host) = host {
                    let path = rtsp_path_escape(&service.instance);
                    let url = format!("rtsp://{host}:{}/by-name/{path}", service.port);
                    let name = service.fullname.to_ascii_lowercase();
                    // A repeated Found keeps the service's place in the queue.
                    // Services above the limit are neither stored nor followed.
                    let known = present.get(&name).is_some_and(|known| known.url == url);
                    if !known && (present.len() < MAX_MDNS_SERVICES || present.contains_key(&name))
                    {
                        let due = Instant::now();
                        present.insert(name, FollowedService { url, due });
                    }
                }
            }
            Ok(BrowseEvent::Removed { fullname }) => {
                let name = fullname.to_ascii_lowercase();
                present.remove(&name);
                if let Ok(mut state) = state.lock() {
                    state.remove(&Announcement::Mdns(name));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // One DESCRIBE per pass, most overdue first. An unreachable peer then
        // delays browse events and `stop` by one request, and busy browse
        // traffic cannot starve a service.
        let now = Instant::now();
        let overdue = present
            .iter_mut()
            .filter(|(_, service)| service.due <= now)
            .min_by_key(|(_, service)| service.due);
        if let Some((name, service)) = overdue {
            describe_mdns_service(state, name, &service.url);
            service.due = Instant::now() + refresh;
        }
    }
}

/// Store the SDP that an mDNS service currently describes. A failed
/// DESCRIBE keeps the previous record; `Removed` ends its lifetime.
fn describe_mdns_service(state: &Mutex<State>, fullname: &str, url: &str) {
    let Ok(stream) = rtsp::describe(url) else {
        return;
    };
    let id = Announcement::Mdns(fullname.to_owned());
    if let Ok(mut state) = state.lock() {
        // An unchanged SDP must not become the newest record of its flow.
        let unchanged = state
            .announcements
            .iter()
            .any(|(old, entry)| *old == id && entry.stream == stream);
        if !unchanged {
            state.upsert(stream, id);
        }
    }
}

/// An `o=` line without its version field: the RFC 4566 session identity.
fn session_identity(origin: &str) -> Option<[&str; 5]> {
    let fields: Vec<&str> = origin.trim_end().strip_prefix("o=")?.split(' ').collect();
    match fields[..] {
        [user, id, _version, net, kind, address] => Some([user, id, net, kind, address]),
        _ => None,
    }
}

fn handle_sap_packet(state: &Arc<Mutex<State>>, packet: SapPacket, local_ip: Ipv4Addr) {
    if packet.source == local_ip {
        return;
    }
    let Some(origin) = packet.sdp.lines().find(|line| line.starts_with("o=")) else {
        return;
    };
    let id = Announcement::Sap {
        source: packet.source,
        origin: origin.to_owned(),
    };
    match packet.kind {
        SapKind::Announce => {
            if let Ok(stream) = AudioStream::from_sdp(&packet.sdp) {
                if let Ok(mut state) = state.lock() {
                    state.upsert(stream, id);
                }
            }
        }
        SapKind::Delete => {
            if let Ok(mut state) = state.lock() {
                state.remove(&id);
            }
        }
    }
}

/// Splits the device into 2 or 4 equal lanes when `config.tx_stream` is one
/// lane wide; any other shape stays one flow at the configured width.
fn lane_count(total: u8, width: u8) -> usize {
    match (width > 0 && total.is_multiple_of(width)).then(|| total / width) {
        Some(lanes @ (2 | 4)) => lanes as usize,
        _ => 1,
    }
}

/// Lanes share format, sequence number and timestamp; SSRCs differ. Groups
/// start equal and [`State::resolve_tx_conflict`] spreads them out.
fn tx_lanes(config: &ControlConfig) -> Vec<StreamConfig> {
    let base = config.tx_stream;
    (0..lane_count(config.channel_count, base.channel_count))
        .map(|lane| StreamConfig {
            ssrc: base.ssrc.wrapping_add(lane as u32),
            ..base
        })
        .collect()
}

/// A single flow keeps the historical name; lanes carry their 1-based
/// channel range, which receivers use to order them.
fn tx_session_names(lanes: &[StreamConfig]) -> Vec<String> {
    if lanes.len() == 1 {
        return vec![crate::DEFAULT_SESSION_NAME.to_string()];
    }
    lanes
        .iter()
        .enumerate()
        .map(|(lane, tx)| {
            let width = u32::from(tx.channel_count);
            let first = lane as u32 * width + 1;
            format!(
                "{} {}-{}",
                crate::DEFAULT_SESSION_NAME,
                first,
                first + width - 1
            )
        })
        .collect()
}

fn local_sdps(lanes: &[StreamConfig], versions: &[u64; MAX_LANES]) -> Vec<String> {
    let single = lanes.len() == 1;
    lanes
        .iter()
        .zip(tx_session_names(lanes))
        .enumerate()
        .map(|(index, (tx, name))| {
            let mut stream = local_audio_stream_from_tx(*tx, name);
            stream.session_version = versions[index];
            // Each lane has its own SDP session identity.
            if !single {
                stream.session_id = u64::from(tx.ssrc);
            }
            stream.to_sdp()
        })
        .collect()
}

fn local_audio_stream_from_tx(tx: StreamConfig, name: String) -> AudioStream {
    let mut stream = AudioStream::new(name, tx.src_ip, tx.dst_ip);
    stream.dst_port = tx.dst_port;
    stream.ttl = tx.ttl;
    stream.payload_type = tx.payload_type;
    stream.encoding = tx.encoding;
    stream.sample_rate = tx.sample_rate.hz();
    stream.channels = tx.channel_count;
    stream.ptime_ms = tx.samples_per_packet as f32 * 1000.0 / tx.sample_rate.hz() as f32;
    stream
}

/// Splits `"Name 65-128"` into `("Name", Some((65, 128)))`; other names have no range.
fn split_channel_range(name: &str) -> (&str, Option<(u32, u32)>) {
    let parsed = name.rsplit_once(' ').and_then(|(set, range)| {
        let (first, last) = range.split_once('-')?;
        let first: u32 = first.parse().ok()?;
        let last: u32 = last.parse().ok()?;
        (first >= 1 && first <= last).then_some((set, (first, last)))
    });
    match parsed {
        Some((set, first)) => (set, Some(first)),
        None => (name, None),
    }
}

fn flow_key(stream: &DiscoveredStream) -> (Ipv4Addr, u16) {
    (stream.stream.dst_addr, stream.stream.dst_port)
}

fn observed_stream_from_rtp(
    udp: &crate::packet::UdpFrame<'_>,
    rtp: &crate::rtp::RtpPacket<'_>,
    sample_rate: SampleRate,
) -> Option<DiscoveredStream> {
    if !udp.dst_ip.is_multicast() {
        return None;
    }
    // A bare RTP flow does not say its rate, so assume the configured one.
    let (encoding, channels) =
        infer_encoding_and_channels(rtp.payload, PacketTime::Ms1.frames(sample_rate))?;
    let mut stream = AudioStream::new("Observed AES67 RTP", udp.src_ip, udp.dst_ip);
    stream.sample_rate = sample_rate.hz();
    stream.dst_port = udp.dst_port;
    stream.payload_type = rtp.header.payload_type;
    stream.encoding = encoding;
    stream.channels = channels;
    stream.sync_time = Some(rtp.header.timestamp);
    Some(DiscoveredStream {
        session_name: stream.session_name.clone(),
        source_ip: udp.src_ip,
        stream,
        discovery_sources: DiscoverySource::ObservedRtp.bits(),
        last_seen: Instant::now(),
        ssrc: rtp.header.ssrc,
    })
}

fn infer_encoding_and_channels(payload: &[u8], frames: usize) -> Option<(Encoding, u8)> {
    for encoding in [Encoding::L24, Encoding::L16, Encoding::L32] {
        let sample_bytes = encoding.bytes_per_sample();
        let bytes_per_channel = frames * sample_bytes;
        if payload.len().is_multiple_of(bytes_per_channel) {
            let channels = payload.len() / bytes_per_channel;
            if (1..=crate::MAX_CHANNELS as usize).contains(&channels) {
                return Some((encoding, channels as u8));
            }
        }
    }
    None
}

fn rtsp_path_escape(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            output.push(byte as char);
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    output
}

fn priority(bits: u32) -> u8 {
    if bits & DiscoverySource::Sap.bits() != 0 {
        0
    } else if bits & DiscoverySource::MdnsRtsp.bits() != 0 {
        1
    } else {
        2
    }
}

fn next_free_multicast(start: Ipv4Addr, conflicts: impl Fn(Ipv4Addr) -> bool) -> Ipv4Addr {
    let mut octets = start.octets();
    if octets[0] != 239 || octets[1] != 69 || octets[2] != 0 {
        octets = crate::DEFAULT_MULTICAST_IP.octets();
    }
    for _ in 0..=253 {
        octets[3] = if octets[3] >= 254 { 1 } else { octets[3] + 1 };
        let candidate = Ipv4Addr::from(octets);
        if !conflicts(candidate) {
            return candidate;
        }
    }
    Ipv4Addr::from(octets)
}

fn default_ssrc(mac: [u8; 6], ip: Ipv4Addr) -> u32 {
    let mut hash = 0x811c_9dc5_u32;
    for byte in mac.into_iter().chain(ip.octets()) {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ControlConfig {
        ControlConfig::new(
            Ipv4Addr::new(192, 168, 1, 10),
            [0x02, 0x4f, 0x53, 0x43, 0, 1],
            2,
        )
    }

    #[test]
    fn encode_decode_round_trips_for_channel_counts() {
        for channels in [2, 8, 16, 32, 64] {
            let mut config = config().tx_stream;
            config.channel_count = channels;
            config.fit_to_mtu(1500).unwrap();
            let frames = config.samples_per_packet as usize;
            let input: Vec<f32> = (0..frames * channels as usize)
                .map(|index| (index as f32 % 31.0) / 31.0 - 0.5)
                .collect();
            let mut packet = vec![0; 10_000];
            let (len, _) = encode_packet(&config, &input, frames, &mut packet).unwrap();
            assert!(len <= 1500, "{channels} channels produced {len} bytes");
            let mut output = vec![0.0; input.len()];
            let info = decode_packet(&config, &packet[..len], &mut output).unwrap();
            assert_eq!(info.frame_count, frames as u16);
            assert_eq!(info.channel_count, channels);
            for (left, right) in input.iter().zip(output.iter()) {
                assert!((left - right).abs() < 0.000_001);
            }
        }
    }

    #[test]
    fn mtu_selection_uses_one_ms_when_it_fits_and_125_us_otherwise() {
        assert_eq!(
            select_samples_per_packet(1500, Encoding::L24, 2, SampleRate::Hz48000).unwrap(),
            48
        );
        assert_eq!(
            select_samples_per_packet(1500, Encoding::L24, 8, SampleRate::Hz48000).unwrap(),
            48
        );
        for channels in [16, 32, 64] {
            assert_eq!(
                select_samples_per_packet(1500, Encoding::L24, channels, SampleRate::Hz48000)
                    .unwrap(),
                6
            );
        }
        for vlan in [false, true] {
            let mut stream = config().tx_stream;
            stream.channel_count = 10;
            stream.vlan_tci = vlan.then_some(42);
            stream.fit_to_mtu(1492).unwrap();
            assert_eq!(stream.samples_per_packet, 48);
            assert_eq!(
                packet_frame_len(vlan, Encoding::L24, 10, 48).unwrap(),
                if vlan { 1498 } else { 1494 }
            );
            assert!(matches!(
                select_samples_per_packet(1200, Encoding::L32, 64, SampleRate::Hz48000),
                Err(ControlError::MtuTooSmall { required: 1576, .. })
            ));
        }
    }

    #[test]
    fn decodes_one_ms_stereo_l24_packet_to_48_frames() {
        let config = config().tx_stream;
        let input = vec![0.25; config.samples_per_packet as usize * 2];
        let mut packet = vec![0; 2048];
        let (len, _) = encode_packet(&config, &input, 48, &mut packet).unwrap();
        let mut output = vec![0.0; 96];
        let info = decode_packet(&config, &packet[..len], &mut output).unwrap();
        assert_eq!(info.frame_count, 48);
        assert_eq!(output.len(), 96);
    }

    #[test]
    fn decode_rejects_wrong_ssrc_when_config_pins_it() {
        let config = config().tx_stream;
        let input = vec![0.25; config.samples_per_packet as usize * 2];
        let mut packet = vec![0; 2048];
        let (len, _) = encode_packet(&config, &input, 48, &mut packet).unwrap();
        let mut output = vec![0.0; 96];

        let mut wrong = config;
        wrong.ssrc = config.ssrc.wrapping_add(1);
        assert!(matches!(
            decode_packet(&wrong, &packet[..len], &mut output),
            Err(ControlError::StreamMismatch)
        ));

        let mut unpinned = wrong;
        unpinned.ssrc = 0;
        assert!(decode_packet(&unpinned, &packet[..len], &mut output).is_ok());
    }

    #[test]
    fn escapes_mdns_rtsp_session_names_for_url_paths() {
        assert_eq!(
            rtsp_path_escape("OpenSoundcard AES67 TX"),
            "OpenSoundcard%20AES67%20TX"
        );
        assert_eq!(rtsp_path_escape("name_1-2.3~"), "name_1-2.3~");
    }

    #[test]
    fn fallback_ignores_own_tx_and_moves_tx_away_from_a_peer() {
        let control = Control::new(config());
        let mut tx = config().tx_stream;
        let mut packet = [0; 1500];
        let mut observe = |tx: &StreamConfig| {
            let (len, _) = encode_packet(tx, &[0.0; 96], 48, &mut packet).unwrap();
            control.observe_packet(&packet[..len])
        };
        assert!(matches!(observe(&tx), Err(ControlError::StreamMismatch)));
        assert!(control.selected_stream().is_none());
        tx.src_ip = Ipv4Addr::new(192, 168, 1, 20);
        assert_eq!(observe(&tx).unwrap().unwrap().source_ip, tx.src_ip);
        assert_ne!(control.snapshot().tx_stream.dst_ip, tx.dst_ip);
    }

    #[test]
    fn fallback_refreshes_then_expires_without_sap() {
        let control = Control::new(ControlConfig {
            enable_sap: false,
            ..config()
        });
        let mut tx = config().tx_stream;
        tx.src_ip = Ipv4Addr::new(192, 168, 1, 20);
        let mut packet = [0; 1500];
        let mut observe = |tx: &StreamConfig| {
            let (len, _) = encode_packet(tx, &[0.0; 96], 48, &mut packet).unwrap();
            control.observe_packet(&packet[..len]).unwrap().unwrap()
        };
        let first = observe(&tx);
        control
            .state
            .lock()
            .unwrap()
            .observed_fallback
            .as_mut()
            .unwrap()
            .last_seen -= Duration::from_secs(30);
        assert!(observe(&tx).last_seen >= first.last_seen);
        let mut state = control.state.lock().unwrap();
        assert_eq!(
            state.observed_fallback.as_ref().unwrap().last_seen,
            state.rx_lanes[0].last_seen
        );
        state.observed_fallback.as_mut().unwrap().last_seen -= DISCOVERY_STALE_AFTER;
        drop(state);
        assert!(control.selected_stream().is_none());
        assert!(control.state.lock().unwrap().rx_groups().is_empty());
        tx.dst_ip = Ipv4Addr::new(239, 69, 1, 7);
        assert_eq!(observe(&tx).stream.dst_addr, tx.dst_ip);
    }

    #[test]
    fn jitter_uses_arrival_spacing_and_resets_on_ssrc_change() {
        let mut health = RtpHealth::default();
        let now = Instant::now();
        let mut bytes = [0; rtp::FIXED_HEADER_LEN];
        bytes[0] = 0x80;
        let mut header = rtp::parse(&bytes).unwrap().header;
        header.timestamp = u32::MAX - 47;
        health.observe(header, now, 48, 48_000);
        header.timestamp = 0;
        header.sequence_number += 1;
        health.observe(header, now + Duration::from_millis(2), 48, 48_000);
        assert!((health.jitter_samples - 3.0).abs() < 1e-9);
        assert_eq!(health.timestamp_jump_count, 0);
        header.ssrc += 1;
        health.observe(header, now + Duration::from_millis(3), 48, 48_000);
        assert_eq!(health.jitter_samples, 0.0);
        assert_eq!(health.sequence_reset_count, 0);
    }

    #[test]
    fn auto_selects_discovery_before_observed_rtp() {
        let control = Control::new(config());
        let sap = AudioStream::new(
            "SAP Line",
            Ipv4Addr::new(192, 168, 1, 20),
            Ipv4Addr::new(239, 69, 0, 30),
        );
        control.register_discovered(sap.clone(), sap.origin_addr, DiscoverySource::Sap);
        let selected = control.selected_stream().unwrap();
        assert_eq!(selected.session_name, "SAP Line");
        assert_eq!(control.snapshot().discovery_source, DiscoverySource::Sap);
    }

    #[test]
    fn merges_registry_sources_by_multicast_flow() {
        let control = Control::new(config());
        let mut stream = AudioStream::new(
            "SAP Line",
            Ipv4Addr::new(192, 168, 1, 20),
            Ipv4Addr::new(239, 69, 0, 30),
        );
        control.register_discovered(stream.clone(), stream.origin_addr, DiscoverySource::Sap);
        stream.session_name = "mDNS Line".into();
        control.register_discovered(
            stream.clone(),
            stream.origin_addr,
            DiscoverySource::MdnsRtsp,
        );
        let streams = control.discovered_streams();
        assert_eq!(streams.len(), 1);
        assert_eq!(
            streams[0].discovery_sources,
            DiscoverySource::Sap.bits() | DiscoverySource::MdnsRtsp.bits()
        );
    }

    #[test]
    fn sap_delete_matches_sender_and_origin_and_keeps_mdns() {
        let control = Control::new(config());
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let mut stream = AudioStream::new("Peer", peer, Ipv4Addr::new(239, 69, 1, 1));
        control.register_discovered(stream.clone(), peer, DiscoverySource::MdnsRtsp);
        let receive = |packet| handle_sap_packet(&control.state, packet, config().interface_ip);
        let first = stream.to_sdp();
        receive(SapPacket::announce(peer, &first));
        stream.session_id = 42;
        let second = stream.to_sdp().replace("o=-", "o=alice");
        receive(SapPacket::announce(peer, &second));
        receive(SapPacket::delete(peer, first));
        receive(SapPacket::delete(Ipv4Addr::LOCALHOST, &second));
        receive(SapPacket::delete(peer, stream.to_sdp()));
        assert_eq!(control.selected_stream().unwrap().stream.session_id, 42);
        assert_eq!(control.snapshot().discovery_source, DiscoverySource::Sap);
        let delete = SapPacket::delete(peer, second);
        assert_eq!(delete.sdp, "o=alice 42 0 IN IP4 192.168.1.20\r\n");
        receive(SapPacket::decode(&delete.encode()).unwrap());
        assert_eq!(
            control.snapshot().discovery_source,
            DiscoverySource::MdnsRtsp
        );
        assert_eq!(control.selected_stream().unwrap().stream.session_id, 0);
    }

    #[test]
    fn newer_sap_version_replaces_the_older_one() {
        let control = Control::new(config());
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let mut stream = AudioStream::new("Peer", peer, Ipv4Addr::new(239, 69, 1, 1));
        stream.session_id = 7;
        let receive = |packet| handle_sap_packet(&control.state, packet, config().interface_ip);
        receive(SapPacket::announce(peer, stream.to_sdp()));
        // The peer moved its group. The Delete for version 0 was lost.
        stream.session_version = 1;
        stream.dst_addr = Ipv4Addr::new(239, 69, 1, 2);
        receive(SapPacket::announce(peer, stream.to_sdp()));
        assert_eq!(control.snapshot().discovered_count, 1);
        assert_eq!(
            control.selected_stream().unwrap().stream.dst_addr,
            stream.dst_addr
        );
    }

    #[test]
    fn sap_version_bump_leaves_other_sessions_of_the_sender() {
        let control = Control::new(config());
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let receive = |packet| handle_sap_packet(&control.state, packet, config().interface_ip);
        // Some senders reuse one `o=` identity for every stream.
        let mut first = AudioStream::new("First", peer, Ipv4Addr::new(239, 69, 1, 1));
        let mut second = AudioStream::new("Second", peer, Ipv4Addr::new(239, 69, 1, 2));
        receive(SapPacket::announce(peer, first.to_sdp()));
        second.session_version = 1;
        receive(SapPacket::announce(peer, second.to_sdp()));
        assert_eq!(control.snapshot().discovered_count, 2);
        // Another user name is another session.
        first.session_version = 2;
        first.dst_addr = Ipv4Addr::new(239, 69, 1, 3);
        receive(SapPacket::announce(
            peer,
            first.to_sdp().replace("o=-", "o=alice"),
        ));
        assert_eq!(control.snapshot().discovered_count, 3);
    }

    struct Described(Mutex<Vec<AudioStream>>);

    impl Sessions for Described {
        fn describe(&self, target: &SessionTarget) -> Option<String> {
            let SessionTarget::ByName(name) = target else {
                return None;
            };
            let streams = self.0.lock().unwrap();
            let stream = streams.iter().find(|stream| stream.session_name == *name)?;
            Some(stream.to_sdp())
        }
    }

    /// A local RTSP server that describes each stream under its name.
    fn describing_server(
        streams: Vec<AudioStream>,
    ) -> (Arc<Described>, u16, Arc<AtomicBool>, JoinHandle<()>) {
        let sessions = Arc::new(Described(Mutex::new(streams)));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let server = thread::spawn({
            let (sessions, stop) = (sessions.clone(), stop.clone());
            move || rtsp::serve_until(listener, sessions, stop)
        });
        (sessions, port, stop, server)
    }

    fn found(name: &str, port: u16) -> BrowseEvent {
        BrowseEvent::Found(crate::mdns::DiscoveredService {
            instance: name.into(),
            fullname: format!("{name}._ravenna_session._sub._rtsp._tcp.local."),
            hosts: vec![Ipv4Addr::LOCALHOST],
            port,
        })
    }

    #[test]
    fn mdns_services_are_described_again_until_removed() {
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let groups = [1, 2, 3].map(|last| Ipv4Addr::new(239, 69, 1, last));
        let (sessions, port, stop, server) = describing_server(vec![
            AudioStream::new("Peer", peer, groups[0]),
            AudioStream::new("Zed", peer, groups[2]),
        ]);
        let control = Control::new(config());
        let (events, browse) = std::sync::mpsc::channel();
        let follower = thread::spawn({
            let (state, stop) = (Arc::clone(&control.state), stop.clone());
            let refresh = Duration::from_millis(50);
            move || follow_mdns_services(&browse, &state, &stop, config().interface_ip, refresh)
        });
        // `busy` runs on every poll while the selection is awaited.
        let selected = |expected: &[Ipv4Addr], busy: &dyn Fn()| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while control.state.lock().unwrap().rx_groups() != expected {
                assert!(Instant::now() < deadline, "no selection of {expected:?}");
                busy();
                thread::sleep(Duration::from_millis(5));
            }
        };
        events.send(found("Peer", port)).unwrap();
        selected(&groups[..1], &|| {});
        // The peer moves its group. No new Found event arrives for it, and
        // repeated Found events of another service must not delay the refresh.
        sessions.0.lock().unwrap()[0].dst_addr = groups[1];
        selected(&groups[1..2], &|| events.send(found("Zed", port)).unwrap());
        for name in ["Peer", "Zed"] {
            let fullname = format!("{name}._ravenna_session._sub._rtsp._tcp.local.");
            events.send(BrowseEvent::Removed { fullname }).unwrap();
        }
        selected(&[], &|| {});
        thread::sleep(Duration::from_millis(200));
        selected(&[], &|| {});
        stop.store(true, Ordering::Relaxed);
        follower.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn an_unchanged_mdns_description_is_not_stored_again() {
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let stream = AudioStream::new("Peer", peer, Ipv4Addr::new(239, 69, 1, 1));
        let (_, port, stop, server) = describing_server(vec![stream.clone()]);
        let url = format!("rtsp://127.0.0.1:{port}/by-name/Peer");
        let control = Control::new(config());
        describe_mdns_service(&control.state, "peer", &url);
        control.register_discovered(stream, peer, DiscoverySource::Sap);
        describe_mdns_service(&control.state, "peer", &url);
        // The SAP record is still the newest record of the flow.
        assert!(matches!(
            control.state.lock().unwrap().announcements[..],
            [(Announcement::Mdns(_), _), (Announcement::Sap { .. }, _)]
        ));
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn session_identity_needs_all_six_origin_fields() {
        let identity = session_identity("o=- 1 7 IN IP4 192.168.1.20");
        assert_eq!(identity, Some(["-", "1", "IN", "IP4", "192.168.1.20"]));
        assert_eq!(identity, session_identity("o=- 1 8 IN IP4 192.168.1.20\r"));
        // An empty field keeps its position.
        assert_ne!(
            session_identity("o=- 1  IN IP4 192.168.1.20"),
            session_identity("o=-  1 IN IP4 192.168.1.20")
        );
        assert_eq!(session_identity("o=- 1 7"), None);
    }

    #[test]
    fn an_mdns_record_does_not_split_a_sap_announced_set() {
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let control = Control::new(split_config(config().interface_ip, 64, 32));
        // The SDP origin does not name the address that sends SAP and RTP.
        let first = lane_stream("Peer 1-32", Ipv4Addr::UNSPECIFIED, [239, 69, 1, 1], 32);
        let second = lane_stream("Peer 33-64", Ipv4Addr::UNSPECIFIED, [239, 69, 1, 2], 32);
        for stream in [&first, &second] {
            control.register_discovered(stream.clone(), peer, DiscoverySource::Sap);
        }
        let mut state = control.state.lock().unwrap();
        // mDNS describes one lane before the other.
        state.upsert(first, Announcement::Mdns("first".into()));
        assert_eq!(state.rx_lanes.len(), 2);
        assert!(state.rx_lanes.iter().all(|lane| lane.source_ip == peer));
    }

    #[test]
    fn mdns_lifetime_follows_fullname_independently_of_sap() {
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let mut state = State::new(&config());
        let id = Announcement::Mdns("peer._rtsp._tcp.local.".into());
        let mut stream = AudioStream::new("Peer", peer, Ipv4Addr::new(239, 69, 1, 1));
        state.upsert(stream.clone(), id.clone());
        state.upsert(
            stream.clone(),
            Announcement::Sap {
                source: peer,
                origin: "o=- 0 0 IN IP4 192.168.1.20".into(),
            },
        );
        state.expire(Instant::now() + DISCOVERY_STALE_AFTER);
        assert_eq!(
            state.rx_lanes[0].discovery_sources,
            DiscoverySource::MdnsRtsp.bits()
        );
        stream.dst_addr = Ipv4Addr::new(239, 69, 1, 2);
        state.upsert(stream.clone(), id.clone());
        assert_eq!(state.snapshot().discovered_count, 1);
        assert_eq!(state.rx_groups(), [stream.dst_addr]);
        state.remove(&id);
        assert!(state.rx_lanes.is_empty());
    }

    fn config_96k() -> ControlConfig {
        let mut config = config();
        config.tx_stream.sample_rate = SampleRate::Hz96000;
        config.tx_stream.fit_to_mtu(1500).unwrap();
        config
    }

    #[test]
    fn mtu_selection_scales_frames_with_sample_rate() {
        let at_96k = |channels| {
            select_samples_per_packet(1500, Encoding::L24, channels, SampleRate::Hz96000)
        };
        assert_eq!(at_96k(2).unwrap(), 96);
        assert_eq!(at_96k(8).unwrap(), 12);
        assert_eq!(at_96k(32).unwrap(), 12);
        assert!(matches!(at_96k(64), Err(ControlError::MtuTooSmall { .. })));
        for rate in [SampleRate::Hz48000, SampleRate::Hz96000] {
            assert!(matches!(
                select_samples_per_packet(1500, Encoding::L24, 128, rate),
                Err(ControlError::MtuTooSmall { .. })
            ));
        }
    }

    #[test]
    fn packet_info_and_tx_sdp_carry_96k() {
        let config = config_96k();
        let tx = config.tx_stream;
        let input = vec![0.25; tx.samples_per_packet as usize * 2];
        let mut packet = vec![0; 2048];
        let (len, info) = encode_packet(&tx, &input, 96, &mut packet).unwrap();
        assert_eq!(info.sample_rate, 96_000);
        let mut output = vec![0.0; input.len()];
        let info = decode_packet(&tx, &packet[..len], &mut output).unwrap();
        assert_eq!((info.sample_rate, info.frame_count), (96_000, 96));

        let sdp = Control::new(config).state.lock().unwrap().local_sdps[0].clone();
        assert!(sdp.contains("L24/96000/2\r\n"), "{sdp}");
        assert!(sdp.contains("a=ptime:1\r\n"), "{sdp}");
    }

    #[test]
    fn selection_skips_announced_streams_at_another_rate() {
        let control = Control::new(config_96k());
        let mut stream = AudioStream::new(
            "48k Line",
            Ipv4Addr::new(192, 168, 1, 20),
            control.snapshot().tx_stream.dst_ip,
        );
        control.register_discovered(stream.clone(), stream.origin_addr, DiscoverySource::Sap);
        assert!(control.selected_stream().is_none());
        assert_eq!(control.discovered_streams().len(), 1);
        assert_ne!(control.snapshot().tx_stream.dst_ip, stream.dst_addr);

        // RTP on the announced 48 kHz flow is not an observed fallback.
        let mut tx = StreamConfig::default_tx([2, 0, 0, 0, 0, 2], stream.origin_addr, 2);
        tx.dst_ip = stream.dst_addr;
        let mut packet = [0; 1500];
        let (len, _) = encode_packet(&tx, &[0.0; 96], 48, &mut packet).unwrap();
        assert!(matches!(
            control.observe_packet(&packet[..len]),
            Err(ControlError::StreamMismatch)
        ));
        assert!(control.selected_stream().is_none());

        stream.session_name = "96k Line".into();
        stream.dst_addr = Ipv4Addr::new(239, 69, 0, 31);
        stream.sample_rate = 96_000;
        control.register_discovered(stream.clone(), stream.origin_addr, DiscoverySource::Sap);
        assert_eq!(control.selected_stream().unwrap().session_name, "96k Line");
    }

    #[test]
    fn observed_fallback_uses_configured_rate() {
        let control = Control::new(config_96k());
        let mut tx = config_96k().tx_stream;
        tx.src_ip = Ipv4Addr::new(192, 168, 1, 20);
        let mut packet = [0; 1500];
        let (len, _) = encode_packet(&tx, &[0.0; 192], 96, &mut packet).unwrap();
        let observed = control.observe_packet(&packet[..len]).unwrap().unwrap();
        assert_eq!(observed.stream.sample_rate, 96_000);
        assert_eq!(observed.stream.channels, 2);
        assert_eq!(observed.stream.samples_per_packet(), 96);
        assert_eq!(
            observed.stream_config([0; 6]).sample_rate,
            SampleRate::Hz96000
        );

        // A later announcement for the same flow replaces the RTP guess.
        let mut announced = observed.stream.clone();
        announced.session_name = "Announced".into();
        control.register_discovered(announced, tx.src_ip, DiscoverySource::Sap);
        assert_eq!(control.discovered_streams().len(), 1);
        assert_eq!(control.snapshot().discovery_source, DiscoverySource::Sap);
    }

    #[test]
    fn tx_multicast_conflict_increments_last_octet() {
        let control = Control::new(config());
        let stream = AudioStream::new(
            "Conflict",
            Ipv4Addr::new(192, 168, 1, 20),
            crate::DEFAULT_MULTICAST_IP,
        );
        control.register_discovered(stream, Ipv4Addr::new(192, 168, 1, 20), DiscoverySource::Sap);
        assert_eq!(
            control.snapshot().tx_stream.dst_ip,
            Ipv4Addr::new(239, 69, 0, 3)
        );
    }

    fn split_config(ip: Ipv4Addr, total: u8, width: u8) -> ControlConfig {
        let mut config = ControlConfig::new(ip, [0x02, 0x4f, 0x53, 0x43, 0, ip.octets()[3]], total);
        config.tx_stream = StreamConfig::default_tx(config.interface_mac, ip, width);
        config.tx_stream.sequence_number = 77;
        config.tx_stream.timestamp = 123_456;
        config.tx_stream.fit_to_mtu(1500).unwrap();
        config
    }

    fn lane_stream(name: &str, source: Ipv4Addr, group: [u8; 4], channels: u8) -> AudioStream {
        let mut stream = AudioStream::new(name, source, Ipv4Addr::from(group));
        stream.channels = channels;
        stream.ptime_ms = 0.125;
        stream
    }

    #[test]
    fn lane_count_splits_only_into_two_or_four_equal_flows() {
        for (total, width, lanes) in [
            (128, 32, 4),
            (128, 64, 2),
            (64, 16, 4),
            (64, 64, 1),
            (64, 24, 1),
            (64, 8, 1),
            (2, 2, 1),
            (2, 0, 1),
        ] {
            assert_eq!(lane_count(total, width), lanes, "{total}/{width}");
        }
        // A single flow keeps its historical SAP/RTSP identity.
        let control = Control::new(config());
        assert_eq!(control.tx_streams().len(), 1);
        let sdp = control.state.lock().unwrap().local_sdps[0].clone();
        assert!(sdp.contains("s=OpenSoundcard AES67 TX\r\n"), "{sdp}");
        assert!(sdp.starts_with("v=0\r\no=- 0 0 IN IP4"), "{sdp}");
    }

    #[test]
    fn tx_lanes_are_ordered_unique_and_synchronised() {
        let control = Control::new(split_config(Ipv4Addr::new(192, 168, 1, 10), 64, 16));
        let lanes = control.tx_streams();
        let groups: Vec<_> = lanes.iter().map(|tx| tx.dst_ip.octets()[3]).collect();
        assert_eq!(groups, [2, 3, 4, 5]);
        for (index, tx) in lanes.iter().enumerate() {
            assert_eq!(tx.channel_count, 16);
            assert_eq!(tx.samples_per_packet, 6);
            assert_eq!((tx.sequence_number, tx.timestamp), (77, 123_456));
            assert_eq!(tx.ssrc, lanes[0].ssrc.wrapping_add(index as u32));
        }
        let sdps = control.state.lock().unwrap().local_sdps.clone();
        assert!(sdps[0].contains("s=OpenSoundcard AES67 TX 1-16\r\n"));
        assert!(sdps[3].contains("s=OpenSoundcard AES67 TX 49-64\r\n"));
        assert!(sdps[3].contains("a=ptime:0.125\r\n"));
        let mut hashes: Vec<_> = sdps
            .iter()
            .map(|sdp| crate::sap::origin_hash(sdp))
            .collect();
        hashes.sort_unstable();
        hashes.dedup();
        assert_eq!(hashes.len(), 4);
        let session = LocalSessions {
            state: Arc::clone(&control.state),
            names: tx_session_names(&lanes),
        };
        let by_name = SessionTarget::ByName("OpenSoundcard AES67 TX 17-32".into());
        assert_eq!(session.describe(&by_name), Some(sdps[1].clone()));
        assert_eq!(
            session.describe(&SessionTarget::ById(3)),
            Some(sdps[3].clone())
        );
        assert_eq!(session.describe(&SessionTarget::ById(4)), None);
    }

    #[test]
    fn tx_conflict_moves_only_the_colliding_lane_and_retires_its_sdp() {
        let control = Control::new(split_config(Ipv4Addr::new(192, 168, 1, 10), 64, 16));
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let mut announced = control.state.lock().unwrap().local_sdps.clone();
        let previous = announced[1].clone();
        control.register_discovered(
            AudioStream::new("Peer", peer, Ipv4Addr::new(239, 69, 0, 3)),
            peer,
            DiscoverySource::Sap,
        );
        let groups: Vec<_> = control
            .tx_streams()
            .iter()
            .map(|tx| tx.dst_ip.octets()[3])
            .collect();
        assert_eq!(groups, [2, 6, 4, 5]);
        let state = control.state.lock().unwrap();
        let (retired, pending) = state.sap_updates(&mut announced, false);
        assert_eq!(retired, [previous]);
        assert_eq!(pending, [state.local_sdps[1].clone()]);
        assert_eq!(announced.len(), 3);
        assert!(state.local_sdps[1].contains("c=IN IP4 239.69.0.6/32"));
    }

    #[test]
    fn rx_prefers_a_complete_set_from_one_source_in_channel_order() {
        let control = Control::new(split_config(Ipv4Addr::new(192, 168, 1, 10), 64, 16));
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let low = Ipv4Addr::new(192, 168, 1, 5);
        for (name, last) in [
            ("Peer 33-48", 13),
            ("Peer 1-16", 11),
            ("Peer 49-64", 14),
            ("Peer 17-32", 12),
        ] {
            control.register_discovered(
                lane_stream(name, peer, [239, 69, 1, last], 16),
                peer,
                DiscoverySource::Sap,
            );
        }
        // Partial set from a lower address and a wrong-width flow from the peer.
        for (name, last) in [("Low 1-16", 21), ("Low 17-32", 22)] {
            control.register_discovered(
                lane_stream(name, low, [239, 69, 1, last], 16),
                low,
                DiscoverySource::Sap,
            );
        }
        control.register_discovered(
            lane_stream("Peer 1-8", peer, [239, 69, 1, 30], 8),
            peer,
            DiscoverySource::Sap,
        );

        let names: Vec<_> = control
            .selected_lanes()
            .into_iter()
            .map(|lane| lane.session_name)
            .collect();
        assert_eq!(
            names,
            ["Peer 1-16", "Peer 17-32", "Peer 33-48", "Peer 49-64"]
        );
        assert_eq!(control.snapshot().selected_lane_count, 4);
        assert_eq!(control.selected_stream().unwrap().session_name, "Peer 1-16");
    }

    #[test]
    fn latest_named_range_wins_without_filling_a_gap() {
        let control = Control::new(split_config(config().interface_ip, 64, 32));
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        for last in [1, 2] {
            control.register_discovered(
                lane_stream("Peer 1-32", peer, [239, 69, 1, last], 32),
                peer,
                DiscoverySource::Sap,
            );
        }
        assert!(control.selected_lanes().is_empty());
        control.register_discovered(
            lane_stream("Peer 33-64", peer, [239, 69, 1, 3], 32),
            peer,
            DiscoverySource::Sap,
        );
        assert_eq!(
            control.state.lock().unwrap().rx_groups(),
            [Ipv4Addr::new(239, 69, 1, 2), Ipv4Addr::new(239, 69, 1, 3)]
        );
    }

    #[test]
    fn split_mdns_uses_sdp_or_learns_one_media_source_for_the_set() {
        let media = Ipv4Addr::new(192, 168, 1, 20);
        let server = Ipv4Addr::new(192, 168, 1, 30);
        for origin in [media, Ipv4Addr::UNSPECIFIED] {
            let control = Control::new(split_config(config().interface_ip, 64, 32));
            let first = lane_stream("Peer 1-32", origin, [239, 69, 1, 1], 32);
            let second = lane_stream("Peer 33-64", origin, [239, 69, 1, 2], 32);
            for stream in [&first, &second] {
                control.register_discovered(stream.clone(), server, DiscoverySource::MdnsRtsp);
            }
            let observe = |stream: &AudioStream, source| {
                let mut tx = StreamConfig::from_audio_stream(stream, [2; 6], 42);
                tx.src_ip = source;
                let mut packet = [0; 1500];
                let (len, _) = encode_packet(&tx, &[0.0; 192], 6, &mut packet).unwrap();
                control.observe_lane(&packet[..len])
            };
            assert_eq!(observe(&second, media).unwrap().unwrap().0, 1);
            control.register_discovered(first.clone(), server, DiscoverySource::MdnsRtsp);
            assert!(matches!(
                observe(&first, server),
                Err(ControlError::StreamMismatch)
            ));
            assert_eq!(observe(&first, media).unwrap().unwrap().0, 0);
            assert!(control
                .selected_lanes()
                .iter()
                .all(|lane| lane.source_ip == media));
        }
    }

    #[test]
    fn rx_falls_back_to_one_narrow_flow_without_a_matching_set() {
        let control = Control::new(split_config(Ipv4Addr::new(192, 168, 1, 10), 64, 32));
        let peer = Ipv4Addr::new(192, 168, 1, 20);
        let mut wide = AudioStream::new("Wide", peer, Ipv4Addr::new(239, 69, 1, 1));
        wide.channels = 64;
        control.register_discovered(wide, peer, DiscoverySource::Sap);
        assert!(control.selected_lanes().is_empty());
        let mut narrow = AudioStream::new("Narrow", peer, Ipv4Addr::new(239, 69, 1, 2));
        narrow.channels = 8;
        control.register_discovered(narrow, peer, DiscoverySource::Sap);
        let lanes = control.selected_lanes();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].session_name, "Narrow");
    }

    #[test]
    fn two_opensoundcards_exchange_lanes() {
        let a_ip = Ipv4Addr::new(192, 168, 1, 20);
        let b_ip = Ipv4Addr::new(192, 168, 1, 10);
        let a = Control::new(split_config(a_ip, 64, 32));
        let b = Control::new(split_config(b_ip, 64, 32));
        let a_sdps = a.state.lock().unwrap().local_sdps.clone();
        let b_sdps = b.state.lock().unwrap().local_sdps.clone();
        for sdp in b_sdps {
            a.register_discovered(
                AudioStream::from_sdp(&sdp).unwrap(),
                b_ip,
                DiscoverySource::Sap,
            );
        }
        assert_eq!(a.state.lock().unwrap().local_sdps, a_sdps);
        for (index, sdp) in a_sdps.iter().rev().enumerate() {
            b.register_discovered(
                AudioStream::from_sdp(sdp).unwrap(),
                a_ip,
                DiscoverySource::Sap,
            );
            if index == 0 {
                assert!(b.selected_lanes().is_empty(), "waiting for channels 1-32");
            }
        }
        let a_tx = a.tx_streams();
        let lanes = b.selected_lanes();
        assert_eq!(lanes.len(), 2);
        for (lane, tx) in lanes.iter().zip(&a_tx) {
            assert_eq!(lane.stream.dst_addr, tx.dst_ip);
            assert_eq!(
                lane.stream_config([0; 6]).samples_per_packet,
                tx.samples_per_packet
            );
        }
        // B moved its own lanes off the groups A announced.
        assert!(b
            .tx_streams()
            .iter()
            .all(|tx| a_tx.iter().all(|peer| peer.dst_ip != tx.dst_ip)));

        let mut packet = [0; 1500];
        let mut frame = |tx: &StreamConfig| {
            let frames = tx.samples_per_packet as usize;
            let input = vec![0.0; frames * tx.channel_count as usize];
            let (len, _) = encode_packet(tx, &input, frames, &mut packet).unwrap();
            packet[..len].to_vec()
        };
        let lane1 = frame(&a_tx[1]);
        assert_eq!(b.observe_lane(&frame(&a_tx[0])).unwrap().unwrap().0, 0);
        assert_eq!(b.observe_lane(&lane1).unwrap().unwrap().0, 1);
        // The single-flow API stays on lane 0.
        assert!(matches!(
            b.observe_packet(&lane1),
            Err(ControlError::StreamMismatch)
        ));

        let mut skipped = a_tx[1];
        skipped.sequence_number = a_tx[1].sequence_number.wrapping_add(2);
        skipped.timestamp = a_tx[1].timestamp.wrapping_add(2 * 6);
        b.observe_lane(&frame(&skipped)).unwrap();
        assert_eq!(b.snapshot().rtp_loss_count, 1);
        b.observe_lane(&frame(&skipped)).unwrap();
        let before = b.snapshot();
        assert_eq!(before.rtp_sequence_reset_count, 1);
        assert_eq!(before.rtp_timestamp_jump_count, 2);

        let mut own = b.tx_streams()[0];
        own.dst_ip = a_tx[0].dst_ip;
        assert!(matches!(
            b.observe_lane(&frame(&own)),
            Err(ControlError::StreamMismatch)
        ));
        let mut stranger = a_tx[0];
        stranger.dst_ip = Ipv4Addr::new(239, 69, 9, 9);
        assert!(matches!(
            b.observe_lane(&frame(&stranger)),
            Err(ControlError::StreamMismatch)
        ));

        handle_sap_packet(&b.state, SapPacket::delete(a_ip, &a_sdps[1]), b_ip);
        let after = b.snapshot();
        assert_eq!(after.selected_lane_count, 0);
        assert_eq!(after.rtp_loss_count, before.rtp_loss_count);
        assert_eq!(
            after.rtp_sequence_reset_count,
            before.rtp_sequence_reset_count
        );
        assert_eq!(
            after.rtp_timestamp_jump_count,
            before.rtp_timestamp_jump_count
        );
        assert_eq!(after.rtp_jitter_samples, 0.0);
    }
}
