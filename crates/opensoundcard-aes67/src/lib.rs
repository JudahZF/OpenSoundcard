//! AES67 packet, PCM, discovery, and control-plane helpers for OpenSoundcard.

pub mod control;
pub mod mdns;
pub mod packet;
pub mod pcm;
pub mod ptp;
pub mod rtp;
pub mod rtsp;
pub mod sap;
pub mod sdp;

pub const AES67_SAMPLE_RATE: u32 = 48_000;
pub const DEFAULT_MULTICAST_IP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(239, 69, 0, 2);
pub const DEFAULT_RTP_PORT: u16 = 5004;
pub const DEFAULT_PAYLOAD_TYPE: u8 = 97;
pub const DEFAULT_SAMPLES_PER_PACKET: u16 = 48;
pub const DEFAULT_SESSION_NAME: &str = "OpenSoundcard AES67 TX";
pub const MAX_CHANNELS: u8 = 64;
