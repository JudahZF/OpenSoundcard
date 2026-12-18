use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::{ptr, slice};

use opensoundcard_aes67::{
    self as aes67,
    control::{self as aes67_control, ControlConfig, DiscoveredStream, PacketInfo, StreamConfig},
    packet, pcm,
    pcm::Encoding,
    rtp,
};
use opensoundcard_allen_heath::{
    self as allen_heath, stagebox_identity, FrameInfo, ProtocolError, TxConfig,
    FLAG_TRAILER_2_BYTES, FLAG_VLAN_TAGGED,
};

use crate::aes67_audio::{OscAes67PlayoutStats, Session};
use crate::ring::SpscPcmRing;
use crate::status::{OscProtocolProfile, OscStatusSnapshot, OscStreamState};

/// Result code for protocol FFI helpers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OscProtocolResult {
    Ok = 0,
    UnsupportedProfile = 1,
    FrameTooShort = 2,
    NonBroadcastDestination = 3,
    UnsupportedFrameShape = 4,
    OutputBufferTooSmall = 5,
    InvalidArgument = 6,
}

/// Packet metadata returned from a protocol decode.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OscProtocolFrameInfo {
    pub profile: OscProtocolProfile,
    pub sample_rate: u32,
    pub channel_count: u32,
    pub frame_len: u32,
    pub ethertype: u16,
    pub vlan_tci: u16,
    pub flags: u32,
    pub sequence: u32,
}

/// Packet metadata and Ethernet envelope used for protocol encode.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OscProtocolTxConfig {
    pub struct_size: u32,
    pub profile: u32,
    pub channel_count: u32,
    pub src_mac: [u8; 6],
    pub dst_mac: [u8; 6],
    pub ethertype: u16,
    pub vlan_tci: u16,
    pub flags: u32,
    pub sequence: u32,
}

/// Static metadata for one experimental stagebox identity variant.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OscStageboxIdentityVariant {
    pub struct_size: u32,
    pub id: u32,
    pub ethertype: u32,
    pub stream_type: u32,
    pub frame_len: u32,
    pub packet_rate: f64,
    pub name: *const u8,
    pub name_len: usize,
    pub note: *const u8,
    pub note_len: usize,
}

/// Metadata returned when an Ethernet frame matches a console response.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OscStageboxConsoleResponse {
    pub struct_size: u32,
    pub src_mac: [u8; 6],
    pub known_avantis_mac: u8,
    pub allen_heath_oui: u8,
}

/// AES67 PCM encoding used in RTP payloads.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OscAes67Encoding {
    L16 = 16,
    L24 = 24,
    L32 = 32,
}

/// AES67 stream endpoint and RTP packet state.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OscAes67StreamConfig {
    pub struct_size: u32,
    pub encoding: u32,
    pub channel_count: u32,
    pub samples_per_packet: u32,
    pub payload_type: u32,
    pub ssrc: u32,
    pub sequence: u32,
    pub timestamp: u32,
    pub src_ip: u32,
    pub dst_ip: u32,
    pub src_port: u16,
    pub dst_port: u16,
    pub vlan_tci: u16,
    pub flags: u16,
    pub ttl: u8,
    pub src_mac: [u8; 6],
    pub reserved: u8,
}

/// Metadata returned by AES67 packet encode/decode.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OscAes67PacketInfo {
    pub sample_rate: u32,
    pub channel_count: u32,
    pub frame_count: u32,
    pub encoding: OscAes67Encoding,
    pub payload_type: u32,
    pub sequence: u32,
    pub timestamp: u32,
    pub ssrc: u32,
    pub src_ip: u32,
    pub dst_ip: u32,
    pub src_port: u16,
    pub dst_port: u16,
    pub packet_len: usize,
    pub rtp_payload_len: usize,
}

/// AES67 control-plane creation settings.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OscAes67ControlConfig {
    pub struct_size: u32,
    pub interface_ip: u32,
    pub interface_mac: [u8; 6],
    pub channel_count: u32,
    pub flags: u32,
    pub rtsp_port: u16,
    pub tx_stream: OscAes67StreamConfig,
}

/// Point-in-time AES67 discovery/PTP/RTP status.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OscAes67ControlSnapshot {
    pub struct_size: u32,
    pub running: u32,
    pub selected: u32,
    pub discovered_count: u32,
    pub discovery_source: u32,
    pub sap_state: u32,
    pub mdns_state: u32,
    pub rtsp_state: u32,
    pub ptp_domain: u32,
    pub ptp_grandmaster_identity: [u8; 8],
    pub ptp_announce_count: u64,
    pub ptp_sync_count: u64,
    pub rtp_loss_count: u64,
    pub rtp_sequence_reset_count: u64,
    pub rtp_timestamp_jump_count: u64,
    pub rtp_jitter_samples: f64,
    pub tx_multicast_ip: u32,
    pub tx_port: u16,
    pub selected_stream_count: u8,
    pub reserved: [u8; 5],
}

/// Fixed-size discovered stream record for C ABI callers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OscAes67DiscoveredStream {
    pub session_name: [u8; 64],
    pub source_ip: u32,
    pub dst_ip: u32,
    pub dst_port: u16,
    pub payload_type: u32,
    pub encoding: OscAes67Encoding,
    pub sample_rate: u32,
    pub channel_count: u32,
    pub samples_per_packet: u32,
    pub discovery_sources: u32,
    pub ptp_domain: u32,
    pub ptp_grandmaster_identity: [u8; 8],
    pub ssrc: u32,
    pub last_seen_ms: u64,
}

pub const OSC_AES67_STREAM_FLAG_VLAN_TAGGED: u16 = 1 << 0;
/// Use a 96 kHz RTP clock. Streams without this flag use 48 kHz.
pub const OSC_AES67_STREAM_FLAG_96_KHZ: u16 = 1 << 1;
pub const OSC_AES67_CONTROL_FLAG_ENABLE_SAP: u32 = 1 << 0;
pub const OSC_AES67_CONTROL_FLAG_ENABLE_MDNS: u32 = 1 << 1;
pub const OSC_AES67_CONTROL_FLAG_ENABLE_RTSP: u32 = 1 << 2;
pub const OSC_ABI_VERSION: u32 = 1;

struct OscEngine {
    ring: SpscPcmRing,
    state: AtomicI32,
    sample_rate: f64,
    packet_count: AtomicU64,
    decoded_frame_count: AtomicU64,
    last_error_code: AtomicI32,
}

impl OscEngine {
    fn new(channel_count: usize, capacity_frames: usize, sample_rate: f64) -> Self {
        Self {
            ring: SpscPcmRing::new(channel_count, capacity_frames),
            state: AtomicI32::new(OscStreamState::Stopped as i32),
            sample_rate,
            packet_count: AtomicU64::new(0),
            decoded_frame_count: AtomicU64::new(0),
            last_error_code: AtomicI32::new(0),
        }
    }

    fn status_snapshot(&self) -> OscStatusSnapshot {
        let read_index = self.ring.read_index();
        let write_index = self.ring.write_index();
        // The consumer and producer can both move between the two loads.
        let read_index =
            read_index.max(write_index.saturating_sub(self.ring.capacity_frames() as u64));
        OscStatusSnapshot {
            struct_size: std::mem::size_of::<OscStatusSnapshot>() as u32,
            state: stream_state(self.state.load(Ordering::Relaxed)),
            sample_rate: self.sample_rate,
            channel_count: self.ring.channel_count() as u32,
            capacity_frames: self.ring.capacity_frames() as u32,
            read_index,
            write_index,
            packet_count: self.packet_count.load(Ordering::Relaxed),
            decoded_frame_count: self.decoded_frame_count.load(Ordering::Relaxed),
            underrun_count: self.ring.underrun_count(),
            overrun_count: self.ring.overrun_count(),
            last_error_code: self.last_error_code.load(Ordering::Relaxed),
            protocol_profile: OscProtocolProfile::GigaAce,
            input_channel_count: self.ring.channel_count() as u32,
            output_channel_count: 0,
            tx_packet_count: 0,
            tx_underrun_count: 0,
        }
    }
}

fn stream_state(raw: i32) -> OscStreamState {
    match raw {
        1 => OscStreamState::Starting,
        2 => OscStreamState::Running,
        3 => OscStreamState::Underrun,
        4 => OscStreamState::Error,
        _ => OscStreamState::Stopped,
    }
}

fn engine_from_raw<'a>(engine: *mut c_void) -> Option<&'a OscEngine> {
    if engine.is_null() {
        return None;
    }

    Some(unsafe { &*(engine.cast::<OscEngine>()) })
}

fn sample_len(engine: &OscEngine, frame_count: u32) -> Option<usize> {
    (frame_count as usize).checked_mul(engine.ring.channel_count())
}

fn profile_to_protocol(profile: u32) -> Option<allen_heath::ProtocolProfile> {
    match profile {
        0 => Some(allen_heath::ProtocolProfile::GigaAce),
        1 => Some(allen_heath::ProtocolProfile::AceClassic),
        _ => None,
    }
}

fn frame_info_to_ffi(info: FrameInfo) -> OscProtocolFrameInfo {
    OscProtocolFrameInfo {
        profile: match info.profile {
            allen_heath::ProtocolProfile::GigaAce => OscProtocolProfile::GigaAce,
            allen_heath::ProtocolProfile::AceClassic => OscProtocolProfile::AceClassic,
        },
        sample_rate: info.sample_rate,
        channel_count: info.channel_count as u32,
        frame_len: info.frame_len as u32,
        ethertype: info.ethertype,
        vlan_tci: info.vlan_tci.unwrap_or(0),
        flags: info.flags,
        sequence: info.sequence,
    }
}

fn protocol_result(error: ProtocolError) -> OscProtocolResult {
    match error {
        ProtocolError::UnsupportedProfile => OscProtocolResult::UnsupportedProfile,
        ProtocolError::FrameTooShort => OscProtocolResult::FrameTooShort,
        ProtocolError::NonBroadcastDestination => OscProtocolResult::NonBroadcastDestination,
        ProtocolError::UnsupportedFrameShape => OscProtocolResult::UnsupportedFrameShape,
        ProtocolError::OutputBufferTooSmall => OscProtocolResult::OutputBufferTooSmall,
        ProtocolError::InvalidArgument => OscProtocolResult::InvalidArgument,
    }
}

fn aes67_result(error: aes67_control::ControlError) -> OscProtocolResult {
    match error {
        aes67_control::ControlError::Packet(packet::PacketError::TooShort(_))
        | aes67_control::ControlError::Rtp(rtp::RtpError::TooShort(_)) => {
            OscProtocolResult::FrameTooShort
        }
        aes67_control::ControlError::Pcm(pcm::PcmError::OutputTooShort { .. })
        | aes67_control::ControlError::Packet(packet::PacketError::OutputTooSmall)
        | aes67_control::ControlError::Rtp(rtp::RtpError::OutputTooSmall) => {
            OscProtocolResult::OutputBufferTooSmall
        }
        aes67_control::ControlError::StreamMismatch
        | aes67_control::ControlError::Unsupported
        | aes67_control::ControlError::MtuTooSmall { .. }
        | aes67_control::ControlError::Packet(_)
        | aes67_control::ControlError::Rtp(_)
        | aes67_control::ControlError::Pcm(_) => OscProtocolResult::UnsupportedFrameShape,
    }
}

fn encoding_from_ffi(encoding: u32) -> Option<Encoding> {
    match encoding {
        16 => Some(Encoding::L16),
        24 => Some(Encoding::L24),
        32 => Some(Encoding::L32),
        _ => None,
    }
}

fn encoding_to_ffi(encoding: Encoding) -> OscAes67Encoding {
    match encoding {
        Encoding::L16 => OscAes67Encoding::L16,
        Encoding::L24 => OscAes67Encoding::L24,
        Encoding::L32 => OscAes67Encoding::L32,
    }
}

fn aes67_sample_rate(flags: u16) -> aes67::SampleRate {
    if flags & OSC_AES67_STREAM_FLAG_96_KHZ != 0 {
        aes67::SampleRate::Hz96000
    } else {
        aes67::SampleRate::Hz48000
    }
}

fn stream_config_from_ffi(config: &OscAes67StreamConfig) -> Option<StreamConfig> {
    if config.struct_size < std::mem::size_of::<OscAes67StreamConfig>() as u32
        || config.channel_count == 0
        || config.channel_count > aes67::MAX_CHANNELS as u32
        || config.samples_per_packet == 0
        || config.samples_per_packet > u16::MAX as u32
        || config.payload_type > 127
        || config.sequence > u16::MAX as u32
    {
        return None;
    }

    Some(StreamConfig {
        encoding: encoding_from_ffi(config.encoding)?,
        sample_rate: aes67_sample_rate(config.flags),
        channel_count: config.channel_count as u8,
        samples_per_packet: config.samples_per_packet as u16,
        payload_type: config.payload_type as u8,
        ssrc: config.ssrc,
        sequence_number: config.sequence as u16,
        timestamp: config.timestamp,
        src_mac: config.src_mac,
        src_ip: Ipv4Addr::from(config.src_ip),
        dst_ip: Ipv4Addr::from(config.dst_ip),
        src_port: config.src_port,
        dst_port: config.dst_port,
        vlan_tci: (config.flags & OSC_AES67_STREAM_FLAG_VLAN_TAGGED != 0)
            .then_some(config.vlan_tci),
        ttl: config.ttl.max(1),
    })
}

fn packet_info_to_ffi(info: PacketInfo) -> OscAes67PacketInfo {
    OscAes67PacketInfo {
        sample_rate: info.sample_rate,
        channel_count: info.channel_count as u32,
        frame_count: info.frame_count as u32,
        encoding: encoding_to_ffi(info.encoding),
        payload_type: info.payload_type as u32,
        sequence: info.sequence_number as u32,
        timestamp: info.timestamp,
        ssrc: info.ssrc,
        src_ip: u32::from(info.src_ip),
        dst_ip: u32::from(info.dst_ip),
        src_port: info.src_port,
        dst_port: info.dst_port,
        packet_len: info.packet_len,
        rtp_payload_len: info.rtp_payload_len,
    }
}

fn control_from_raw<'a>(control: *mut c_void) -> Option<&'a Mutex<Session>> {
    if control.is_null() {
        return None;
    }

    Some(unsafe { &*(control.cast::<Mutex<Session>>()) })
}

fn control_config_from_ffi(config: &OscAes67ControlConfig) -> Option<ControlConfig> {
    if config.struct_size < std::mem::size_of::<OscAes67ControlConfig>() as u32
        || config.channel_count == 0
        || config.channel_count > aes67::MAX_CHANNELS as u32
    {
        return None;
    }
    let mut control_config = ControlConfig::new(
        Ipv4Addr::from(config.interface_ip),
        config.interface_mac,
        config.channel_count as u8,
    );
    control_config.tx_stream = stream_config_from_ffi(&config.tx_stream)?;
    control_config.rtsp_port = if config.rtsp_port == 0 {
        8554
    } else {
        config.rtsp_port
    };
    control_config.enable_sap = config.flags & OSC_AES67_CONTROL_FLAG_ENABLE_SAP != 0;
    control_config.enable_mdns = config.flags & OSC_AES67_CONTROL_FLAG_ENABLE_MDNS != 0;
    control_config.enable_rtsp = config.flags & OSC_AES67_CONTROL_FLAG_ENABLE_RTSP != 0;
    Some(control_config)
}

fn snapshot_to_ffi(snapshot: aes67_control::ControlSnapshot) -> OscAes67ControlSnapshot {
    OscAes67ControlSnapshot {
        struct_size: std::mem::size_of::<OscAes67ControlSnapshot>() as u32,
        running: snapshot.running as u32,
        selected: snapshot.selected_stream.is_some() as u32,
        discovered_count: snapshot.discovered_count as u32,
        discovery_source: snapshot.discovery_source.bits(),
        sap_state: snapshot.sap_running as u32,
        mdns_state: snapshot.mdns_running as u32,
        rtsp_state: snapshot.rtsp_running as u32,
        ptp_domain: snapshot.ptp.domain.map(u32::from).unwrap_or(u32::MAX),
        ptp_grandmaster_identity: snapshot.ptp.grandmaster_identity.unwrap_or([0; 8]),
        ptp_announce_count: snapshot.ptp.announce_count,
        ptp_sync_count: snapshot.ptp.sync_count,
        rtp_loss_count: snapshot.rtp_loss_count,
        rtp_sequence_reset_count: snapshot.rtp_sequence_reset_count,
        rtp_timestamp_jump_count: snapshot.rtp_timestamp_jump_count,
        rtp_jitter_samples: snapshot.rtp_jitter_samples,
        tx_multicast_ip: u32::from(snapshot.tx_stream.dst_ip),
        tx_port: snapshot.tx_stream.dst_port,
        selected_stream_count: snapshot.selected_lane_count as u8,
        reserved: [0; 5],
    }
}

fn discovered_to_ffi(stream: DiscoveredStream) -> OscAes67DiscoveredStream {
    let mut session_name = [0; 64];
    // Keep the terminating NUL and cut on a character boundary.
    let name = &stream.session_name[..stream
        .session_name
        .floor_char_boundary(session_name.len() - 1)];
    session_name[..name.len()].copy_from_slice(name.as_bytes());
    let ptp_domain = stream.stream.ptp_domain.map(u32::from).unwrap_or(u32::MAX);
    let mut ptp_grandmaster_identity = [0; 8];
    if let Some(gmid) = stream.stream.ptp_gmid.as_deref() {
        fill_gmid_bytes(gmid, &mut ptp_grandmaster_identity);
    }

    OscAes67DiscoveredStream {
        session_name,
        source_ip: u32::from(stream.source_ip),
        dst_ip: u32::from(stream.stream.dst_addr),
        dst_port: stream.stream.dst_port,
        payload_type: stream.stream.payload_type as u32,
        encoding: encoding_to_ffi(stream.stream.encoding),
        sample_rate: stream.stream.sample_rate,
        channel_count: stream.stream.channels as u32,
        samples_per_packet: stream.stream.samples_per_packet() as u32,
        discovery_sources: stream.discovery_sources,
        ptp_domain,
        ptp_grandmaster_identity,
        ssrc: stream.ssrc,
        last_seen_ms: stream.last_seen.elapsed().as_millis() as u64,
    }
}

fn fill_gmid_bytes(text: &str, output: &mut [u8; 8]) {
    let bytes: Vec<_> = text
        .split(['-', ':'])
        .filter_map(|part| u8::from_str_radix(part, 16).ok())
        .collect();
    if bytes.len() == output.len() {
        output.copy_from_slice(&bytes);
    }
}

fn tx_config_from_ffi(config: &OscProtocolTxConfig) -> Option<TxConfig> {
    if config.struct_size < std::mem::size_of::<OscProtocolTxConfig>() as u32 {
        return None;
    }
    let vlan_tci = if config.flags & FLAG_VLAN_TAGGED != 0 {
        Some(config.vlan_tci)
    } else {
        None
    };

    Some(TxConfig {
        profile: profile_to_protocol(config.profile)?,
        channel_count: config.channel_count as usize,
        src_mac: config.src_mac,
        dst_mac: config.dst_mac,
        ethertype: config.ethertype,
        vlan_tci,
        flags: config.flags & (FLAG_VLAN_TAGGED | FLAG_TRAILER_2_BYTES),
        sequence: config.sequence,
    })
}

fn stagebox_variant_to_ffi(
    variant: &stagebox_identity::StageboxIdentityVariant,
) -> OscStageboxIdentityVariant {
    OscStageboxIdentityVariant {
        struct_size: std::mem::size_of::<OscStageboxIdentityVariant>() as u32,
        id: u32::from(variant.id),
        ethertype: u32::from(variant.ethertype),
        stream_type: u32::from(variant.stream_type),
        frame_len: variant.frame_len as u32,
        packet_rate: variant.packet_rate,
        name: variant.name.as_ptr(),
        name_len: variant.name.len(),
        note: variant.note.as_ptr(),
        note_len: variant.note.len(),
    }
}

/// Return the number of available experimental stagebox identity variants.
#[no_mangle]
pub extern "C" fn osc_stagebox_identity_variant_count() -> u32 {
    stagebox_identity::identity_variants().len() as u32
}

/// Copy static metadata for the variant at `index` into `out_variant`.
#[no_mangle]
///
/// # Safety
///
/// `out_variant` must be null or point to writable storage for one
/// `OscStageboxIdentityVariant`.
pub unsafe extern "C" fn osc_stagebox_identity_variant_at(
    index: u32,
    out_variant: *mut OscStageboxIdentityVariant,
) -> bool {
    let Some(variant) = stagebox_identity::identity_variants().get(index as usize) else {
        return false;
    };
    if out_variant.is_null() {
        return false;
    }
    unsafe { *out_variant = stagebox_variant_to_ffi(variant) };
    true
}

/// Construct an experimental stagebox identity Ethernet frame.
#[no_mangle]
///
/// # Safety
///
/// `out_frame` must point to `out_capacity` writable bytes. `out_len` may be
/// null, otherwise it must point to writable storage for one byte length.
pub unsafe extern "C" fn osc_stagebox_build_identity_frame(
    variant_id: u32,
    out_frame: *mut u8,
    out_capacity: usize,
    out_len: *mut usize,
) -> OscProtocolResult {
    let Ok(variant_id) = u8::try_from(variant_id) else {
        return OscProtocolResult::InvalidArgument;
    };
    let Ok(frame) = stagebox_identity::build_identity_frame(variant_id) else {
        return OscProtocolResult::InvalidArgument;
    };
    if !out_len.is_null() {
        unsafe { *out_len = frame.len() };
    }
    if out_frame.is_null() {
        return OscProtocolResult::InvalidArgument;
    }
    if out_capacity < frame.len() {
        return OscProtocolResult::OutputBufferTooSmall;
    }
    unsafe { ptr::copy_nonoverlapping(frame.as_ptr(), out_frame, frame.len()) };
    OscProtocolResult::Ok
}

/// Match one Ethernet frame against the known console-response shapes.
#[no_mangle]
///
/// # Safety
///
/// `frame` must point to `frame_len` readable bytes. `out_response` must be
/// null or point to writable storage for one `OscStageboxConsoleResponse`.
pub unsafe extern "C" fn osc_stagebox_console_response(
    frame: *const u8,
    frame_len: usize,
    out_response: *mut OscStageboxConsoleResponse,
) -> bool {
    if frame.is_null() {
        return false;
    }
    let Some(response) =
        stagebox_identity::is_console_response(unsafe { slice::from_raw_parts(frame, frame_len) })
    else {
        return false;
    };
    if !out_response.is_null() {
        unsafe {
            *out_response = OscStageboxConsoleResponse {
                struct_size: std::mem::size_of::<OscStageboxConsoleResponse>() as u32,
                src_mac: response.src_mac,
                known_avantis_mac: u8::from(response.known_avantis_mac),
                allen_heath_oui: u8::from(response.allen_heath_oui),
            };
        }
    }
    true
}

/// Decode one A&H protocol packet into one interleaved float32 PCM frame.
#[no_mangle]
///
/// # Safety
///
/// `frame` must point to `frame_len` readable bytes. `output` must point to
/// writable storage for `output_capacity` float samples. `out_info` may be
/// null, otherwise it must point to writable storage for one
/// `OscProtocolFrameInfo`.
pub unsafe extern "C" fn osc_protocol_decode_audio(
    profile: u32,
    frame: *const u8,
    frame_len: usize,
    max_channels: u32,
    output: *mut f32,
    output_capacity: usize,
    out_info: *mut OscProtocolFrameInfo,
) -> OscProtocolResult {
    if frame.is_null() || output.is_null() || max_channels == 0 {
        return OscProtocolResult::InvalidArgument;
    }

    let Some(protocol) = profile_to_protocol(profile) else {
        return OscProtocolResult::UnsupportedProfile;
    };
    let frame = unsafe { slice::from_raw_parts(frame, frame_len) };
    // C may pass uninitialized storage. One packet is small and not on the HAL path.
    let output = unsafe {
        ptr::write_bytes(output, 0, output_capacity);
        slice::from_raw_parts_mut(output, output_capacity)
    };
    match allen_heath::decode_audio(protocol, frame, max_channels as usize, output) {
        Ok(info) => {
            if !out_info.is_null() {
                unsafe {
                    *out_info = frame_info_to_ffi(info);
                }
            }
            OscProtocolResult::Ok
        }
        Err(error) => protocol_result(error),
    }
}

/// Encode one interleaved float32 PCM frame into one A&H protocol packet.
#[no_mangle]
///
/// # Safety
///
/// `config` must point to a readable `OscProtocolTxConfig`. `input` must point
/// to at least `config.channel_count * frame_count` readable float samples.
/// `out_frame` must point to `out_capacity` writable bytes. `out_len` may be
/// null, otherwise it must point to writable storage for one byte length.
pub unsafe extern "C" fn osc_protocol_encode_audio(
    config: *const OscProtocolTxConfig,
    input: *const f32,
    frame_count: u32,
    out_frame: *mut u8,
    out_capacity: usize,
    out_len: *mut usize,
) -> OscProtocolResult {
    if config.is_null() || input.is_null() || out_frame.is_null() || frame_count == 0 {
        return OscProtocolResult::InvalidArgument;
    }

    let config = unsafe { &*config };
    if config.channel_count == 0 {
        return OscProtocolResult::InvalidArgument;
    }
    let Some(tx_config) = tx_config_from_ffi(config) else {
        return OscProtocolResult::UnsupportedProfile;
    };

    let Some(input_len) = (config.channel_count as usize).checked_mul(frame_count as usize) else {
        return OscProtocolResult::InvalidArgument;
    };
    let input = unsafe { slice::from_raw_parts(input, input_len) };
    let out_frame = unsafe {
        ptr::write_bytes(out_frame, 0, out_capacity);
        slice::from_raw_parts_mut(out_frame, out_capacity)
    };

    match allen_heath::encode_audio(&tx_config, input, frame_count as usize, out_frame) {
        Ok(encoded_len) => {
            if !out_len.is_null() {
                unsafe {
                    *out_len = encoded_len;
                }
            }
            OscProtocolResult::Ok
        }
        Err(error) => protocol_result(error),
    }
}

/// Return the default sample rate for a protocol profile.
#[no_mangle]
pub extern "C" fn osc_protocol_sample_rate(profile: u32) -> u32 {
    match profile_to_protocol(profile) {
        Some(protocol) => allen_heath::sample_rate(protocol),
        None if profile == OscProtocolProfile::Aes67 as u32 => aes67::AES67_SAMPLE_RATE,
        None if profile == OscProtocolProfile::Tunnel as u32 => 96_000,
        None => 0,
    }
}

/// Return the default channel count for a protocol profile.
#[no_mangle]
pub extern "C" fn osc_protocol_default_channel_count(profile: u32) -> u32 {
    match profile_to_protocol(profile) {
        Some(protocol) => allen_heath::default_channel_count(protocol) as u32,
        None if profile == OscProtocolProfile::Aes67 as u32
            || profile == OscProtocolProfile::Tunnel as u32 =>
        {
            crate::ring::OSC_CHANNEL_COUNT as u32
        }
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn osc_abi_version() -> u32 {
    OSC_ABI_VERSION
}

/// Select L24 frames per packet for the given stream flags and frame budget.
/// Returns zero if neither 1 ms nor 125 us fits.
#[no_mangle]
pub extern "C" fn osc_aes67_l24_samples_per_packet(
    flags: u16,
    channel_count: u32,
    mtu: u32,
) -> u32 {
    if !(1..=u32::from(aes67::MAX_CHANNELS)).contains(&channel_count) {
        return 0;
    }
    aes67_control::select_samples_per_packet(
        mtu as usize,
        flags & OSC_AES67_STREAM_FLAG_VLAN_TAGGED != 0,
        Encoding::L24,
        channel_count as u8,
        aes67_sample_rate(flags),
    )
    .map_or(0, u32::from)
}

/// Decode one AES67 RTP packet in an Ethernet/IPv4/UDP frame.
#[no_mangle]
///
/// # Safety
///
/// `config` must point to a readable `OscAes67StreamConfig`. `frame` must point
/// to `frame_len` readable bytes. `output` must point to writable storage for
/// `output_capacity` float samples. `out_info` may be null.
pub unsafe extern "C" fn osc_aes67_decode_packet(
    config: *const OscAes67StreamConfig,
    frame: *const u8,
    frame_len: usize,
    output: *mut f32,
    output_capacity: usize,
    out_info: *mut OscAes67PacketInfo,
) -> OscProtocolResult {
    if config.is_null() || frame.is_null() || output.is_null() {
        return OscProtocolResult::InvalidArgument;
    }

    let config = unsafe { &*config };
    let Some(config) = stream_config_from_ffi(config) else {
        return OscProtocolResult::InvalidArgument;
    };
    let frame = unsafe { slice::from_raw_parts(frame, frame_len) };
    let output = unsafe {
        ptr::write_bytes(output, 0, output_capacity);
        slice::from_raw_parts_mut(output, output_capacity)
    };
    match aes67_control::decode_packet(&config, frame, output) {
        Ok(info) => {
            if !out_info.is_null() {
                unsafe {
                    *out_info = packet_info_to_ffi(info);
                }
            }
            OscProtocolResult::Ok
        }
        Err(error) => aes67_result(error),
    }
}

/// Encode one AES67 RTP packet in an Ethernet/IPv4/UDP frame.
#[no_mangle]
///
/// # Safety
///
/// `config` must point to a readable `OscAes67StreamConfig`. `input` must point
/// to at least `config.channel_count * frame_count` readable float samples.
/// `out_frame` must point to writable storage. `out_len` and `out_info` may be
/// null.
pub unsafe extern "C" fn osc_aes67_encode_packet(
    config: *const OscAes67StreamConfig,
    input: *const f32,
    frame_count: u32,
    out_frame: *mut u8,
    out_capacity: usize,
    out_len: *mut usize,
    out_info: *mut OscAes67PacketInfo,
) -> OscProtocolResult {
    if config.is_null() || input.is_null() || out_frame.is_null() || frame_count == 0 {
        return OscProtocolResult::InvalidArgument;
    }

    let ffi_config = unsafe { &*config };
    let Some(config) = stream_config_from_ffi(ffi_config) else {
        return OscProtocolResult::InvalidArgument;
    };
    let Some(input_len) = (config.channel_count as usize).checked_mul(frame_count as usize) else {
        return OscProtocolResult::InvalidArgument;
    };
    let input = unsafe { slice::from_raw_parts(input, input_len) };
    let out_frame = unsafe {
        ptr::write_bytes(out_frame, 0, out_capacity);
        slice::from_raw_parts_mut(out_frame, out_capacity)
    };
    match aes67_control::encode_packet(&config, input, frame_count as usize, out_frame) {
        Ok((encoded_len, info)) => {
            if !out_len.is_null() {
                unsafe {
                    *out_len = encoded_len;
                }
            }
            if !out_info.is_null() {
                unsafe {
                    *out_info = packet_info_to_ffi(info);
                }
            }
            OscProtocolResult::Ok
        }
        Err(error) => aes67_result(error),
    }
}

/// Create an AES67 control-plane handle.
#[no_mangle]
///
/// # Safety
///
/// `config` must point to a readable `OscAes67ControlConfig`.
pub unsafe extern "C" fn osc_aes67_control_create(
    config: *const OscAes67ControlConfig,
) -> *mut c_void {
    if config.is_null() {
        return std::ptr::null_mut();
    }
    let config = unsafe { &*config };
    let Some(config) = control_config_from_ffi(config) else {
        return std::ptr::null_mut();
    };
    let Some(session) = Session::new(config) else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(Mutex::new(session))).cast::<c_void>()
}

/// Destroy an AES67 control-plane handle.
#[no_mangle]
///
/// # Safety
///
/// `control` must be null or a pointer returned by
/// `osc_aes67_control_create` that has not already been destroyed.
pub unsafe extern "C" fn osc_aes67_control_destroy(control: *mut c_void) {
    if control.is_null() {
        return;
    }
    unsafe {
        drop(Box::from_raw(control.cast::<Mutex<Session>>()));
    }
}

/// Start AES67 discovery and local stream announcements.
#[no_mangle]
///
/// # Safety
///
/// `control` must be a live AES67 control handle or null.
pub unsafe extern "C" fn osc_aes67_control_start(control: *mut c_void) -> bool {
    let Some(control) = control_from_raw(control) else {
        return false;
    };
    let Ok(mut session) = control.lock() else {
        return false;
    };
    session.control.start();
    true
}

/// Stop AES67 discovery and local stream announcements.
#[no_mangle]
///
/// # Safety
///
/// `control` must be a live AES67 control handle or null.
pub unsafe extern "C" fn osc_aes67_control_stop(control: *mut c_void) {
    let Some(control) = control_from_raw(control) else {
        return;
    };
    if let Ok(mut session) = control.lock() {
        session.control.stop();
    }
}

/// Copy the current AES67 control snapshot.
#[no_mangle]
///
/// # Safety
///
/// `control` must be a live AES67 control handle or null. `out_snapshot` must
/// point to writable storage for one `OscAes67ControlSnapshot`.
pub unsafe extern "C" fn osc_aes67_control_snapshot(
    control: *mut c_void,
    out_snapshot: *mut OscAes67ControlSnapshot,
) -> bool {
    if out_snapshot.is_null() {
        return false;
    }
    let Some(control) = control_from_raw(control) else {
        unsafe {
            *out_snapshot = snapshot_to_ffi(Default::default());
        }
        return false;
    };
    let Ok(session) = control.lock() else {
        unsafe {
            *out_snapshot = snapshot_to_ffi(Default::default());
        }
        return false;
    };
    unsafe {
        *out_snapshot = snapshot_to_ffi(session.control.snapshot());
    }
    true
}

/// Copy discovered AES67 streams. Returns the total stream count available.
#[no_mangle]
///
/// # Safety
///
/// `control` must be a live AES67 control handle or null. If `out_streams` is
/// non-null, it must point to `capacity` writable stream records.
pub unsafe extern "C" fn osc_aes67_control_copy_discovered_streams(
    control: *mut c_void,
    out_streams: *mut OscAes67DiscoveredStream,
    capacity: usize,
) -> usize {
    let Some(control) = control_from_raw(control) else {
        return 0;
    };
    let Ok(session) = control.lock() else {
        return 0;
    };
    let streams = session.control.discovered_streams();
    let count = streams.len();
    if !out_streams.is_null() {
        for (index, stream) in streams.into_iter().take(capacity).enumerate() {
            unsafe { out_streams.add(index).write(discovered_to_ffi(stream)) };
        }
    }
    count
}

/// Copy the currently selected AES67 stream, if any.
#[no_mangle]
///
/// # Safety
///
/// `control` must be a live AES67 control handle or null. `out_stream` must
/// point to writable storage for one discovered-stream record.
pub unsafe extern "C" fn osc_aes67_control_selected_stream(
    control: *mut c_void,
    out_stream: *mut OscAes67DiscoveredStream,
) -> bool {
    if out_stream.is_null() {
        return false;
    }
    let Some(control) = control_from_raw(control) else {
        return false;
    };
    let Ok(session) = control.lock() else {
        return false;
    };
    let Some(stream) = session.control.selected_stream() else {
        return false;
    };
    unsafe {
        *out_stream = discovered_to_ffi(stream);
    }
    true
}

/// Observe an RTP/PTP Ethernet frame for selection fallback and health metrics.
#[no_mangle]
///
/// # Safety
///
/// `control` must be a live AES67 control handle or null. `frame` must point to
/// `frame_len` readable bytes.
pub unsafe extern "C" fn osc_aes67_control_observe_rtp(
    control: *mut c_void,
    frame: *const u8,
    frame_len: usize,
) -> bool {
    if frame.is_null() {
        return false;
    }
    let Some(control) = control_from_raw(control) else {
        return false;
    };
    let Ok(session) = control.lock() else {
        return false;
    };
    let frame = unsafe { slice::from_raw_parts(frame, frame_len) };
    session.control.observe_packet(frame).is_ok()
}

/// Encode one interleaved device block into contiguous same-size Ethernet frames.
/// Returns bytes per frame, or zero on failure. The stream count is the device
/// channel count divided by the configured TX stream width.
///
/// # Safety
/// The control handle must be live. Input and output are disjoint buffers of
/// input_samples floats and capacity bytes respectively.
#[no_mangle]
pub unsafe extern "C" fn osc_aes67_encode_block(
    control: *mut c_void,
    input: *const f32,
    input_samples: usize,
    out: *mut u8,
    capacity: usize,
) -> usize {
    if input.is_null() || out.is_null() {
        return 0;
    }
    let Some(mut session) = control_from_raw(control).and_then(|c| c.lock().ok()) else {
        return 0;
    };
    let input = unsafe { slice::from_raw_parts(input, input_samples) };
    let out = unsafe {
        ptr::write_bytes(out, 0, capacity);
        slice::from_raw_parts_mut(out, capacity)
    };
    session.encode(input, out).unwrap_or(0)
}

/// Queue one captured frame for timestamp-aligned AES67 playout.
///
/// # Safety
/// The control handle must be live and frame must contain length readable bytes.
#[no_mangle]
pub unsafe extern "C" fn osc_aes67_ingest(
    control: *mut c_void,
    frame: *const u8,
    length: usize,
    now_ns: u64,
) -> OscProtocolResult {
    if frame.is_null() {
        return OscProtocolResult::InvalidArgument;
    }
    let Some(mut session) = control_from_raw(control).and_then(|c| c.lock().ok()) else {
        return OscProtocolResult::InvalidArgument;
    };
    let bytes = unsafe { slice::from_raw_parts(frame, length) };
    session
        .ingest(bytes, now_ns)
        .map_or_else(aes67_result, |()| OscProtocolResult::Ok)
}

/// Read one due block. Returns the frame count or zero if none is ready.
/// Use the same monotonic clock as osc_aes67_ingest.
///
/// # Safety
/// The control handle must be live. Output must hold capacity floats and stats
/// must point to a separate writable statistics record.
#[no_mangle]
pub unsafe extern "C" fn osc_aes67_playout(
    control: *mut c_void,
    now_ns: u64,
    output: *mut f32,
    capacity: usize,
    stats: *mut OscAes67PlayoutStats,
) -> usize {
    if output.is_null() || stats.is_null() {
        return 0;
    }
    let Some(mut session) = control_from_raw(control).and_then(|c| c.lock().ok()) else {
        return 0;
    };
    let output = unsafe { slice::from_raw_parts_mut(output.cast::<MaybeUninit<f32>>(), capacity) };
    let (count, snapshot) = session.read(now_ns, output);
    unsafe {
        *stats = snapshot;
    }
    count
}

/// Create an opaque OpenSoundcard engine for use through the C ABI.
///
/// Returns null when any engine parameter is invalid.
#[no_mangle]
pub extern "C" fn osc_engine_create(
    channels: u32,
    capacity_frames: u32,
    sample_rate: f64,
) -> *mut c_void {
    if channels == 0 || capacity_frames == 0 || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return std::ptr::null_mut();
    }

    let channel_count = channels as usize;
    let capacity_frames = capacity_frames as usize;
    if channel_count.checked_mul(capacity_frames).is_none() {
        return std::ptr::null_mut();
    }

    let engine = OscEngine::new(channel_count, capacity_frames, sample_rate);

    Box::into_raw(Box::new(engine)).cast::<c_void>()
}

/// Destroy an engine created by `osc_engine_create`.
///
/// Passing null is allowed and has no effect.
#[no_mangle]
///
/// # Safety
///
/// `engine` must be either null or a pointer returned by `osc_engine_create`
/// that has not already been destroyed.
pub unsafe extern "C" fn osc_engine_destroy(engine: *mut c_void) {
    if engine.is_null() {
        return;
    }

    unsafe {
        drop(Box::from_raw(engine.cast::<OscEngine>()));
    }
}

/// Read interleaved float32 frames from the engine into `output`.
///
/// Missing frames are zero-filled by the core ring buffer.
#[no_mangle]
///
/// # Safety
///
/// `engine` must be either null or a live pointer returned by
/// `osc_engine_create`. When `frame_count` is non-zero, `output` must point to
/// writable storage for `frame_count * channel_count` float samples.
/// Only one thread may read this engine at a time.
pub unsafe extern "C" fn osc_engine_read_interleaved(
    engine: *mut c_void,
    output: *mut f32,
    frame_count: u32,
) -> u32 {
    let Some(engine) = engine_from_raw(engine) else {
        return 0;
    };

    let Some(sample_count) = sample_len(engine, frame_count) else {
        return 0;
    };

    if sample_count == 0 {
        return 0;
    }

    if output.is_null() {
        return 0;
    }

    let output =
        unsafe { slice::from_raw_parts_mut(output.cast::<MaybeUninit<f32>>(), sample_count) };
    let previous_underruns = engine.ring.underrun_count();
    let frames_read = unsafe { engine.ring.read_interleaved(output) };

    // A concurrent osc_engine_set_running(false) must win.
    if engine.ring.underrun_count() > previous_underruns {
        let _ = engine.state.compare_exchange(
            OscStreamState::Running as i32,
            OscStreamState::Underrun as i32,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    frames_read as u32
}

/// Write interleaved float32 frames into the engine.
#[no_mangle]
///
/// # Safety
///
/// `engine` must be either null or a live pointer returned by
/// `osc_engine_create`. When `frame_count` is non-zero, `input` must point to
/// readable storage for `frame_count * channel_count` float samples.
/// Only one thread may write this engine at a time.
pub unsafe extern "C" fn osc_engine_write_interleaved(
    engine: *mut c_void,
    input: *const f32,
    frame_count: u32,
) {
    let Some(engine) = engine_from_raw(engine) else {
        return;
    };

    let Some(sample_count) = sample_len(engine, frame_count) else {
        return;
    };

    if sample_count == 0 {
        return;
    }

    if input.is_null() {
        return;
    }

    let input = unsafe { slice::from_raw_parts(input, sample_count) };
    let frames_written = unsafe { engine.ring.write_interleaved(input) };
    engine.packet_count.fetch_add(1, Ordering::Relaxed);
    engine
        .decoded_frame_count
        .fetch_add(frames_written as u64, Ordering::Relaxed);

    let _ = engine.state.compare_exchange(
        OscStreamState::Underrun as i32,
        OscStreamState::Running as i32,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
}

/// Copy the current engine status into `out_status`.
#[no_mangle]
///
/// # Safety
///
/// `engine` must be either null or a live pointer returned by
/// `osc_engine_create`. `out_status` must be either null or point to writable
/// storage for one `OscStatusSnapshot`.
pub unsafe extern "C" fn osc_engine_get_status(
    engine: *mut c_void,
    out_status: *mut OscStatusSnapshot,
) {
    if out_status.is_null() {
        return;
    }

    let Some(engine) = engine_from_raw(engine) else {
        unsafe {
            *out_status = OscStatusSnapshot::default();
        }
        return;
    };

    unsafe {
        *out_status = engine.status_snapshot();
    }
}

/// Set whether the engine should report itself as running.
#[no_mangle]
///
/// # Safety
///
/// `engine` must be either null or a live pointer returned by
/// `osc_engine_create`.
pub unsafe extern "C" fn osc_engine_set_running(engine: *mut c_void, running: bool) {
    let Some(engine) = engine_from_raw(engine) else {
        return;
    };

    let state = if running {
        OscStreamState::Running
    } else {
        OscStreamState::Stopped
    };
    engine.state.store(state as i32, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn create_rejects_invalid_parameters() {
        assert!(osc_engine_create(0, 16, 48_000.0).is_null());
        assert!(osc_engine_create(2, 0, 48_000.0).is_null());
        assert!(osc_engine_create(2, 16, 0.0).is_null());
        assert!(osc_engine_create(2, 16, f64::NAN).is_null());
    }

    #[test]
    fn writes_reads_and_reports_status() {
        let engine = osc_engine_create(2, 4, 48_000.0);
        assert!(!engine.is_null());

        unsafe {
            osc_engine_set_running(engine, true);
        }

        let input = [0.1, 0.2, 1.1, 1.2, 2.1, 2.2];
        unsafe {
            osc_engine_write_interleaved(engine, input.as_ptr(), 3);
        }

        let mut output = [0.0; 6];
        assert_eq!(
            unsafe { osc_engine_read_interleaved(engine, output.as_mut_ptr(), 3) },
            3
        );
        assert_eq!(output, input);

        let mut status = OscStatusSnapshot::default();
        unsafe {
            osc_engine_get_status(engine, &mut status);
        }

        assert_eq!(status.state, OscStreamState::Running);
        assert_eq!(status.sample_rate, 48_000.0);
        assert_eq!(status.channel_count, 2);
        assert_eq!(status.capacity_frames, 4);
        assert_eq!(status.read_index, 3);
        assert_eq!(status.write_index, 3);
        assert_eq!(status.packet_count, 1);
        assert_eq!(status.decoded_frame_count, 3);

        unsafe {
            osc_engine_destroy(engine);
        }
    }

    #[test]
    fn read_nulls_are_noops() {
        let engine = osc_engine_create(2, 4, 48_000.0);
        assert!(!engine.is_null());

        let mut status = OscStatusSnapshot {
            sample_rate: 1.0,
            ..OscStatusSnapshot::default()
        };

        assert_eq!(
            unsafe { osc_engine_read_interleaved(std::ptr::null_mut(), std::ptr::null_mut(), 1) },
            0
        );
        assert_eq!(
            unsafe { osc_engine_read_interleaved(engine, std::ptr::null_mut(), 1) },
            0
        );
        unsafe {
            osc_engine_write_interleaved(engine, std::ptr::null(), 1);
            osc_engine_get_status(std::ptr::null_mut(), &mut status);
        }
        assert_eq!(status, OscStatusSnapshot::default());

        unsafe {
            osc_engine_destroy(engine);
            osc_engine_destroy(std::ptr::null_mut());
        }
    }

    #[test]
    fn protocol_ffi_structs_have_c_abi_layout() {
        assert_eq!(size_of::<OscProtocolResult>(), 4);
        assert_eq!(align_of::<OscProtocolResult>(), 4);
        assert_eq!(size_of::<OscProtocolFrameInfo>(), 28);
        assert_eq!(align_of::<OscProtocolFrameInfo>(), 4);
        assert_eq!(offset_of!(OscProtocolFrameInfo, profile), 0);
        assert_eq!(offset_of!(OscProtocolFrameInfo, sample_rate), 4);
        assert_eq!(offset_of!(OscProtocolFrameInfo, channel_count), 8);
        assert_eq!(offset_of!(OscProtocolFrameInfo, frame_len), 12);
        assert_eq!(offset_of!(OscProtocolFrameInfo, ethertype), 16);
        assert_eq!(offset_of!(OscProtocolFrameInfo, vlan_tci), 18);
        assert_eq!(offset_of!(OscProtocolFrameInfo, flags), 20);
        assert_eq!(offset_of!(OscProtocolFrameInfo, sequence), 24);

        assert_eq!(size_of::<OscProtocolTxConfig>(), 36);
        assert_eq!(align_of::<OscProtocolTxConfig>(), 4);
        assert_eq!(offset_of!(OscProtocolTxConfig, struct_size), 0);
        assert_eq!(offset_of!(OscProtocolTxConfig, profile), 4);
        assert_eq!(offset_of!(OscProtocolTxConfig, channel_count), 8);
        assert_eq!(offset_of!(OscProtocolTxConfig, src_mac), 12);
        assert_eq!(offset_of!(OscProtocolTxConfig, dst_mac), 18);
        assert_eq!(offset_of!(OscProtocolTxConfig, ethertype), 24);
        assert_eq!(offset_of!(OscProtocolTxConfig, vlan_tci), 26);
        assert_eq!(offset_of!(OscProtocolTxConfig, flags), 28);
        assert_eq!(offset_of!(OscProtocolTxConfig, sequence), 32);

        assert_eq!(size_of::<OscStageboxIdentityVariant>(), 64);
        assert_eq!(align_of::<OscStageboxIdentityVariant>(), 8);
        assert_eq!(offset_of!(OscStageboxIdentityVariant, struct_size), 0);
        assert_eq!(offset_of!(OscStageboxIdentityVariant, packet_rate), 24);
        assert_eq!(offset_of!(OscStageboxIdentityVariant, name), 32);
        assert_eq!(offset_of!(OscStageboxIdentityVariant, note_len), 56);
        assert_eq!(size_of::<OscStageboxConsoleResponse>(), 12);
        assert_eq!(align_of::<OscStageboxConsoleResponse>(), 4);
    }

    #[test]
    fn stagebox_ffi_uses_the_rust_identity_implementation() {
        assert_eq!(osc_stagebox_identity_variant_count(), 6);
        let mut variant = std::mem::MaybeUninit::<OscStageboxIdentityVariant>::uninit();
        assert!(unsafe { osc_stagebox_identity_variant_at(0, variant.as_mut_ptr()) });
        let variant = unsafe { variant.assume_init() };
        assert_eq!(variant.id, 0);
        assert_eq!(variant.frame_len, 1276);
        let name = unsafe { slice::from_raw_parts(variant.name, variant.name_len) };
        assert_eq!(name, b"gx4816-slink-48k");

        let mut frame = vec![0; variant.frame_len as usize];
        let mut frame_len = 0;
        assert_eq!(
            unsafe {
                osc_stagebox_build_identity_frame(
                    variant.id,
                    frame.as_mut_ptr(),
                    frame.len(),
                    &mut frame_len,
                )
            },
            OscProtocolResult::Ok
        );
        assert_eq!(frame_len, frame.len());
        frame[6..12].copy_from_slice(&[0x00, 0x04, 0xc4, 0x08, 0xc8, 0x54]);
        let mut response = std::mem::MaybeUninit::<OscStageboxConsoleResponse>::uninit();
        assert!(unsafe {
            osc_stagebox_console_response(frame.as_ptr(), frame.len(), response.as_mut_ptr())
        });
        let response = unsafe { response.assume_init() };
        assert_eq!(response.known_avantis_mac, 1);
        assert_eq!(response.allen_heath_oui, 1);
    }

    #[test]
    fn aes67_packet_budget_uses_the_stream_clock() {
        let frames = osc_aes67_l24_samples_per_packet;
        let high_rate = OSC_AES67_STREAM_FLAG_96_KHZ;
        assert_eq!(frames(0, 8, 1500), 48);
        assert_eq!(frames(0, 64, 1500), 6);
        assert_eq!(frames(high_rate, 2, 1500), 96);
        assert_eq!(frames(high_rate, 8, 1500), 12);
        assert_eq!(frames(high_rate, 32, 1500), 12);
        assert_eq!(frames(high_rate, 64, 1500), 0);
    }

    #[test]
    fn aes67_ffi_structs_have_c_abi_layout() {
        assert_eq!(size_of::<OscAes67Encoding>(), 4);
        assert_eq!(align_of::<OscAes67Encoding>(), 4);

        assert_eq!(size_of::<OscAes67StreamConfig>(), 56);
        assert_eq!(align_of::<OscAes67StreamConfig>(), 4);
        assert_eq!(offset_of!(OscAes67StreamConfig, struct_size), 0);
        assert_eq!(offset_of!(OscAes67StreamConfig, encoding), 4);
        assert_eq!(offset_of!(OscAes67StreamConfig, channel_count), 8);
        assert_eq!(offset_of!(OscAes67StreamConfig, samples_per_packet), 12);
        assert_eq!(offset_of!(OscAes67StreamConfig, payload_type), 16);
        assert_eq!(offset_of!(OscAes67StreamConfig, ssrc), 20);
        assert_eq!(offset_of!(OscAes67StreamConfig, sequence), 24);
        assert_eq!(offset_of!(OscAes67StreamConfig, timestamp), 28);
        assert_eq!(offset_of!(OscAes67StreamConfig, src_ip), 32);
        assert_eq!(offset_of!(OscAes67StreamConfig, dst_ip), 36);
        assert_eq!(offset_of!(OscAes67StreamConfig, src_port), 40);
        assert_eq!(offset_of!(OscAes67StreamConfig, dst_port), 42);
        assert_eq!(offset_of!(OscAes67StreamConfig, vlan_tci), 44);
        assert_eq!(offset_of!(OscAes67StreamConfig, flags), 46);
        assert_eq!(offset_of!(OscAes67StreamConfig, ttl), 48);
        assert_eq!(offset_of!(OscAes67StreamConfig, src_mac), 49);
        assert_eq!(offset_of!(OscAes67StreamConfig, reserved), 55);

        assert_eq!(size_of::<OscAes67PlayoutStats>(), 40);
        assert_eq!(size_of::<OscAes67PacketInfo>(), 64);
        assert_eq!(align_of::<OscAes67PacketInfo>(), 8);
        assert_eq!(offset_of!(OscAes67PacketInfo, sample_rate), 0);
        assert_eq!(offset_of!(OscAes67PacketInfo, channel_count), 4);
        assert_eq!(offset_of!(OscAes67PacketInfo, frame_count), 8);
        assert_eq!(offset_of!(OscAes67PacketInfo, encoding), 12);
        assert_eq!(offset_of!(OscAes67PacketInfo, payload_type), 16);
        assert_eq!(offset_of!(OscAes67PacketInfo, sequence), 20);
        assert_eq!(offset_of!(OscAes67PacketInfo, timestamp), 24);
        assert_eq!(offset_of!(OscAes67PacketInfo, ssrc), 28);
        assert_eq!(offset_of!(OscAes67PacketInfo, src_ip), 32);
        assert_eq!(offset_of!(OscAes67PacketInfo, dst_ip), 36);
        assert_eq!(offset_of!(OscAes67PacketInfo, src_port), 40);
        assert_eq!(offset_of!(OscAes67PacketInfo, dst_port), 42);
        assert_eq!(offset_of!(OscAes67PacketInfo, packet_len), 48);
        assert_eq!(offset_of!(OscAes67PacketInfo, rtp_payload_len), 56);

        assert_eq!(size_of::<OscAes67ControlConfig>(), 84);
        assert_eq!(align_of::<OscAes67ControlConfig>(), 4);
        assert_eq!(offset_of!(OscAes67ControlConfig, struct_size), 0);
        assert_eq!(offset_of!(OscAes67ControlConfig, interface_ip), 4);
        assert_eq!(offset_of!(OscAes67ControlConfig, interface_mac), 8);
        assert_eq!(offset_of!(OscAes67ControlConfig, channel_count), 16);
        assert_eq!(offset_of!(OscAes67ControlConfig, flags), 20);
        assert_eq!(offset_of!(OscAes67ControlConfig, rtsp_port), 24);
        assert_eq!(offset_of!(OscAes67ControlConfig, tx_stream), 28);

        assert_eq!(size_of::<OscAes67ControlSnapshot>(), 112);
        assert_eq!(align_of::<OscAes67ControlSnapshot>(), 8);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, struct_size), 0);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, running), 4);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, selected), 8);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, discovered_count), 12);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, discovery_source), 16);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, sap_state), 20);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, mdns_state), 24);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, rtsp_state), 28);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, ptp_domain), 32);
        assert_eq!(
            offset_of!(OscAes67ControlSnapshot, ptp_grandmaster_identity),
            36
        );
        assert_eq!(offset_of!(OscAes67ControlSnapshot, ptp_announce_count), 48);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, ptp_sync_count), 56);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, rtp_loss_count), 64);
        assert_eq!(
            offset_of!(OscAes67ControlSnapshot, rtp_sequence_reset_count),
            72
        );
        assert_eq!(
            offset_of!(OscAes67ControlSnapshot, rtp_timestamp_jump_count),
            80
        );
        assert_eq!(offset_of!(OscAes67ControlSnapshot, rtp_jitter_samples), 88);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, tx_multicast_ip), 96);
        assert_eq!(offset_of!(OscAes67ControlSnapshot, tx_port), 100);
        assert_eq!(
            offset_of!(OscAes67ControlSnapshot, selected_stream_count),
            102
        );
        assert_eq!(offset_of!(OscAes67ControlSnapshot, reserved), 103);

        assert_eq!(size_of::<OscAes67DiscoveredStream>(), 128);
        assert_eq!(align_of::<OscAes67DiscoveredStream>(), 8);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, session_name), 0);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, source_ip), 64);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, dst_ip), 68);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, dst_port), 72);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, payload_type), 76);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, encoding), 80);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, sample_rate), 84);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, channel_count), 88);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, samples_per_packet), 92);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, discovery_sources), 96);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, ptp_domain), 100);
        assert_eq!(
            offset_of!(OscAes67DiscoveredStream, ptp_grandmaster_identity),
            104
        );
        assert_eq!(offset_of!(OscAes67DiscoveredStream, ssrc), 112);
        assert_eq!(offset_of!(OscAes67DiscoveredStream, last_seen_ms), 120);
    }

    #[test]
    fn long_session_names_stay_valid_utf8() {
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        let control = aes67_control::Control::new(ControlConfig::new(ip, [2, 0, 0, 0, 0, 1], 2));
        let name = format!("{}é", "a".repeat(62));
        let stream = aes67::sdp::AudioStream::new(name, ip, Ipv4Addr::new(239, 69, 0, 1));
        control.register_discovered(stream, ip, aes67_control::DiscoverySource::Sap);
        let record = discovered_to_ffi(control.discovered_streams().remove(0));
        let name = std::ffi::CStr::from_bytes_until_nul(&record.session_name).unwrap();
        assert_eq!(name.to_str(), Ok("a".repeat(62).as_str()));
    }

    #[test]
    fn protocol_decode_rejects_nulls_and_too_small_output() {
        let mut output = [0.0_f32; 1];
        assert_eq!(
            unsafe {
                osc_protocol_decode_audio(
                    OscProtocolProfile::AceClassic as u32,
                    std::ptr::null(),
                    0,
                    64,
                    output.as_mut_ptr(),
                    output.len(),
                    std::ptr::null_mut(),
                )
            },
            OscProtocolResult::InvalidArgument
        );

        let frame = [0xff_u8; 235];
        assert_eq!(
            unsafe {
                osc_protocol_decode_audio(
                    OscProtocolProfile::AceClassic as u32,
                    frame.as_ptr(),
                    frame.len(),
                    64,
                    output.as_mut_ptr(),
                    output.len(),
                    std::ptr::null_mut(),
                )
            },
            OscProtocolResult::OutputBufferTooSmall
        );
    }

    #[test]
    fn protocol_encode_rejects_nulls_and_too_small_output() {
        let input = [0.0_f32; 64];
        let config = OscProtocolTxConfig {
            struct_size: std::mem::size_of::<OscProtocolTxConfig>() as u32,
            profile: OscProtocolProfile::AceClassic as u32,
            channel_count: 64,
            src_mac: [0; 6],
            dst_mac: [0xff; 6],
            ethertype: 0x88b5,
            vlan_tci: 0,
            flags: 0,
            sequence: 0,
        };
        let mut out_len = 0_usize;
        assert_eq!(
            unsafe {
                osc_protocol_encode_audio(
                    std::ptr::null(),
                    input.as_ptr(),
                    1,
                    std::ptr::null_mut(),
                    0,
                    &mut out_len,
                )
            },
            OscProtocolResult::InvalidArgument
        );

        let mut out = [0_u8; 16];
        assert_eq!(
            unsafe {
                osc_protocol_encode_audio(
                    &config,
                    input.as_ptr(),
                    1,
                    out.as_mut_ptr(),
                    out.len(),
                    &mut out_len,
                )
            },
            OscProtocolResult::OutputBufferTooSmall
        );
    }
}
