//! Interop with the pinned `quanta-aes67` crate: packets and SDP that the
//! upstream code writes must decode here, and packets and SDP that
//! OpenSoundcard writes must decode upstream. These tests guard the git pin.

use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use opensoundcard_aes67::control::{decode_packet, encode_packet, StreamConfig};
use opensoundcard_aes67::packet::{self, UdpFrameConfig};
use opensoundcard_aes67::pcm::Encoding;
use opensoundcard_aes67::rtp;
use opensoundcard_aes67::sdp::AudioStream;
use opensoundcard_aes67::SampleRate;
use quanta_aes67::packetiser::Packetiser;
use quanta_aes67::receiver::Receiver;
use quanta_aes67::sdp::StreamDescription;
use quanta_aes67::time::{rtp_timestamp, MediaTime, PacketTime};

const SRC: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 69, 0, 30);
const RATES: [SampleRate; 2] = [SampleRate::Hz48000, SampleRate::Hz96000];
/// One 1 ms packet at 96 kHz before a 32-bit wrap of the RTP timestamp; a
/// packet boundary at both rates and packet times, as the packetiser needs.
const START: u64 = (3 << 32) - 96;

/// A deterministic 24-bit test signal that hits both rails.
fn sample(index: usize) -> i32 {
    match index % 5 {
        0 => 8_388_607,
        1 => -8_388_608,
        _ => (index as i32 * 7_919) % 8_388_607 - 4_000_000,
    }
}

fn udp_frame(payload: &[u8]) -> Vec<u8> {
    let config = UdpFrameConfig {
        dst_mac: packet::multicast_mac(GROUP),
        src_mac: [2, 0, 0, 0, 0, 1],
        vlan_tci: None,
        src_ip: SRC,
        dst_ip: GROUP,
        src_port: 5004,
        dst_port: 5004,
        identification: 1,
        ttl: 32,
    };
    let mut frame = vec![0; packet::udp_payload_offset(None) + payload.len()];
    let len = packet::build_udp_frame(config, payload, &mut frame).unwrap();
    frame.truncate(len);
    frame
}

fn rx_config(rate: SampleRate, channels: u8, ssrc: u32) -> StreamConfig {
    let mut config = StreamConfig::default_tx([2, 0, 0, 0, 0, 2], SRC, channels);
    config.sample_rate = rate;
    config.dst_ip = GROUP;
    config.ssrc = ssrc;
    config
}

/// Upstream `Packetiser` L24 packets (1 ms and 125 µs, 48 and 96 kHz)
/// decode bit-exactly through `decode_packet`, with the upstream sequence,
/// timestamp and rate.
#[test]
fn upstream_packetiser_packets_decode_here() {
    let cases = RATES.into_iter().flat_map(|rate| {
        [(PacketTime::Ms1, 2_u8), (PacketTime::Us125, 16)]
            .map(|(packet_time, channels)| (rate, packet_time, channels))
    });
    for (rate, packet_time, channels) in cases {
        let frames = packet_time.frames(rate);
        let count = usize::from(channels);
        let mut packetiser = Packetiser::new(
            NonZeroU16::new(channels.into()).unwrap(),
            packet_time,
            97,
            0xABCD,
            u16::MAX,
        );
        packetiser.start(rate).unwrap();
        let input: Vec<i32> = (0..frames * 2 * count).map(sample).collect();
        let mut datagrams = Vec::new();
        packetiser.push(MediaTime(START), &input, |datagram| {
            datagrams.push(datagram.to_vec());
        });
        assert_eq!(datagrams.len(), 2, "{packet_time} {rate:?}");

        let config = rx_config(rate, channels, 0xABCD);
        for (k, datagram) in datagrams.iter().enumerate() {
            let parsed = rtp::parse(datagram).unwrap();
            assert_eq!(parsed.header.header_len, rtp::FIXED_HEADER_LEN);

            let mut output = vec![0.0; frames * count];
            let info = decode_packet(&config, &udp_frame(datagram), &mut output).unwrap();
            assert_eq!(usize::from(info.frame_count), frames);
            assert_eq!(info.sample_rate, rate.hz());
            assert_eq!(info.sequence_number, u16::MAX.wrapping_add(k as u16));
            assert_eq!(
                info.timestamp,
                rtp_timestamp(MediaTime(START + (k * frames) as u64), 0)
            );
            let expected = &input[k * frames * count..][..frames * count];
            for (got, want) in output.iter().zip(expected) {
                assert_eq!(*got, *want as f32 / 8_388_608.0);
            }
        }
    }
}

/// `encode_packet` L24 and L16 packets at 48 and 96 kHz play out of the
/// upstream `Receiver`, which reads the stream from SDP that OpenSoundcard
/// wrote.
#[test]
fn encoded_packets_play_from_upstream_receiver() {
    for (rate, encoding, channels) in [
        (SampleRate::Hz48000, Encoding::L24, 8_u8),
        (SampleRate::Hz48000, Encoding::L16, 2),
        (SampleRate::Hz48000, Encoding::L24, 64),
        (SampleRate::Hz96000, Encoding::L24, 2),
        (SampleRate::Hz96000, Encoding::L16, 8),
        (SampleRate::Hz96000, Encoding::L24, 32),
    ] {
        let mut config = rx_config(rate, channels, 7);
        config.encoding = encoding;
        config.fit_to_mtu(1500).unwrap();
        let frames = usize::from(config.samples_per_packet);
        let count = usize::from(channels);
        config.timestamp = rtp_timestamp(MediaTime(START), 0);

        let mut audio = AudioStream::new("OpenSoundcard", SRC, GROUP);
        audio.encoding = encoding;
        audio.sample_rate = rate.hz();
        audio.channels = channels;
        audio.ptime_ms = frames as f32 * 1000.0 / rate.hz() as f32;
        let description = StreamDescription::parse(&audio.to_sdp()).unwrap();
        assert_eq!(description.rate, rate.hz());
        assert_eq!(description.encoding, encoding.try_into().unwrap());
        assert_eq!(usize::from(description.channels.get()), count);
        assert_eq!(description.packet_time.frames(rate), frames);

        let input: Vec<f32> = (0..frames * count)
            .map(|index| sample(index) as f32 / 8_388_608.0)
            .collect();
        let mut frame = vec![0; 1500];
        let (len, _) = encode_packet(&config, &input, frames, &mut frame).unwrap();
        let udp = packet::parse_udp_frame(&frame[..len]).unwrap();

        let latency = 96;
        let mut receiver = Receiver::new(&description, latency, frames);
        let now = MediaTime(START + latency);
        assert_eq!(receiver.receive(udp.payload, now), Some(0));
        let mut decoded = vec![0.0; frames * count];
        opensoundcard_aes67::pcm::decode_interleaved(
            encoding,
            count,
            rtp::parse(udp.payload).unwrap().payload,
            &mut decoded,
        )
        .unwrap();
        for (index, want) in decoded.chunks_exact(count).enumerate() {
            let got = receiver
                .present(MediaTime(now.0 + index as u64))
                .unwrap_or_else(|| panic!("{rate:?} {encoding:?} frame {index}"));
            let got: Vec<f32> = got.iter().map(|s| *s as f32 / 8_388_608.0).collect();
            assert_eq!(got, want, "{rate:?} {encoding:?} frame {index}");
        }
        assert_eq!(receiver.counters().invalid, 0);
    }
}

/// SDP written upstream at 48 and 96 kHz parses here with the same flow,
/// format and clock.
#[test]
fn upstream_sdp_parses_here() {
    for rate in RATES {
        let text =
        "v=0\r\no=- 7 9 IN IP4 192.168.1.20\r\ns=Quanta TX\r\nc=IN IP4 239.69.0.30/16\r\nt=0 0\r\n";
        let description = StreamDescription::parse(&format!(
            "{text}m=audio 5004 RTP/AVP 98\r\na=rtpmap:98 L16/{}/8\r\na=ptime:0.125\r\n\
         a=ts-refclk:ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:0\r\na=mediaclk:direct=0\r\n",
            rate.hz()
        ))
        .unwrap();
        // Round-trip through the upstream writer so the text is what Quanta sends.
        let stream = AudioStream::from_sdp(&description.to_string()).unwrap();
        assert_eq!(stream.sample_rate, rate.hz());

        assert_eq!(stream.session_name, "Quanta TX");
        assert_eq!((stream.session_id, stream.session_version), (7, 9));
        assert_eq!(
            (stream.dst_addr, stream.dst_port, stream.ttl),
            (GROUP, 5004, 16)
        );
        assert_eq!(stream.payload_type, 98);
        assert_eq!(Encoding::from(description.encoding), stream.encoding);
        assert_eq!(stream.channels, 8);
        assert_eq!(
            usize::from(stream.samples_per_packet()),
            PacketTime::Us125.frames(rate)
        );
        assert_eq!(
            StreamConfig::from_audio_stream(&stream, [0; 6], 0).sample_rate,
            rate
        );
        assert_eq!(stream.ptp_gmid.as_deref(), Some("39-A7-94-FF-FE-07-CB-D0"));
    }
}

/// L32 has no upstream codec; the conversion says so instead of guessing.
#[test]
fn l32_stays_local() {
    assert_eq!(
        quanta_aes67::pcm::Encoding::try_from(Encoding::L32),
        Err(Encoding::L32)
    );
}
