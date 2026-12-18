use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr};

use sdp_rs::lines::Attribute;
use sdp_rs::{MediaDescription, SessionDescription};

use crate::pcm::Encoding;

#[derive(Debug, Clone, PartialEq)]
pub struct AudioStream {
    pub session_name: String,
    pub origin_addr: Ipv4Addr,
    pub session_id: u64,
    pub session_version: u64,
    pub dst_addr: Ipv4Addr,
    pub dst_port: u16,
    pub ttl: u8,
    pub payload_type: u8,
    pub encoding: Encoding,
    pub sample_rate: u32,
    pub channels: u8,
    pub ptime_ms: f32,
    pub ptp_gmid: Option<String>,
    pub ptp_domain: Option<u8>,
    pub sync_time: Option<u32>,
}

impl AudioStream {
    pub fn new(session_name: impl Into<String>, origin_addr: Ipv4Addr, dst_addr: Ipv4Addr) -> Self {
        Self {
            session_name: session_name.into(),
            origin_addr,
            session_id: 0,
            session_version: 0,
            dst_addr,
            dst_port: crate::DEFAULT_RTP_PORT,
            ttl: 32,
            payload_type: crate::DEFAULT_PAYLOAD_TYPE,
            encoding: Encoding::L24,
            sample_rate: crate::AES67_SAMPLE_RATE,
            channels: 2,
            ptime_ms: 1.0,
            ptp_gmid: None,
            ptp_domain: None,
            sync_time: None,
        }
    }

    pub fn to_sdp(&self) -> String {
        to_sdp(self)
    }

    pub fn from_sdp(sdp: &str) -> Result<Self, SdpError> {
        from_sdp(sdp)
    }

    pub fn samples_per_packet(&self) -> u16 {
        ((self.sample_rate as f32 * self.ptime_ms) / 1000.0)
            .round()
            .clamp(1.0, u16::MAX as f32) as u16
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SdpError {
    #[error("malformed SDP: {0}")]
    Malformed(String),
    #[error("no audio media description")]
    NoAudio,
    #[error("missing {0}")]
    Missing(&'static str),
    #[error("unsupported: {0}")]
    Unsupported(String),
}

pub fn to_sdp(stream: &AudioStream) -> String {
    let mut out = String::with_capacity(320);
    let _ = write!(out, "v=0\r\n");
    let _ = write!(
        out,
        "o=- {} {} IN IP4 {}\r\n",
        stream.session_id, stream.session_version, stream.origin_addr
    );
    let _ = write!(out, "s={}\r\n", stream.session_name);
    let _ = write!(out, "c=IN IP4 {}/{}\r\n", stream.dst_addr, stream.ttl);
    let _ = write!(out, "t=0 0\r\n");
    if let Some(domain) = stream.ptp_domain {
        let _ = write!(out, "a=clock-domain:PTPv2 {domain}\r\n");
    }
    let _ = write!(
        out,
        "m=audio {} RTP/AVP {}\r\n",
        stream.dst_port, stream.payload_type
    );
    let _ = write!(
        out,
        "a=rtpmap:{} {}/{}/{}\r\n",
        stream.payload_type,
        stream.encoding.name(),
        stream.sample_rate,
        stream.channels
    );
    let _ = write!(out, "a=ptime:{}\r\n", fmt_ptime(stream.ptime_ms));
    if let Some(gmid) = &stream.ptp_gmid {
        let domain = stream.ptp_domain.unwrap_or(0);
        let _ = write!(out, "a=ts-refclk:ptp=IEEE1588-2008:{gmid}:{domain}\r\n");
    }
    let _ = write!(out, "a=mediaclk:direct=0\r\n");
    if let Some(sync_time) = stream.sync_time {
        let _ = write!(out, "a=sync-time:{sync_time}\r\n");
    }
    out
}

pub fn from_sdp(sdp: &str) -> Result<AudioStream, SdpError> {
    let session = SessionDescription::try_from(sdp)
        .map_err(|error| SdpError::Malformed(error.to_string()))?;
    let media = session
        .media_descriptions
        .iter()
        .find(|media| media.media.media.to_string() == "audio")
        .ok_or(SdpError::NoAudio)?;
    let origin_addr = require_ipv4(session.origin.unicast_address, "o= unicast-address")?;

    let connection = media
        .connections
        .first()
        .or(session.connection.as_ref())
        .ok_or(SdpError::Missing("c= connection"))?;
    let dst_addr = require_ipv4(connection.connection_address.base, "c= address")?;
    if !dst_addr.is_multicast() {
        return Err(SdpError::Unsupported(format!(
            "destination {dst_addr} is not multicast"
        )));
    }

    let payload_type = first_fmt(&media.media.fmt)?;
    let rtpmap = find_rtpmap(media, payload_type)?;
    let encoding = Encoding::from_name(&rtpmap.encoding_name)
        .ok_or_else(|| SdpError::Unsupported(format!("encoding {}", rtpmap.encoding_name)))?;
    let channels = rtpmap.encoding_params.unwrap_or(1);
    let channels = u8::try_from(channels)
        .ok()
        .filter(|channels| (1..=crate::MAX_CHANNELS).contains(channels))
        .ok_or_else(|| SdpError::Unsupported(format!("{channels} channels")))?;
    let sample_rate = u32::try_from(rtpmap.clock_rate)
        .ok()
        .and_then(crate::SampleRate::from_hz)
        .ok_or_else(|| SdpError::Unsupported(format!("sample rate {}", rtpmap.clock_rate)))?
        .hz();
    let ptime_ms = attrs(media, &session)
        .find_map(|attr| match attr {
            Attribute::Ptime(value) => Some(*value),
            _ => None,
        })
        .unwrap_or(1.0);
    let ptp_gmid = attrs(media, &session).find_map(|attr| match attr {
        Attribute::Other(key, Some(value)) if key.eq_ignore_ascii_case("ts-refclk") => {
            parse_gmid(value)
        }
        _ => None,
    });
    let ptp_domain = attrs(media, &session).find_map(|attr| match attr {
        Attribute::Other(key, Some(value)) if key.eq_ignore_ascii_case("clock-domain") => {
            parse_clock_domain(value)
        }
        _ => None,
    });
    let sync_time = attrs(media, &session).find_map(|attr| match attr {
        Attribute::Other(key, Some(value)) if key.eq_ignore_ascii_case("sync-time") => {
            value.trim().parse().ok()
        }
        _ => None,
    });

    Ok(AudioStream {
        session_name: session.session_name.value().to_string(),
        origin_addr,
        session_id: session.origin.sess_id.parse().unwrap_or(0),
        session_version: session.origin.sess_version.parse().unwrap_or(0),
        dst_addr,
        dst_port: media.media.port,
        ttl: connection.connection_address.ttl.unwrap_or(32).min(255) as u8,
        payload_type,
        encoding,
        sample_rate,
        channels,
        ptime_ms,
        ptp_gmid,
        ptp_domain,
        sync_time,
    })
}

fn attrs<'a>(
    media: &'a MediaDescription,
    session: &'a SessionDescription,
) -> impl Iterator<Item = &'a Attribute> {
    media.attributes.iter().chain(session.attributes.iter())
}

fn fmt_ptime(ms: f32) -> String {
    if ms.fract() == 0.0 {
        format!("{}", ms as i64)
    } else {
        let value = format!("{ms:.4}");
        value
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

fn first_fmt(fmt: &str) -> Result<u8, SdpError> {
    fmt.split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .filter(|payload_type| *payload_type <= 127)
        .ok_or(SdpError::Missing("m= payload type"))
}

fn find_rtpmap(
    media: &MediaDescription,
    payload_type: u8,
) -> Result<&sdp_rs::lines::attribute::Rtpmap, SdpError> {
    media
        .attributes
        .iter()
        .find_map(|attr| match attr {
            Attribute::Rtpmap(rtpmap) if rtpmap.payload_type == u32::from(payload_type) => {
                Some(rtpmap)
            }
            _ => None,
        })
        .ok_or(SdpError::Missing("a=rtpmap"))
}

fn parse_clock_domain(value: &str) -> Option<u8> {
    let mut parts = value.split_whitespace();
    match parts.next() {
        Some(source) if source.eq_ignore_ascii_case("PTPv2") => parts.next()?.parse().ok(),
        _ => None,
    }
}

fn parse_gmid(value: &str) -> Option<String> {
    let rest = value.strip_prefix("ptp=")?;
    let (_, tail) = rest.split_once(':')?;
    match tail.rsplit_once(':') {
        Some((gmid, _)) => Some(gmid.to_string()),
        None => Some(tail.to_string()),
    }
}

fn require_ipv4(ip: IpAddr, label: &'static str) -> Result<Ipv4Addr, SdpError> {
    match ip {
        IpAddr::V4(ip) => Ok(ip),
        IpAddr::V6(_) => Err(SdpError::Unsupported(format!("{label} is IPv6"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> AudioStream {
        AudioStream {
            session_name: "OpenSoundcard AES67 TX".into(),
            origin_addr: Ipv4Addr::new(192, 168, 1, 10),
            session_id: 42,
            session_version: 43,
            dst_addr: Ipv4Addr::new(239, 69, 0, 2),
            dst_port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels: 8,
            ptime_ms: 1.0,
            ptp_gmid: Some("00-1D-C1-FF-FE-01-02-03".into()),
            ptp_domain: Some(7),
            sync_time: Some(1234),
        }
    }

    #[test]
    fn generates_and_parses_aes67_sdp() {
        let sdp = stream().to_sdp();
        assert!(sdp.contains("a=rtpmap:97 L24/48000/8\r\n"));
        assert!(sdp.contains("a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-01-02-03:7\r\n"));
        assert!(sdp.contains("a=clock-domain:PTPv2 7\r\n"));
        let parsed = AudioStream::from_sdp(&sdp).unwrap();
        assert_eq!(parsed, stream());
        assert_eq!(parsed.samples_per_packet(), 48);
    }

    #[test]
    fn parses_96k_and_rejects_non_multicast_or_other_rates() {
        let sdp = stream().to_sdp().replace("239.69.0.2", "192.168.1.30");
        assert!(matches!(
            AudioStream::from_sdp(&sdp),
            Err(SdpError::Unsupported(_))
        ));
        let mut high = stream();
        high.sample_rate = 96_000;
        let sdp = high.to_sdp();
        assert!(sdp.contains("a=rtpmap:97 L24/96000/8\r\n"));
        let parsed = AudioStream::from_sdp(&sdp).unwrap();
        assert_eq!(parsed, high);
        assert_eq!(parsed.samples_per_packet(), 96);

        let sdp = stream().to_sdp().replace("L24/48000/8", "L24/44100/8");
        assert!(matches!(
            AudioStream::from_sdp(&sdp),
            Err(SdpError::Unsupported(_))
        ));
    }

    #[test]
    fn rejects_bad_channels_payload_type_and_unmatched_rtpmap() {
        let sdp = stream().to_sdp();
        let mono = sdp.replace("L24/48000/8", "L24/48000");
        assert_eq!(AudioStream::from_sdp(&mono).unwrap().channels, 1);
        for channels in ["L24/48000/0", "L24/48000/129", "L24/48000/300"] {
            assert!(matches!(
                AudioStream::from_sdp(&sdp.replace("L24/48000/8", channels)),
                Err(SdpError::Unsupported(_))
            ));
        }
        assert!(matches!(
            AudioStream::from_sdp(&sdp.replace("97", "200")),
            Err(SdpError::Missing("m= payload type"))
        ));
        assert!(matches!(
            AudioStream::from_sdp(&sdp.replace("rtpmap:97", "rtpmap:98")),
            Err(SdpError::Missing("a=rtpmap"))
        ));
    }
}
