//! Allen & Heath Layer-2 protocol helpers for OpenSoundcard.

pub mod ace_classic;
pub mod gigaace;
pub mod protocol;
pub mod stagebox_identity;

pub use protocol::{
    decode_audio, default_channel_count, encode_audio, sample_rate, FrameInfo, ProtocolError,
    ProtocolProfile, TxConfig, FLAG_TRAILER_2_BYTES, FLAG_VLAN_TAGGED,
};
