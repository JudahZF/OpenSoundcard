use std::time::Instant;

use crate::analysis::{live_audio_reject_reason, LiveAudioRejectReason};
use crate::decoder::{decode_frame, DecodeError, DecodedGigaAceFrame};
use crate::stagebox_identity::{is_console_response, ConsoleResponse};

const DEFAULT_MAX_CHANNELS: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub struct CapturedGigaAceFrame {
    pub decoded: DecodedGigaAceFrame,
    pub console_response: Option<ConsoleResponse>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CaptureCounters {
    pub packet_count: u64,
    pub decoded_frame_count: u64,
    pub console_response_count: u64,
    pub rejected_audio_frame_count: u64,
    pub non_broadcast_packet_count: u64,
    pub unsupported_ethertype_count: u64,
    pub short_frame_count: u64,
    pub decode_error_count: u64,
    pub last_console_response: Option<ConsoleResponse>,
    pub last_reject_reason: Option<LiveAudioRejectReason>,
    pub last_decode_error: Option<DecodeError>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CapturedPacket {
    Decoded(CapturedGigaAceFrame),
    ConsoleResponse(ConsoleResponse),
    Ignored(DecodeError),
    Rejected(LiveAudioRejectReason),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CaptureSnapshot {
    pub counters: CaptureCounters,
    pub elapsed_seconds: f64,
    pub packets_per_second: f64,
    pub decoded_frames_per_second: f64,
}

#[derive(Debug)]
pub struct GigaAceCaptureAnalyzer {
    max_channels: usize,
    counters: CaptureCounters,
    started_at: Instant,
}

impl Default for GigaAceCaptureAnalyzer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CHANNELS)
    }
}

impl GigaAceCaptureAnalyzer {
    pub fn new(max_channels: usize) -> Self {
        Self {
            max_channels,
            counters: CaptureCounters::default(),
            started_at: Instant::now(),
        }
    }

    pub fn observe_packet(&mut self, frame: &[u8]) -> CapturedPacket {
        self.counters.packet_count += 1;

        let console_response = is_console_response(frame);
        if let Some(response) = console_response {
            self.counters.console_response_count += 1;
            self.counters.last_console_response = Some(response);
        }

        if let Some(reason) = live_audio_reject_reason(frame) {
            if let Some(response) = console_response {
                return CapturedPacket::ConsoleResponse(response);
            }
            self.record_reject_reason(reason.clone());
            return CapturedPacket::Rejected(reason);
        }

        match decode_frame(frame, self.max_channels) {
            Ok(decoded) => {
                self.counters.decoded_frame_count += 1;
                CapturedPacket::Decoded(CapturedGigaAceFrame {
                    decoded,
                    console_response,
                })
            }
            Err(error) => {
                if let Some(response) = console_response {
                    CapturedPacket::ConsoleResponse(response)
                } else {
                    self.counters.decode_error_count += 1;
                    self.counters.last_decode_error = Some(error.clone());
                    CapturedPacket::Ignored(error)
                }
            }
        }
    }

    fn record_reject_reason(&mut self, reason: LiveAudioRejectReason) {
        self.counters.rejected_audio_frame_count += 1;
        match &reason {
            LiveAudioRejectReason::FrameTooShort { .. } => {
                self.counters.short_frame_count += 1;
            }
            LiveAudioRejectReason::NonBroadcastDestination { .. } => {
                self.counters.non_broadcast_packet_count += 1;
            }
            LiveAudioRejectReason::UnsupportedEtherType { .. } => {
                self.counters.unsupported_ethertype_count += 1;
            }
        }
        self.counters.last_reject_reason = Some(reason);
    }

    pub fn snapshot(&self) -> CaptureSnapshot {
        let elapsed_seconds = self.started_at.elapsed().as_secs_f64();
        let rate_window = elapsed_seconds.max(f64::EPSILON);
        CaptureSnapshot {
            counters: self.counters.clone(),
            elapsed_seconds,
            packets_per_second: self.counters.packet_count as f64 / rate_window,
            decoded_frames_per_second: self.counters.decoded_frame_count as f64 / rate_window,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BROADCAST_MAC: [u8; 6] = [0xff; 6];
    const SRC_MAC: [u8; 6] = [0x00, 0x04, 0xc4, 0x0b, 0xa5, 0x28];

    #[test]
    fn analyzer_counts_packets_and_decoded_frames() {
        let mut analyzer = GigaAceCaptureAnalyzer::default();

        let packet = analyzer.observe_packet(&synthetic_audio_frame());

        assert!(matches!(packet, CapturedPacket::Decoded(_)));
        let snapshot = analyzer.snapshot();
        assert_eq!(snapshot.counters.packet_count, 1);
        assert_eq!(snapshot.counters.decoded_frame_count, 1);
        assert_eq!(snapshot.counters.console_response_count, 0);
        assert!(snapshot.packets_per_second.is_finite());
    }

    #[test]
    fn analyzer_tracks_console_responses_without_decoding_audio() {
        let mut analyzer = GigaAceCaptureAnalyzer::default();
        let src_mac = [0x00, 0x04, 0xc4, 0x12, 0x34, 0x56];

        let packet = analyzer.observe_packet(&synthetic_console_response(src_mac));

        assert!(matches!(packet, CapturedPacket::ConsoleResponse(_)));
        let snapshot = analyzer.snapshot();
        assert_eq!(snapshot.counters.packet_count, 1);
        assert_eq!(snapshot.counters.decoded_frame_count, 0);
        assert_eq!(snapshot.counters.console_response_count, 1);
        assert_eq!(snapshot.counters.rejected_audio_frame_count, 0);
        assert_eq!(snapshot.counters.short_frame_count, 0);
        assert_eq!(snapshot.counters.decode_error_count, 0);
        assert_eq!(snapshot.counters.last_reject_reason, None);
        assert_eq!(snapshot.counters.last_decode_error, None);
        assert_eq!(
            snapshot
                .counters
                .last_console_response
                .map(|response| response.src_mac),
            Some(src_mac)
        );
    }

    #[test]
    fn analyzer_skips_decode_error_counters_for_console_responses() {
        let mut analyzer = GigaAceCaptureAnalyzer::default();
        let mut console_invalid_audio = synthetic_audio_frame();
        console_invalid_audio[14..19].copy_from_slice(&[0x00, 0x00, 0x04, 0xea, 0x00]);
        console_invalid_audio[19] = 32;

        let packet = analyzer.observe_packet(&console_invalid_audio);
        assert!(matches!(packet, CapturedPacket::ConsoleResponse(_)));
        let snapshot = analyzer.snapshot();
        assert_eq!(snapshot.counters.console_response_count, 1);
        assert_eq!(snapshot.counters.decode_error_count, 0);
        assert_eq!(snapshot.counters.last_decode_error, None);
        assert_eq!(snapshot.counters.rejected_audio_frame_count, 0);

        let mut console_valid_audio = synthetic_audio_frame();
        console_valid_audio[14..19].copy_from_slice(&[0x00, 0x00, 0x04, 0xea, 0x00]);
        let decoded = analyzer.observe_packet(&console_valid_audio);
        assert!(matches!(
            decoded,
            CapturedPacket::Decoded(CapturedGigaAceFrame {
                console_response: Some(_),
                ..
            })
        ));

        let mut plain_invalid_audio = synthetic_audio_frame();
        plain_invalid_audio[19] = 32;
        let ignored = analyzer.observe_packet(&plain_invalid_audio);
        assert!(matches!(ignored, CapturedPacket::Ignored(_)));

        let snapshot = analyzer.snapshot();
        assert_eq!(snapshot.counters.decoded_frame_count, 1);
        assert_eq!(snapshot.counters.console_response_count, 2);
        assert_eq!(snapshot.counters.decode_error_count, 1);
        assert!(snapshot.counters.last_decode_error.is_some());
    }

    #[test]
    fn analyzer_rejects_non_gx_ethertype_before_decode() {
        let mut analyzer = GigaAceCaptureAnalyzer::default();
        let mut frame = synthetic_audio_frame();
        frame[12..14].copy_from_slice(&0x00e1_u16.to_be_bytes());

        let packet = analyzer.observe_packet(&frame);

        assert!(matches!(
            packet,
            CapturedPacket::Rejected(LiveAudioRejectReason::UnsupportedEtherType {
                ethertype: 0x00e1
            })
        ));
        let snapshot = analyzer.snapshot();
        assert_eq!(snapshot.counters.packet_count, 1);
        assert_eq!(snapshot.counters.decoded_frame_count, 0);
        assert_eq!(snapshot.counters.rejected_audio_frame_count, 1);
        assert_eq!(snapshot.counters.unsupported_ethertype_count, 1);
    }

    #[test]
    fn analyzer_rejects_non_broadcast_audio_candidate() {
        let mut analyzer = GigaAceCaptureAnalyzer::default();
        let mut frame = synthetic_audio_frame();
        frame[0] = 0x00;

        let packet = analyzer.observe_packet(&frame);

        assert!(matches!(
            packet,
            CapturedPacket::Rejected(LiveAudioRejectReason::NonBroadcastDestination { .. })
        ));
        let snapshot = analyzer.snapshot();
        assert_eq!(snapshot.counters.decoded_frame_count, 0);
        assert_eq!(snapshot.counters.non_broadcast_packet_count, 1);
    }

    fn synthetic_audio_frame() -> Vec<u8> {
        let mut frame = vec![0; crate::decoder::FRAME_SIZE];
        frame[..6].copy_from_slice(&BROADCAST_MAC);
        frame[6..12].copy_from_slice(&SRC_MAC);
        frame[12..14].copy_from_slice(&0x04ee_u16.to_be_bytes());
        frame[20] = 0x02;
        frame
    }

    fn synthetic_console_response(src_mac: [u8; 6]) -> Vec<u8> {
        let mut frame = vec![0; 24];
        frame[..6].copy_from_slice(&[0x00, 0x04, 0xc4, 0x06, 0xcf, 0xe8]);
        frame[6..12].copy_from_slice(&src_mac);
        frame[12..14].copy_from_slice(&0x04ee_u16.to_be_bytes());
        frame[14..19].copy_from_slice(&[0x00, 0x00, 0x04, 0xea, 0x00]);
        frame
    }
}
