use std::net::Ipv4Addr;

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_VLAN: u16 = 0x8100;
pub const IPV4_PROTOCOL_UDP: u8 = 17;
pub const ETHERNET_HEADER_LEN: usize = 14;
pub const VLAN_TAG_LEN: usize = 4;
pub const IPV4_HEADER_LEN: usize = 20;
pub const UDP_HEADER_LEN: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UdpFrame<'a> {
    pub dst_mac: [u8; 6],
    pub src_mac: [u8; 6],
    pub vlan_tci: Option<u16>,
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UdpFrameConfig {
    pub dst_mac: [u8; 6],
    pub src_mac: [u8; 6],
    pub vlan_tci: Option<u16>,
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
    pub identification: u16,
    pub ttl: u8,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum PacketError {
    #[error("frame too short ({0} bytes)")]
    TooShort(usize),
    #[error("unsupported ethertype 0x{0:04x}")]
    UnsupportedEthertype(u16),
    #[error("invalid IPv4 version/header")]
    InvalidIpv4Header,
    #[error("IPv4 packet is not UDP (protocol {0})")]
    NotUdp(u8),
    #[error("IPv4 total length exceeds frame")]
    Ipv4LengthOverflow,
    #[error("IPv4 header checksum failed")]
    BadIpv4Checksum,
    #[error("UDP length exceeds IPv4 payload")]
    UdpLengthOverflow,
    #[error("UDP checksum failed")]
    BadUdpChecksum,
    #[error("output buffer too small")]
    OutputTooSmall,
    #[error("payload too large")]
    PayloadTooLarge,
}

pub fn parse_udp_frame(frame: &[u8]) -> Result<UdpFrame<'_>, PacketError> {
    if frame.len() < ETHERNET_HEADER_LEN {
        return Err(PacketError::TooShort(frame.len()));
    }

    let dst_mac = mac(&frame[0..6]);
    let src_mac = mac(&frame[6..12]);
    let mut ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let mut offset = ETHERNET_HEADER_LEN;
    let vlan_tci = if ethertype == ETHERTYPE_VLAN {
        if frame.len() < ETHERNET_HEADER_LEN + VLAN_TAG_LEN {
            return Err(PacketError::TooShort(frame.len()));
        }
        let tci = u16::from_be_bytes([frame[14], frame[15]]);
        ethertype = u16::from_be_bytes([frame[16], frame[17]]);
        offset += VLAN_TAG_LEN;
        Some(tci)
    } else {
        None
    };

    if ethertype != ETHERTYPE_IPV4 {
        return Err(PacketError::UnsupportedEthertype(ethertype));
    }
    if frame.len() < offset + IPV4_HEADER_LEN {
        return Err(PacketError::TooShort(frame.len()));
    }

    let ip = &frame[offset..];
    let version = ip[0] >> 4;
    let ihl = (ip[0] & 0x0f) as usize * 4;
    if version != 4 || ihl < IPV4_HEADER_LEN || ip.len() < ihl {
        return Err(PacketError::InvalidIpv4Header);
    }
    let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if total_len < ihl + UDP_HEADER_LEN || total_len > ip.len() {
        return Err(PacketError::Ipv4LengthOverflow);
    }
    if checksum(&ip[..ihl]) != 0 {
        return Err(PacketError::BadIpv4Checksum);
    }
    let protocol = ip[9];
    if protocol != IPV4_PROTOCOL_UDP {
        return Err(PacketError::NotUdp(protocol));
    }

    let src_ip = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
    let dst_ip = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
    let udp = &ip[ihl..total_len];
    let udp_len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
    if udp_len < UDP_HEADER_LEN || udp_len > udp.len() {
        return Err(PacketError::UdpLengthOverflow);
    }
    let checksum_value = u16::from_be_bytes([udp[6], udp[7]]);
    if checksum_value != 0 && udp_checksum(src_ip, dst_ip, &udp[..udp_len]) != 0 {
        return Err(PacketError::BadUdpChecksum);
    }

    Ok(UdpFrame {
        dst_mac,
        src_mac,
        vlan_tci,
        src_ip,
        dst_ip,
        src_port: u16::from_be_bytes([udp[0], udp[1]]),
        dst_port: u16::from_be_bytes([udp[2], udp[3]]),
        payload: &udp[UDP_HEADER_LEN..udp_len],
    })
}

pub fn build_udp_frame(
    config: UdpFrameConfig,
    payload: &[u8],
    output: &mut [u8],
) -> Result<usize, PacketError> {
    let payload_offset = udp_payload_offset(config.vlan_tci);
    let frame_len = payload_offset
        .checked_add(payload.len())
        .ok_or(PacketError::PayloadTooLarge)?;
    if output.len() < frame_len {
        return Err(PacketError::OutputTooSmall);
    }
    output[payload_offset..frame_len].copy_from_slice(payload);
    build_udp_frame_in_place(config, payload.len(), output)
}

/// Finish an Ethernet/IPv4/UDP frame whose payload is already stored at
/// [`udp_payload_offset`]. This permits callers to encode directly into the
/// final packet buffer without per-packet scratch allocations.
pub fn build_udp_frame_in_place(
    config: UdpFrameConfig,
    payload_len: usize,
    output: &mut [u8],
) -> Result<usize, PacketError> {
    let ip_total_len = IPV4_HEADER_LEN
        .checked_add(UDP_HEADER_LEN)
        .and_then(|len| len.checked_add(payload_len))
        .ok_or(PacketError::PayloadTooLarge)?;
    if ip_total_len > u16::MAX as usize {
        return Err(PacketError::PayloadTooLarge);
    }

    let ethernet_len = ethernet_header_len(config.vlan_tci);
    let frame_len = ethernet_len + ip_total_len;
    if output.len() < frame_len {
        return Err(PacketError::OutputTooSmall);
    }

    output[..ethernet_len + IPV4_HEADER_LEN + UDP_HEADER_LEN].fill(0);
    output[..6].copy_from_slice(&config.dst_mac);
    output[6..12].copy_from_slice(&config.src_mac);
    let ip_offset = if let Some(tci) = config.vlan_tci {
        output[12..14].copy_from_slice(&ETHERTYPE_VLAN.to_be_bytes());
        output[14..16].copy_from_slice(&tci.to_be_bytes());
        output[16..18].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        ETHERNET_HEADER_LEN + VLAN_TAG_LEN
    } else {
        output[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        ETHERNET_HEADER_LEN
    };

    let ip = &mut output[ip_offset..ip_offset + ip_total_len];
    ip[0] = 0x45;
    ip[1] = 0;
    ip[2..4].copy_from_slice(&(ip_total_len as u16).to_be_bytes());
    ip[4..6].copy_from_slice(&config.identification.to_be_bytes());
    ip[6..8].copy_from_slice(&0x4000_u16.to_be_bytes());
    ip[8] = config.ttl;
    ip[9] = IPV4_PROTOCOL_UDP;
    ip[12..16].copy_from_slice(&config.src_ip.octets());
    ip[16..20].copy_from_slice(&config.dst_ip.octets());
    let ip_checksum = checksum(&ip[..IPV4_HEADER_LEN]);
    ip[10..12].copy_from_slice(&ip_checksum.to_be_bytes());

    let udp_offset = IPV4_HEADER_LEN;
    let udp_len = UDP_HEADER_LEN + payload_len;
    ip[udp_offset..udp_offset + 2].copy_from_slice(&config.src_port.to_be_bytes());
    ip[udp_offset + 2..udp_offset + 4].copy_from_slice(&config.dst_port.to_be_bytes());
    ip[udp_offset + 4..udp_offset + 6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    let udp_checksum = udp_checksum(
        config.src_ip,
        config.dst_ip,
        &ip[udp_offset..udp_offset + udp_len],
    );
    ip[udp_offset + 6..udp_offset + 8]
        .copy_from_slice(&normalize_udp_checksum(udp_checksum).to_be_bytes());

    Ok(frame_len)
}

pub const fn ethernet_header_len(vlan_tci: Option<u16>) -> usize {
    ETHERNET_HEADER_LEN + if vlan_tci.is_some() { VLAN_TAG_LEN } else { 0 }
}

pub const fn udp_payload_offset(vlan_tci: Option<u16>) -> usize {
    ethernet_header_len(vlan_tci) + IPV4_HEADER_LEN + UDP_HEADER_LEN
}

pub fn multicast_mac(ip: Ipv4Addr) -> [u8; 6] {
    let octets = ip.octets();
    [0x01, 0x00, 0x5e, octets[1] & 0x7f, octets[2], octets[3]]
}

pub fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = ones_complement_sum(bytes, 0);
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

pub fn udp_checksum(src_ip: Ipv4Addr, dst_ip: Ipv4Addr, udp: &[u8]) -> u16 {
    let mut pseudo = Vec::with_capacity(12 + udp.len() + udp.len() % 2);
    pseudo.extend_from_slice(&src_ip.octets());
    pseudo.extend_from_slice(&dst_ip.octets());
    pseudo.push(0);
    pseudo.push(IPV4_PROTOCOL_UDP);
    pseudo.extend_from_slice(&(udp.len() as u16).to_be_bytes());
    pseudo.extend_from_slice(udp);
    checksum(&pseudo)
}

fn normalize_udp_checksum(checksum: u16) -> u16 {
    if checksum == 0 {
        0xffff
    } else {
        checksum
    }
}

fn ones_complement_sum(bytes: &[u8], mut sum: u32) -> u32 {
    let mut chunks = bytes.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += (last as u32) << 8;
    }
    sum
}

fn mac(bytes: &[u8]) -> [u8; 6] {
    let mut out = [0; 6];
    out.copy_from_slice(bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_ipv4_multicast_mac() {
        assert_eq!(
            multicast_mac(Ipv4Addr::new(239, 69, 0, 2)),
            [0x01, 0x00, 0x5e, 0x45, 0x00, 0x02]
        );
    }

    #[test]
    fn builds_and_validates_udp_frame_with_checksums() {
        let config = UdpFrameConfig {
            dst_mac: multicast_mac(Ipv4Addr::new(239, 69, 0, 2)),
            src_mac: [0x02, 0x4f, 0x53, 0x43, 0, 1],
            vlan_tci: None,
            src_ip: Ipv4Addr::new(192, 168, 1, 10),
            dst_ip: Ipv4Addr::new(239, 69, 0, 2),
            src_port: 5004,
            dst_port: 5004,
            identification: 7,
            ttl: 32,
        };
        let mut frame = [0; 128];
        let len = build_udp_frame(config, b"hello", &mut frame).unwrap();
        let parsed = parse_udp_frame(&frame[..len]).unwrap();
        assert_eq!(parsed.src_mac, config.src_mac);
        assert_eq!(parsed.dst_mac, config.dst_mac);
        assert_eq!(parsed.src_ip, config.src_ip);
        assert_eq!(parsed.dst_ip, config.dst_ip);
        assert_eq!(parsed.payload, b"hello");

        frame[24] ^= 0xff;
        assert!(matches!(
            parse_udp_frame(&frame[..len]),
            Err(PacketError::BadIpv4Checksum)
        ));
    }

    #[test]
    fn builds_vlan_frame() {
        let config = UdpFrameConfig {
            dst_mac: [1, 0, 0x5e, 1, 2, 3],
            src_mac: [2, 3, 4, 5, 6, 7],
            vlan_tci: Some(100),
            src_ip: Ipv4Addr::new(10, 0, 0, 1),
            dst_ip: Ipv4Addr::new(239, 1, 2, 3),
            src_port: 1000,
            dst_port: 5004,
            identification: 1,
            ttl: 16,
        };
        let mut frame = [0; 96];
        let len = build_udp_frame(config, &[1, 2, 3], &mut frame).unwrap();
        let parsed = parse_udp_frame(&frame[..len]).unwrap();
        assert_eq!(parsed.vlan_tci, Some(100));
        assert_eq!(parsed.payload, [1, 2, 3]);
    }
}
