//! Receive one 96 kHz sample per slot from a 1 Gbit/s gigaACE link.

use std::{error::Error, fmt};

use ah_gigaace::frame::{Frame, FrameError};
pub use ah_gigaace::frame::{AUDIO_SLOTS, LEN as FRAME_SIZE, LEN_WITH_FCS as FRAME_SIZE_WITH_FCS};
pub use ah_gigaace::TYPE_OR_LEN as GIGAACE_ETHERTYPE;

const BROADCAST_MAC: [u8; 6] = [0xff; 6];

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedGigaAceFrame {
    pub dst_mac: [u8; 6],
    pub src_mac: [u8; 6],
    pub ethertype: u16,
    pub counter: u8,
    pub stream_type: u8,
    pub channel_count: usize,
    pub pcm: Vec<f32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecodeError {
    FrameTooShort { len: usize, min_len: usize },
    NonBroadcastDestination { dst_mac: [u8; 6] },
    IncorrectEthertype { ethertype: u16 },
    InvalidWire(FrameError),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooShort { len, min_len } => {
                write!(
                    f,
                    "gigaACE frame is {len} bytes, expected at least {min_len}"
                )
            }
            Self::NonBroadcastDestination { dst_mac } => {
                write!(
                    f,
                    "gigaACE frame destination is not broadcast: {dst_mac:02x?}"
                )
            }
            Self::IncorrectEthertype { ethertype } => {
                write!(f, "unexpected gigaACE length field 0x{ethertype:04x}")
            }
            Self::InvalidWire(error) => error.fmt(f),
        }
    }
}

impl Error for DecodeError {}

/// Decode the fixed-size wire frame without allocating. The codec accepts arbitrary
/// Ethernet headers, so apply the GX/SLink capture profile here too.
pub fn decode_wire(frame: &[u8]) -> Result<Frame, DecodeError> {
    if frame.len() < FRAME_SIZE {
        return Err(DecodeError::FrameTooShort {
            len: frame.len(),
            min_len: FRAME_SIZE,
        });
    }
    let decoded = Frame::decode(frame).map_err(DecodeError::InvalidWire)?;
    if decoded.dst.0 != BROADCAST_MAC {
        return Err(DecodeError::NonBroadcastDestination {
            dst_mac: decoded.dst.0,
        });
    }
    if decoded.type_or_len != GIGAACE_ETHERTYPE {
        return Err(DecodeError::IncorrectEthertype {
            ethertype: decoded.type_or_len,
        });
    }
    Ok(decoded)
}

/// Owned samples for the capture analyzer. Live audio uses the caller's output buffer.
pub fn decode_frame(frame: &[u8], max_channels: usize) -> Result<DecodedGigaAceFrame, DecodeError> {
    let decoded = decode_wire(frame)?;
    let channel_count = max_channels.min(AUDIO_SLOTS);
    Ok(DecodedGigaAceFrame {
        dst_mac: decoded.dst.0,
        src_mac: decoded.src.0,
        ethertype: decoded.type_or_len,
        counter: decoded.counter,
        stream_type: decoded.tx_format.0,
        channel_count,
        pcm: decoded.audio[..channel_count]
            .iter()
            .map(|word| word.to_f32())
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_audio, ProtocolError, ProtocolProfile};
    use ah_gigaace::{Mac, TxFormat};

    fn synthetic_frame() -> Frame {
        Frame::new(
            Mac(BROADCAST_MAC),
            Mac([2, 0, 0, 0, 0, 1]),
            31,
            TxFormat(2),
            0,
        )
    }

    #[test]
    fn live_audio_decodes_signed_slots_in_wire_order_and_limits_writes() {
        let mut frame = synthetic_frame().encode();
        frame[24..33].copy_from_slice(&[0x80, 0, 0, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff]);
        let mut out = [42.0; 4];
        let info = decode_audio(ProtocolProfile::GigaAce, &frame, 3, &mut out).unwrap();

        assert_eq!(info.channel_count, 3);
        assert_eq!(info.sequence, 31);
        assert_eq!(info.flags, 2);
        assert_eq!(info.sample_rate, 96_000);
        assert_eq!(
            out,
            [-1.0, 8_388_607.0 / 8_388_608.0, -1.0 / 8_388_608.0, 42.0]
        );
        assert_eq!(
            decode_audio(ProtocolProfile::GigaAce, &frame, 5, &mut out),
            Err(ProtocolError::OutputBufferTooSmall)
        );
    }

    #[test]
    fn tail_and_fcs_are_never_audio() {
        let mut frame = synthetic_frame();
        frame.tail.fill(0xff);
        let mut bytes = frame.encode_with_fcs();
        let decoded = decode_frame(&bytes, usize::MAX).unwrap();
        assert_eq!(decoded.pcm, vec![0.0; AUDIO_SLOTS]);

        bytes[24] ^= 1;
        assert!(matches!(
            decode_wire(&bytes),
            Err(DecodeError::InvalidWire(FrameError::Fcs { .. }))
        ));
    }

    #[test]
    fn invalid_lengths_and_counters_do_not_reach_the_audio_buffer() {
        let mut bytes = synthetic_frame().encode();
        let mut out = [0.5; 2];
        assert_eq!(
            decode_audio(
                ProtocolProfile::GigaAce,
                &bytes[..FRAME_SIZE - 1],
                2,
                &mut out
            ),
            Err(ProtocolError::FrameTooShort)
        );
        bytes.push(0);
        assert_eq!(
            decode_audio(ProtocolProfile::GigaAce, &bytes, 2, &mut out),
            Err(ProtocolError::UnsupportedFrameShape)
        );
        bytes.pop();
        bytes[19] = 32;
        assert_eq!(
            decode_audio(ProtocolProfile::GigaAce, &bytes, 2, &mut out),
            Err(ProtocolError::UnsupportedFrameShape)
        );
        assert_eq!(out, [0.5; 2]);
    }

    #[test]
    fn decoder_checks_broadcast_and_length_field_independently_of_pcap() {
        let mut frame = synthetic_frame();
        frame.dst = Mac([0; 6]);
        assert!(matches!(
            decode_wire(&frame.encode()),
            Err(DecodeError::NonBroadcastDestination { .. })
        ));
        frame.dst = Mac(BROADCAST_MAC);
        frame.type_or_len = 0x00e1;
        assert_eq!(
            decode_wire(&frame.encode()),
            Err(DecodeError::IncorrectEthertype { ethertype: 0x00e1 })
        );
    }
}
