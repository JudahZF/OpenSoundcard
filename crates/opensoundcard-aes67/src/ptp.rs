#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageType {
    Sync,
    DelayReq,
    FollowUp,
    DelayResp,
    Announce,
    Other(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PtpMessage {
    pub message_type: MessageType,
    pub version: u8,
    pub domain: u8,
    pub sequence_id: u16,
    pub source_port_identity: [u8; 10],
    pub grandmaster_identity: Option<[u8; 8]>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PtpStatus {
    pub domain: Option<u8>,
    pub grandmaster_identity: Option<[u8; 8]>,
    pub announce_count: u64,
    pub sync_count: u64,
    pub last_sequence_id: Option<u16>,
}

#[derive(Clone, Debug, Default)]
pub struct PtpTracker {
    status: PtpStatus,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum PtpError {
    #[error("PTP packet too short ({0} bytes)")]
    TooShort(usize),
    #[error("unsupported PTP version {0}")]
    UnsupportedVersion(u8),
    #[error("invalid PTP message length {declared} for {available} available bytes")]
    InvalidMessageLength { declared: usize, available: usize },
    #[error("PTP message type requires {required} bytes, message declares {declared}")]
    MessageTooShort { declared: usize, required: usize },
}

impl PtpTracker {
    pub fn observe(&mut self, payload: &[u8]) -> Result<PtpMessage, PtpError> {
        let message = parse(payload)?;
        if self.status.domain != Some(message.domain) {
            // The grandmaster belongs to the previous domain.
            self.status.grandmaster_identity = None;
        }
        self.status.domain = Some(message.domain);
        self.status.last_sequence_id = Some(message.sequence_id);
        match message.message_type {
            MessageType::Announce => {
                self.status.announce_count += 1;
                if let Some(identity) = message.grandmaster_identity {
                    self.status.grandmaster_identity = Some(identity);
                }
            }
            MessageType::Sync => {
                self.status.sync_count += 1;
            }
            _ => {}
        }
        Ok(message)
    }

    pub fn status(&self) -> PtpStatus {
        self.status
    }
}

pub fn parse(payload: &[u8]) -> Result<PtpMessage, PtpError> {
    if payload.len() < 34 {
        return Err(PtpError::TooShort(payload.len()));
    }
    let raw_type = payload[0] & 0x0f;
    let version = payload[1] & 0x0f;
    if version != 2 {
        return Err(PtpError::UnsupportedVersion(version));
    }
    let message_length = u16::from_be_bytes([payload[2], payload[3]]) as usize;
    if message_length < 34 || message_length > payload.len() {
        return Err(PtpError::InvalidMessageLength {
            declared: message_length,
            available: payload.len(),
        });
    }
    let message_type = match raw_type {
        0x0 => MessageType::Sync,
        0x1 => MessageType::DelayReq,
        0x8 => MessageType::FollowUp,
        0x9 => MessageType::DelayResp,
        0xb => MessageType::Announce,
        other => MessageType::Other(other),
    };
    let required_length = match message_type {
        MessageType::Sync | MessageType::DelayReq | MessageType::FollowUp => 44,
        MessageType::DelayResp => 54,
        MessageType::Announce => 64,
        MessageType::Other(_) => 34,
    };
    if message_length < required_length {
        return Err(PtpError::MessageTooShort {
            declared: message_length,
            required: required_length,
        });
    }
    let domain = payload[4];
    let mut source_port_identity = [0; 10];
    source_port_identity.copy_from_slice(&payload[20..30]);
    let sequence_id = u16::from_be_bytes([payload[30], payload[31]]);
    let grandmaster_identity = if matches!(message_type, MessageType::Announce) {
        let mut identity = [0; 8];
        identity.copy_from_slice(&payload[53..61]);
        Some(identity)
    } else {
        None
    };

    Ok(PtpMessage {
        message_type,
        version,
        domain,
        sequence_id,
        source_port_identity,
        grandmaster_identity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_announce_and_sync() {
        let mut announce = [0; 64];
        announce[0] = 0x0b;
        announce[1] = 0x02;
        announce[2..4].copy_from_slice(&64_u16.to_be_bytes());
        announce[4] = 24;
        announce[20..30].copy_from_slice(&[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0, 1]);
        announce[30..32].copy_from_slice(&7_u16.to_be_bytes());
        announce[53..61].copy_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7]);

        let mut tracker = PtpTracker::default();
        let message = tracker.observe(&announce).unwrap();
        assert_eq!(message.message_type, MessageType::Announce);
        assert_eq!(
            message.source_port_identity,
            [0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0, 1]
        );
        assert_eq!(message.sequence_id, 7);
        assert_eq!(tracker.status().domain, Some(24));
        assert_eq!(
            tracker.status().grandmaster_identity,
            Some([0, 1, 2, 3, 4, 5, 6, 7])
        );
        assert_eq!(tracker.status().announce_count, 1);

        let mut sync = [0; 44];
        sync[0] = 0x00;
        sync[1] = 0x02;
        sync[2..4].copy_from_slice(&44_u16.to_be_bytes());
        sync[4] = 24;
        tracker.observe(&sync).unwrap();
        assert_eq!(tracker.status().sync_count, 1);
        assert_eq!(
            tracker.status().grandmaster_identity,
            Some([0, 1, 2, 3, 4, 5, 6, 7])
        );

        sync[4] = 7;
        tracker.observe(&sync).unwrap();
        assert_eq!(tracker.status().domain, Some(7));
        assert_eq!(tracker.status().grandmaster_identity, None);
    }

    #[test]
    fn validates_declared_and_type_specific_lengths() {
        let mut sync = [0; 44];
        sync[1] = 2;
        sync[2..4].copy_from_slice(&45_u16.to_be_bytes());
        assert_eq!(
            parse(&sync),
            Err(PtpError::InvalidMessageLength {
                declared: 45,
                available: 44,
            })
        );

        let mut announce = [0; 64];
        announce[0] = 0x0b;
        announce[1] = 2;
        announce[2..4].copy_from_slice(&63_u16.to_be_bytes());
        assert_eq!(
            parse(&announce),
            Err(PtpError::MessageTooShort {
                declared: 63,
                required: 64,
            })
        );
    }
}
