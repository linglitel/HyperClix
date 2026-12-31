//! Device profile and remote ringer packets on the shared phone control channel.

use crate::Result;
use anyhow::{bail, ensure};

const PROFILE: u8 = 2;
const RINGER: u8 = 3;
const PROFILE_REPLY: u8 = 5;
const RINGER_REPLY: u8 = 6;
const REQUEST: u8 = 0;
const RESPONSE: u8 = 1;
const BATTERY: u8 = 0x80;
const START: u8 = 1;
const STOP: u8 = 2;
const STATUS: u8 = 3;
const NOTIFY: u8 = 4;
const RINGING: u16 = 100;
const STOPPED: u16 = 101;
const STOP_REASONS: std::ops::RangeInclusive<u16> = 300..=303;

pub const QUERY_BATTERY: [u8; 3] = [PROFILE, REQUEST, BATTERY];
pub const QUERY_RING: [u8; 3] = [RINGER, REQUEST, STATUS];

pub fn ring_request(enabled: bool, name: &str) -> Vec<u8> {
    if !enabled {
        return vec![RINGER, REQUEST, STOP];
    }
    // The display label has two slash-separated UTF-8 fields.
    let mut packet = vec![RINGER, REQUEST, START];
    packet.extend_from_slice(b"HyperClix/");
    packet.extend_from_slice(name.replace(['/', '\0'], " ").as_bytes());
    packet
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhoneReply {
    Battery(Battery),
    RingStatus(bool),
    RingAck { enabled: bool, code: u16 },
}

/// Other features multiplex their own messages on this channel.
pub fn decode(data: &[u8]) -> Result<Option<PhoneReply>> {
    match *data {
        [PROFILE_REPLY, RESPONSE, flags, percent, power, ..] if flags & BATTERY != 0 => {
            ensure!(percent <= 100 && power <= 1, "invalid phone battery fields");
            Ok(Some(PhoneReply::Battery(Battery {
                percent,
                charging: power == 1,
            })))
        }
        [PROFILE_REPLY, RESPONSE, flags, ..] if flags & BATTERY != 0 => {
            bail!("truncated phone battery reply")
        }
        [RINGER_REPLY, RESPONSE, op, ref bytes @ ..] => {
            let code = match *bytes {
                [byte] => u16::from(byte),
                [hi, lo] => u16::from_be_bytes([hi, lo]),
                _ => bail!("invalid ringer status length"),
            };
            Ok(match op {
                START | STOP => Some(PhoneReply::RingAck {
                    enabled: op == START,
                    code,
                }),
                STATUS | NOTIFY => match code {
                    RINGING => Some(PhoneReply::RingStatus(true)),
                    n if n == STOPPED || STOP_REASONS.contains(&n) => {
                        Some(PhoneReply::RingStatus(false))
                    }
                    _ => None,
                },
                _ => None,
            })
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_checks_presence_range_and_padding() -> Result<()> {
        assert_eq!(QUERY_BATTERY, [2, 0, 128]);
        assert_eq!(
            decode(&[5, 1, 128, 20, 0, 0, 0, 0, 0, 0, 0])?,
            Some(PhoneReply::Battery(Battery {
                percent: 20,
                charging: false
            }))
        );
        assert_eq!(decode(&[5, 1, 0, 50, 1])?, None);
        assert!(decode(&[5, 1, 128, 50]).is_err());
        assert!(decode(&[5, 1, 128, 101, 1]).is_err());
        Ok(())
    }

    #[test]
    fn ringer_separates_command_results_from_state_changes() -> Result<()> {
        assert_eq!(QUERY_RING, [3, 0, 3]);
        assert_eq!(ring_request(true, "PC"), b"\x03\0\x01HyperClix/PC");
        assert_eq!(ring_request(false, "PC"), [3, 0, 2]);
        assert_eq!(
            decode(&[6, 1, 3, 101])?,
            Some(PhoneReply::RingStatus(false))
        );
        assert_eq!(decode(&[6, 1, 4, 100])?, Some(PhoneReply::RingStatus(true)));
        assert_eq!(
            decode(&[6, 1, 4, 1, 44])?,
            Some(PhoneReply::RingStatus(false))
        );
        assert_eq!(
            decode(&[6, 1, 1, 0])?,
            Some(PhoneReply::RingAck {
                enabled: true,
                code: 0
            })
        );
        assert_eq!(decode(&[6, 1, 3, 201])?, None);
        assert!(decode(&[6, 1, 3]).is_err());
        Ok(())
    }
}
