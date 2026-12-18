use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};

pub const SAP_PORT: u16 = 9875;
pub const SAP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 255);

const SDP_CONTENT_TYPE: &str = "application/sdp";
const VERSION_SHIFT: u8 = 5;
const FLAG_ADDR_IPV6: u8 = 1 << 4;
const FLAG_DELETE: u8 = 1 << 2;
const FLAG_ENCRYPTED: u8 = 1 << 1;
const FLAG_COMPRESSED: u8 = 1 << 0;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SapKind {
    Announce,
    Delete,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SapPacket {
    pub kind: SapKind,
    pub msg_id_hash: u16,
    pub source: Ipv4Addr,
    pub sdp: String,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum SapError {
    #[error("datagram too short ({0} bytes)")]
    TooShort(usize),
    #[error("unsupported SAP version {0}")]
    Version(u8),
    #[error("IPv6 SAP source is not supported")]
    Ipv6Source,
    #[error("encrypted SAP packet is not supported")]
    Encrypted,
    #[error("compressed SAP packet is not supported")]
    Compressed,
    #[error("unsupported content type '{0}'")]
    ContentType(String),
    #[error("payload is not valid UTF-8")]
    NotUtf8,
}

impl SapPacket {
    pub fn announce(source: Ipv4Addr, sdp: impl Into<String>) -> Self {
        let sdp = sdp.into();
        Self {
            kind: SapKind::Announce,
            msg_id_hash: origin_hash(&sdp),
            source,
            sdp,
        }
    }

    pub fn delete(source: Ipv4Addr, sdp: impl Into<String>) -> Self {
        let sdp = sdp.into();
        Self {
            kind: SapKind::Delete,
            msg_id_hash: origin_hash(&sdp),
            source,
            sdp: sdp
                .lines()
                .find(|line| line.starts_with("o="))
                .map(|origin| format!("{origin}\r\n"))
                .unwrap_or(sdp),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(8 + SDP_CONTENT_TYPE.len() + 1 + self.sdp.len());
        let mut byte0 = 1 << VERSION_SHIFT;
        if self.kind == SapKind::Delete {
            byte0 |= FLAG_DELETE;
        }
        output.push(byte0);
        output.push(0);
        output.extend_from_slice(&self.msg_id_hash.to_be_bytes());
        output.extend_from_slice(&self.source.octets());
        output.extend_from_slice(SDP_CONTENT_TYPE.as_bytes());
        output.push(0);
        output.extend_from_slice(self.sdp.as_bytes());
        output
    }

    pub fn decode(input: &[u8]) -> Result<Self, SapError> {
        if input.len() < 8 {
            return Err(SapError::TooShort(input.len()));
        }
        let byte0 = input[0];
        let version = byte0 >> VERSION_SHIFT;
        if version != 1 {
            return Err(SapError::Version(version));
        }
        if byte0 & FLAG_ADDR_IPV6 != 0 {
            return Err(SapError::Ipv6Source);
        }
        if byte0 & FLAG_ENCRYPTED != 0 {
            return Err(SapError::Encrypted);
        }
        if byte0 & FLAG_COMPRESSED != 0 {
            return Err(SapError::Compressed);
        }

        let kind = if byte0 & FLAG_DELETE != 0 {
            SapKind::Delete
        } else {
            SapKind::Announce
        };
        let auth_len = input[1] as usize * 4;
        let msg_id_hash = u16::from_be_bytes([input[2], input[3]]);
        let source = Ipv4Addr::new(input[4], input[5], input[6], input[7]);
        let mut pos = 8 + auth_len;
        if pos > input.len() {
            return Err(SapError::TooShort(input.len()));
        }

        let rest = &input[pos..];
        if rest.starts_with(b"v=") || (kind == SapKind::Delete && rest.starts_with(b"o=")) {
            // SAP permits omitting the MIME string when the body starts with SDP.
        } else if let Some(nul) = rest.iter().position(|byte| *byte == 0) {
            let content_type = std::str::from_utf8(&rest[..nul]).map_err(|_| SapError::NotUtf8)?;
            if !content_type.eq_ignore_ascii_case(SDP_CONTENT_TYPE) {
                return Err(SapError::ContentType(content_type.to_string()));
            }
            pos += nul + 1;
        } else {
            return Err(SapError::ContentType("<unterminated>".into()));
        }

        let sdp = std::str::from_utf8(&input[pos..])
            .map_err(|_| SapError::NotUtf8)?
            .to_string();
        Ok(Self {
            kind,
            msg_id_hash,
            source,
            sdp,
        })
    }
}

/// SAP identifies a particular version of the complete announcement.
pub fn origin_hash(sdp: &str) -> u16 {
    let mut hash = 0x811c_9dc5_u32;
    for byte in sdp.bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    (((hash >> 16) ^ (hash & 0xffff)) as u16).max(1)
}

pub struct SapSender {
    socket: UdpSocket,
    dest: SocketAddrV4,
    source: Ipv4Addr,
}

impl SapSender {
    pub fn new(socket: UdpSocket, dest: SocketAddrV4, source: Ipv4Addr) -> Self {
        Self {
            socket,
            dest,
            source,
        }
    }

    pub fn to_default_group(socket: UdpSocket, source: Ipv4Addr) -> Self {
        Self::new(socket, SocketAddrV4::new(SAP_GROUP, SAP_PORT), source)
    }

    pub fn announce(&self, sdp: &str) -> io::Result<()> {
        self.send(&SapPacket::announce(self.source, sdp))
    }

    pub fn delete(&self, sdp: &str) -> io::Result<()> {
        self.send(&SapPacket::delete(self.source, sdp))
    }

    fn send(&self, packet: &SapPacket) -> io::Result<()> {
        let bytes = packet.encode();
        let sent = self.socket.send_to(&bytes, self.dest)?;
        if sent == bytes.len() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::WriteZero, "short SAP send"))
        }
    }
}

pub struct SapListener {
    socket: UdpSocket,
    buffer: Vec<u8>,
}

impl SapListener {
    pub fn new(socket: UdpSocket) -> Self {
        Self {
            socket,
            buffer: vec![0; 4096],
        }
    }

    pub fn socket(&self) -> &UdpSocket {
        &self.socket
    }

    pub fn recv(&mut self) -> io::Result<Option<SapPacket>> {
        let (len, _) = self.socket.recv_from(&mut self.buffer)?;
        Ok(SapPacket::decode(&self.buffer[..len]).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\no=- 5 5 IN IP4 192.168.1.1\r\ns=x\r\n";

    #[test]
    fn announce_and_delete_round_trip() {
        let source = Ipv4Addr::new(192, 168, 1, 1);
        let announce = SapPacket::announce(source, SDP);
        let delete = SapPacket::delete(source, SDP);

        assert_eq!(SapPacket::decode(&announce.encode()).unwrap(), announce);
        assert_eq!(SapPacket::decode(&delete.encode()).unwrap(), delete);
        assert_eq!(delete.sdp, "o=- 5 5 IN IP4 192.168.1.1\r\n");
        assert_eq!(announce.msg_id_hash, delete.msg_id_hash);
        let moved = format!("{SDP}c=IN IP4 239.69.0.3/32\r\n");
        assert_ne!(
            announce.msg_id_hash,
            SapPacket::announce(source, moved).msg_id_hash
        );
        assert_eq!(
            announce.msg_id_hash,
            SapPacket::announce(source, SDP).msg_id_hash
        );
    }

    #[test]
    fn decodes_sdp_without_content_type() {
        let mut bytes = vec![0x20, 0, 0x12, 0x34, 192, 168, 1, 1];
        bytes.extend_from_slice(SDP.as_bytes());
        let packet = SapPacket::decode(&bytes).unwrap();
        assert_eq!(packet.sdp, SDP);
        assert_eq!(packet.msg_id_hash, 0x1234);
    }
}
