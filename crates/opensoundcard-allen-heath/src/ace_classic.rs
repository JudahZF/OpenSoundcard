use crate::protocol::{
    FrameInfo, ProtocolError, ProtocolProfile, TxConfig, FLAG_TRAILER_2_BYTES, FLAG_VLAN_TAGGED,
};

const BROADCAST_MAC: [u8; 6] = [0xff; 6];
const VLAN_TPID: u16 = 0x8100;
const UNTAGGED_HEADER_BYTES: usize = 14;
const VLAN_HEADER_BYTES: usize = 18;
const SLOT_COUNT: usize = 65;
const AUDIO_CHANNEL_COUNT: usize = 64;
const BYTES_PER_SAMPLE: usize = 3;
const AUDIO_BYTES: usize = SLOT_COUNT * BYTES_PER_SAMPLE;
const CONTROL_TAIL_BYTES: usize = 26;
const UNTAGGED_FRAME_BYTES: usize = UNTAGGED_HEADER_BYTES + AUDIO_BYTES + CONTROL_TAIL_BYTES;
const VLAN_FRAME_BYTES: usize = VLAN_HEADER_BYTES + AUDIO_BYTES + CONTROL_TAIL_BYTES;
const OPTIONAL_TRAILER_BYTES: usize = 2;
const UNTAGGED_TRAILER_FRAME_BYTES: usize = UNTAGGED_FRAME_BYTES + OPTIONAL_TRAILER_BYTES;
const VLAN_TRAILER_FRAME_BYTES: usize = VLAN_FRAME_BYTES + OPTIONAL_TRAILER_BYTES;
const PCM24_SCALE: f32 = 8_388_608.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FrameShape {
    payload_offset: usize,
    ethertype: u16,
    vlan_tci: Option<u16>,
    flags: u32,
}

pub fn decode_frame(
    frame: &[u8],
    max_channels: usize,
    output: &mut [f32],
) -> Result<FrameInfo, ProtocolError> {
    if frame.len() < UNTAGGED_FRAME_BYTES {
        return Err(ProtocolError::FrameTooShort);
    }

    if frame[..6] != BROADCAST_MAC {
        return Err(ProtocolError::NonBroadcastDestination);
    }

    let shape = parse_frame_shape(frame)?;
    let channel_count = AUDIO_CHANNEL_COUNT.min(max_channels);
    if output.len() < channel_count {
        return Err(ProtocolError::OutputBufferTooSmall);
    }

    for (logical_channel, sample) in output.iter_mut().take(channel_count).enumerate() {
        let wire_slot = wire_slot_for_logical_channel(logical_channel);
        let offset = shape.payload_offset + wire_slot * BYTES_PER_SAMPLE;
        *sample = pcm24_to_float(decode_ace_pcm24(&frame[offset..offset + BYTES_PER_SAMPLE]));
    }

    let sync_offset = shape.payload_offset + 2;
    Ok(FrameInfo {
        profile: ProtocolProfile::AceClassic,
        sample_rate: 48_000,
        channel_count,
        frame_len: frame.len(),
        ethertype: shape.ethertype,
        vlan_tci: shape.vlan_tci,
        flags: shape.flags,
        sequence: sync_sequence(frame[sync_offset]) as u32,
    })
}

pub fn encode_frame(
    config: &TxConfig,
    input: &[f32],
    frame_count: usize,
    out_frame: &mut [u8],
) -> Result<usize, ProtocolError> {
    if frame_count != 1 || config.channel_count == 0 || config.channel_count > AUDIO_CHANNEL_COUNT {
        return Err(ProtocolError::InvalidArgument);
    }

    if input.len() < config.channel_count {
        return Err(ProtocolError::InvalidArgument);
    }

    let vlan_tagged = config.vlan_tci.is_some() || config.flags & FLAG_VLAN_TAGGED != 0;
    let trailer = config.flags & FLAG_TRAILER_2_BYTES != 0;
    let frame_len = encoded_frame_len(vlan_tagged, trailer);
    if out_frame.len() < frame_len {
        return Err(ProtocolError::OutputBufferTooSmall);
    }

    out_frame[..frame_len].fill(0);
    out_frame[..6].copy_from_slice(&config.dst_mac);
    out_frame[6..12].copy_from_slice(&config.src_mac);

    let payload_offset = if vlan_tagged {
        out_frame[12..14].copy_from_slice(&VLAN_TPID.to_be_bytes());
        out_frame[14..16].copy_from_slice(&config.vlan_tci.unwrap_or(0).to_be_bytes());
        out_frame[16..18].copy_from_slice(&config.ethertype.to_be_bytes());
        VLAN_HEADER_BYTES
    } else {
        out_frame[12..14].copy_from_slice(&config.ethertype.to_be_bytes());
        UNTAGGED_HEADER_BYTES
    };

    let sync_value = sync_value(config.sequence);
    out_frame[payload_offset + 2] = sync_value;

    for (logical_channel, sample) in input.iter().take(config.channel_count).enumerate() {
        let wire_slot = wire_slot_for_logical_channel(logical_channel);
        let offset = payload_offset + wire_slot * BYTES_PER_SAMPLE;
        out_frame[offset..offset + BYTES_PER_SAMPLE].copy_from_slice(&encode_ace_pcm24(*sample));
    }

    Ok(frame_len)
}

fn parse_frame_shape(frame: &[u8]) -> Result<FrameShape, ProtocolError> {
    let (payload_offset, ethertype, vlan_tci, mut flags) = match frame.len() {
        UNTAGGED_FRAME_BYTES | UNTAGGED_TRAILER_FRAME_BYTES => {
            (UNTAGGED_HEADER_BYTES, read_u16(frame, 12), None, 0)
        }
        VLAN_FRAME_BYTES | VLAN_TRAILER_FRAME_BYTES => {
            let tpid = read_u16(frame, 12);
            if tpid != VLAN_TPID {
                return Err(ProtocolError::UnsupportedFrameShape);
            }
            (
                VLAN_HEADER_BYTES,
                read_u16(frame, 16),
                Some(read_u16(frame, 14)),
                FLAG_VLAN_TAGGED,
            )
        }
        _ => return Err(ProtocolError::UnsupportedFrameShape),
    };

    if frame.len() == UNTAGGED_TRAILER_FRAME_BYTES || frame.len() == VLAN_TRAILER_FRAME_BYTES {
        flags |= FLAG_TRAILER_2_BYTES;
    }

    Ok(FrameShape {
        payload_offset,
        ethertype,
        vlan_tci,
        flags,
    })
}

fn encoded_frame_len(vlan_tagged: bool, trailer: bool) -> usize {
    let base = if vlan_tagged {
        VLAN_FRAME_BYTES
    } else {
        UNTAGGED_FRAME_BYTES
    };
    if trailer {
        base + OPTIONAL_TRAILER_BYTES
    } else {
        base
    }
}

pub fn wire_slot_for_logical_channel(logical_channel: usize) -> usize {
    1 + (logical_channel % 8) * 8 + (logical_channel / 8)
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn decode_ace_pcm24(packed: &[u8]) -> i32 {
    let wire = ((packed[0] as u32) << 16) | ((packed[1] as u32) << 8) | packed[2] as u32;
    sign_extend24(swizzle_pcm24(wire))
}

fn encode_ace_pcm24(sample: f32) -> [u8; 3] {
    let pcm = float_to_pcm24(sample) as u32 & 0x00ff_ffff;
    let wire = swizzle_pcm24(pcm);
    [(wire >> 16) as u8, (wire >> 8) as u8, wire as u8]
}

fn swizzle_pcm24(src: u32) -> u32 {
    let src = ((src & 0xff0000) >> 16) | (src & 0x00ff00) | ((src & 0x0000ff) << 16);
    ((src & 0xf0f0f0) >> 4) | ((src & 0x0f0f0f) << 4)
}

fn sign_extend24(sample24: u32) -> i32 {
    let sample24 = sample24 & 0x00ff_ffff;
    if sample24 & 0x0080_0000 != 0 {
        (sample24 | 0xff00_0000) as i32
    } else {
        sample24 as i32
    }
}

fn pcm24_to_float(sample: i32) -> f32 {
    sample as f32 / PCM24_SCALE
}

fn float_to_pcm24(sample: f32) -> i32 {
    if !sample.is_finite() {
        return 0;
    }

    let scaled = (sample * PCM24_SCALE).round();
    scaled.clamp(-8_388_608.0, 8_388_607.0) as i32
}

fn sync_value(sequence: u32) -> u8 {
    0x40 | (((sequence as u8) & 0x0f) << 2)
}

fn sync_sequence(sync_value: u8) -> u8 {
    (sync_value.saturating_sub(0x40) >> 2) & 0x0f
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC_MAC: [u8; 6] = [0x00, 0x04, 0xc4, 0x12, 0x34, 0x56];
    const DST_MAC: [u8; 6] = [0xff; 6];
    const ETHERTYPE: u16 = 0x88b5;

    #[test]
    fn decodes_classic_ace_untagged_frame() {
        let frame = synthetic_ace_frame(false, false, &[0; AUDIO_CHANNEL_COUNT]);
        let mut output = [1.0; AUDIO_CHANNEL_COUNT];

        let info = decode_frame(&frame, AUDIO_CHANNEL_COUNT, &mut output).unwrap();

        assert_eq!(info.profile, ProtocolProfile::AceClassic);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channel_count, AUDIO_CHANNEL_COUNT);
        assert_eq!(info.frame_len, UNTAGGED_FRAME_BYTES);
        assert_eq!(info.ethertype, ETHERTYPE);
        assert_eq!(info.vlan_tci, None);
        assert_eq!(info.flags, 0);
        assert_eq!(output, [0.0; AUDIO_CHANNEL_COUNT]);
    }

    #[test]
    fn decodes_classic_ace_vlan_frame() {
        let frame = synthetic_ace_frame(true, false, &[0; AUDIO_CHANNEL_COUNT]);
        let mut output = [1.0; AUDIO_CHANNEL_COUNT];

        let info = decode_frame(&frame, AUDIO_CHANNEL_COUNT, &mut output).unwrap();

        assert_eq!(info.frame_len, VLAN_FRAME_BYTES);
        assert_eq!(info.vlan_tci, Some(0x0123));
        assert_eq!(info.flags, FLAG_VLAN_TAGGED);
    }

    #[test]
    fn decodes_optional_trailer_variants() {
        for (vlan, expected_len) in [
            (false, UNTAGGED_FRAME_BYTES + OPTIONAL_TRAILER_BYTES),
            (true, VLAN_FRAME_BYTES + OPTIONAL_TRAILER_BYTES),
        ] {
            let frame = synthetic_ace_frame(vlan, true, &[0; AUDIO_CHANNEL_COUNT]);
            let mut output = [1.0; AUDIO_CHANNEL_COUNT];

            let info = decode_frame(&frame, AUDIO_CHANNEL_COUNT, &mut output).unwrap();

            assert_eq!(info.frame_len, expected_len);
            assert_ne!(info.flags & FLAG_TRAILER_2_BYTES, 0);
        }
    }

    #[test]
    fn rejects_too_short_and_non_broadcast_frames() {
        let mut output = [0.0; AUDIO_CHANNEL_COUNT];
        assert_eq!(
            decode_frame(
                &[0; UNTAGGED_FRAME_BYTES - 1],
                AUDIO_CHANNEL_COUNT,
                &mut output
            ),
            Err(ProtocolError::FrameTooShort)
        );

        let mut frame = synthetic_ace_frame(false, false, &[0; AUDIO_CHANNEL_COUNT]);
        frame[0] = 0;
        assert_eq!(
            decode_frame(&frame, AUDIO_CHANNEL_COUNT, &mut output),
            Err(ProtocolError::NonBroadcastDestination)
        );
    }

    #[test]
    fn pcm24_swizzle_sign_extension_round_trips_edge_values() {
        let values = [0, 1, -1, 0x7fffff, -0x800000];

        for value in values {
            let encoded = encode_ace_pcm24(pcm24_to_float(value));
            let decoded = decode_ace_pcm24(&encoded);
            assert_eq!(decoded, value);
        }
    }

    #[test]
    fn maps_logical_channels_to_expected_wire_slots() {
        assert_eq!(wire_slot_for_logical_channel(0), 1);
        assert_eq!(wire_slot_for_logical_channel(1), 9);
        assert_eq!(wire_slot_for_logical_channel(7), 57);
        assert_eq!(wire_slot_for_logical_channel(8), 2);
        assert_eq!(wire_slot_for_logical_channel(63), 64);
    }

    #[test]
    fn ace_encode_decode_round_trip_for_ramp_and_silence() {
        let ramp: Vec<f32> = (0..AUDIO_CHANNEL_COUNT)
            .map(|channel| (channel as f32 - 32.0) / 128.0)
            .collect();
        assert_round_trip(&ramp, false, false);
        assert_round_trip(&[0.0; AUDIO_CHANNEL_COUNT], true, true);
    }

    fn assert_round_trip(input: &[f32], vlan: bool, trailer: bool) {
        let config = TxConfig {
            profile: ProtocolProfile::AceClassic,
            channel_count: AUDIO_CHANNEL_COUNT,
            src_mac: SRC_MAC,
            dst_mac: DST_MAC,
            ethertype: ETHERTYPE,
            vlan_tci: vlan.then_some(0x0123),
            flags: if trailer { FLAG_TRAILER_2_BYTES } else { 0 },
            sequence: 3,
        };
        let mut frame = [0_u8; VLAN_FRAME_BYTES + OPTIONAL_TRAILER_BYTES];
        let len = encode_frame(&config, input, 1, &mut frame).unwrap();
        let mut output = [0.0; AUDIO_CHANNEL_COUNT];

        let info = decode_frame(&frame[..len], AUDIO_CHANNEL_COUNT, &mut output).unwrap();

        assert_eq!(info.channel_count, AUDIO_CHANNEL_COUNT);
        for (actual, expected) in output.iter().zip(input) {
            assert!((actual - expected).abs() <= 1.0 / PCM24_SCALE);
        }
    }

    fn synthetic_ace_frame(
        vlan: bool,
        trailer: bool,
        samples: &[i32; AUDIO_CHANNEL_COUNT],
    ) -> Vec<u8> {
        let config = TxConfig {
            profile: ProtocolProfile::AceClassic,
            channel_count: AUDIO_CHANNEL_COUNT,
            src_mac: SRC_MAC,
            dst_mac: DST_MAC,
            ethertype: ETHERTYPE,
            vlan_tci: vlan.then_some(0x0123),
            flags: if trailer { FLAG_TRAILER_2_BYTES } else { 0 },
            sequence: 0,
        };
        let input: Vec<f32> = samples
            .iter()
            .map(|sample| pcm24_to_float(*sample))
            .collect();
        let mut frame = vec![0; VLAN_FRAME_BYTES + OPTIONAL_TRAILER_BYTES];
        let len = encode_frame(&config, &input, 1, &mut frame).unwrap();
        frame.truncate(len);
        frame
    }
}
