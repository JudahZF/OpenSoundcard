use crate::{ace_classic, gigaace};

pub const FLAG_VLAN_TAGGED: u32 = 1 << 0;
pub const FLAG_TRAILER_2_BYTES: u32 = 1 << 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolProfile {
    GigaAce,
    AceClassic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    UnsupportedProfile,
    FrameTooShort,
    NonBroadcastDestination,
    UnsupportedFrameShape,
    OutputBufferTooSmall,
    InvalidArgument,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameInfo {
    pub profile: ProtocolProfile,
    pub sample_rate: u32,
    pub channel_count: usize,
    pub frame_len: usize,
    pub ethertype: u16,
    pub vlan_tci: Option<u16>,
    pub flags: u32,
    pub sequence: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxConfig {
    pub profile: ProtocolProfile,
    pub channel_count: usize,
    pub src_mac: [u8; 6],
    pub dst_mac: [u8; 6],
    pub ethertype: u16,
    pub vlan_tci: Option<u16>,
    pub flags: u32,
    pub sequence: u32,
}

pub fn decode_audio(
    profile: ProtocolProfile,
    frame: &[u8],
    max_channels: usize,
    output: &mut [f32],
) -> Result<FrameInfo, ProtocolError> {
    if max_channels == 0 {
        return Err(ProtocolError::InvalidArgument);
    }

    match profile {
        ProtocolProfile::GigaAce => {
            let decoded = gigaace::decode_wire(frame).map_err(gigaace_error)?;
            let channel_count = max_channels.min(decoded.audio.len());
            let samples = output
                .get_mut(..channel_count)
                .ok_or(ProtocolError::OutputBufferTooSmall)?;
            for (sample, word) in samples.iter_mut().zip(&decoded.audio) {
                *sample = word.to_f32();
            }
            Ok(FrameInfo {
                profile,
                sample_rate: sample_rate(profile),
                channel_count,
                frame_len: frame.len(),
                ethertype: decoded.type_or_len,
                vlan_tci: None,
                flags: u32::from(decoded.tx_format.0),
                sequence: decoded.counter as u32,
            })
        }
        ProtocolProfile::AceClassic => ace_classic::decode_frame(frame, max_channels, output),
    }
}

pub fn encode_audio(
    config: &TxConfig,
    input: &[f32],
    frame_count: usize,
    out_frame: &mut [u8],
) -> Result<usize, ProtocolError> {
    match config.profile {
        ProtocolProfile::GigaAce => Err(ProtocolError::UnsupportedProfile),
        ProtocolProfile::AceClassic => {
            ace_classic::encode_frame(config, input, frame_count, out_frame)
        }
    }
}

pub fn sample_rate(profile: ProtocolProfile) -> u32 {
    match profile {
        ProtocolProfile::GigaAce => 96_000,
        ProtocolProfile::AceClassic => 48_000,
    }
}

pub fn default_channel_count(profile: ProtocolProfile) -> usize {
    match profile {
        ProtocolProfile::GigaAce | ProtocolProfile::AceClassic => 64,
    }
}

fn gigaace_error(error: gigaace::DecodeError) -> ProtocolError {
    match error {
        gigaace::DecodeError::FrameTooShort { .. } => ProtocolError::FrameTooShort,
        gigaace::DecodeError::NonBroadcastDestination { .. } => {
            ProtocolError::NonBroadcastDestination
        }
        gigaace::DecodeError::IncorrectEthertype { .. } | gigaace::DecodeError::InvalidWire(_) => {
            ProtocolError::UnsupportedFrameShape
        }
    }
}
