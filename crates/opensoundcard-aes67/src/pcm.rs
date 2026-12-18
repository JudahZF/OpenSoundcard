use crate::MAX_CHANNELS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    L16,
    L24,
    L32,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Self::L16 => "L16",
            Self::L24 => "L24",
            Self::L32 => "L32",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "L16" => Some(Self::L16),
            "L24" => Some(Self::L24),
            "L32" => Some(Self::L32),
            _ => None,
        }
    }

    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::L16 => 2,
            Self::L24 => 3,
            Self::L32 => 4,
        }
    }

    fn scale(self) -> f32 {
        match self {
            Self::L16 => 32_768.0,
            Self::L24 => 8_388_608.0,
            Self::L32 => 2_147_483_648.0,
        }
    }

    fn min_max(self) -> (f32, f32) {
        let scale = self.scale();
        (-scale, scale - 1.0)
    }
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum PcmError {
    #[error("invalid channel count {0}")]
    InvalidChannelCount(usize),
    #[error("input has {input} samples, expected at least {expected}")]
    InputTooShort { input: usize, expected: usize },
    #[error("output has {output} bytes, expected at least {expected}")]
    OutputTooShort { output: usize, expected: usize },
    #[error("PCM payload length {payload_len} is not divisible by frame size {frame_size}")]
    BadPayloadLength {
        payload_len: usize,
        frame_size: usize,
    },
}

pub fn encoded_len(
    encoding: Encoding,
    channels: usize,
    frame_count: usize,
) -> Result<usize, PcmError> {
    validate_channels(channels)?;
    channels
        .checked_mul(frame_count)
        .and_then(|samples| samples.checked_mul(encoding.bytes_per_sample()))
        .ok_or(PcmError::OutputTooShort {
            output: usize::MAX,
            expected: usize::MAX,
        })
}

pub fn encode_interleaved(
    encoding: Encoding,
    channels: usize,
    input: &[f32],
    frame_count: usize,
    output: &mut [u8],
) -> Result<usize, PcmError> {
    validate_channels(channels)?;
    let sample_count = channels
        .checked_mul(frame_count)
        .ok_or(PcmError::InputTooShort {
            input: input.len(),
            expected: usize::MAX,
        })?;
    if input.len() < sample_count {
        return Err(PcmError::InputTooShort {
            input: input.len(),
            expected: sample_count,
        });
    }
    let needed = encoded_len(encoding, channels, frame_count)?;
    if output.len() < needed {
        return Err(PcmError::OutputTooShort {
            output: output.len(),
            expected: needed,
        });
    }

    for (sample, chunk) in input
        .iter()
        .take(sample_count)
        .zip(output[..needed].chunks_exact_mut(encoding.bytes_per_sample()))
    {
        match encoding {
            Encoding::L16 => {
                chunk.copy_from_slice(&(float_to_pcm(*sample, encoding) as i16).to_be_bytes())
            }
            Encoding::L24 => {
                let value = float_to_pcm(*sample, encoding);
                chunk[0] = (value >> 16) as u8;
                chunk[1] = (value >> 8) as u8;
                chunk[2] = value as u8;
            }
            Encoding::L32 => chunk.copy_from_slice(&float_to_pcm(*sample, encoding).to_be_bytes()),
        }
    }

    Ok(needed)
}

pub fn decode_interleaved(
    encoding: Encoding,
    channels: usize,
    payload: &[u8],
    output: &mut [f32],
) -> Result<usize, PcmError> {
    validate_channels(channels)?;
    let frame_size = channels * encoding.bytes_per_sample();
    if !payload.len().is_multiple_of(frame_size) {
        return Err(PcmError::BadPayloadLength {
            payload_len: payload.len(),
            frame_size,
        });
    }
    let frame_count = payload.len() / frame_size;
    let sample_count = frame_count * channels;
    if output.len() < sample_count {
        return Err(PcmError::OutputTooShort {
            output: output.len(),
            expected: sample_count,
        });
    }

    for (chunk, sample) in payload
        .chunks_exact(encoding.bytes_per_sample())
        .zip(output.iter_mut().take(sample_count))
    {
        *sample = match encoding {
            Encoding::L16 => i16::from_be_bytes([chunk[0], chunk[1]]) as f32 / encoding.scale(),
            Encoding::L24 => sign_extend24(chunk) as f32 / encoding.scale(),
            Encoding::L32 => {
                i32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f32
                    / encoding.scale()
            }
        };
    }

    Ok(frame_count)
}

fn validate_channels(channels: usize) -> Result<(), PcmError> {
    if channels == 0 || channels > MAX_CHANNELS as usize {
        return Err(PcmError::InvalidChannelCount(channels));
    }
    Ok(())
}

fn float_to_pcm(sample: f32, encoding: Encoding) -> i32 {
    if !sample.is_finite() {
        return 0;
    }
    let (min, max) = encoding.min_max();
    (sample * encoding.scale()).round().clamp(min, max) as i32
}

fn sign_extend24(chunk: &[u8]) -> i32 {
    let value = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | chunk[2] as u32;
    if value & 0x0080_0000 != 0 {
        (value | 0xff00_0000) as i32
    } else {
        value as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l16_l24_l32_round_trip_and_clip() {
        for encoding in [Encoding::L16, Encoding::L24, Encoding::L32] {
            let input = [-1.25, -1.0, -0.5, 0.0, 0.5, 0.999_999, 1.25];
            let mut bytes = vec![0; encoded_len(encoding, 1, input.len()).unwrap()];
            let written = encode_interleaved(encoding, 1, &input, input.len(), &mut bytes).unwrap();
            assert_eq!(written, bytes.len());

            let mut decoded = vec![0.0; input.len()];
            assert_eq!(
                decode_interleaved(encoding, 1, &bytes, &mut decoded).unwrap(),
                input.len()
            );
            assert_eq!(decoded[0], -1.0);
            assert!(decoded[2] < -0.49 && decoded[2] > -0.51);
            assert!(decoded[4] > 0.49 && decoded[4] < 0.51);
            assert!(decoded[6] <= 1.0);
        }
    }

    #[test]
    fn rejects_partial_frames() {
        let mut output = [0.0; 2];
        assert!(matches!(
            decode_interleaved(Encoding::L24, 2, &[0; 7], &mut output),
            Err(PcmError::BadPayloadLength { .. })
        ));
    }
}
