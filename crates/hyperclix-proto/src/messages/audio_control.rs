//! Receiver-to-source notifications for negotiated audio sessions.
use bytes::BufMut;

const MARKER: u8 = b'$';
const NOTIFY: u16 = 0x0022;
const HEADER_LEN: usize = 9;
const BOOLEAN: u8 = 0;
const POSITION: u8 = 9;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaybackAction {
    Pause,
    Resume,
    Previous,
    Next,
    /// Raw position in the source's wire units.
    Seek(u64),
}

impl PlaybackAction {
    /// Encode a logical frame before session protection. The sender must have
    /// negotiated a controllable source before using these notifications.
    pub fn encode_notification(self, sequence: u16) -> Vec<u8> {
        let key = match self {
            Self::Pause => "key-pause",
            Self::Resume => "key-resume",
            Self::Previous => "key-prev",
            Self::Next => "key-next",
            Self::Seek(_) => "key-seek",
        };
        let value_len = if matches!(self, Self::Seek(_)) { 8 } else { 1 };
        let payload_len = 1 + key.len() + 1 + value_len;
        let mut frame = Vec::with_capacity(HEADER_LEN + payload_len);
        frame.put_u8(MARKER);
        frame.put_u16(NOTIFY);
        frame.put_u16(sequence);
        frame.put_u32(payload_len as u32);
        frame.put_u8(key.len() as u8);
        frame.put_slice(key.as_bytes());
        if let Self::Seek(position) = self {
            frame.put_u8(POSITION);
            frame.put_u64(position);
        } else {
            frame.put_u8(BOOLEAN);
            frame.put_u8(1);
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::PlaybackAction::*;

    #[test]
    fn transport_controls_send_boolean_notifications() {
        for (action, expected) in [
            (
                Pause,
                b"$\0\x22\x12\x34\0\0\0\x0c\x09key-pause\0\x01".as_slice(),
            ),
            (Resume, b"$\0\x22\x12\x34\0\0\0\x0d\x0akey-resume\0\x01"),
            (Previous, b"$\0\x22\x12\x34\0\0\0\x0b\x08key-prev\0\x01"),
            (Next, b"$\0\x22\x12\x34\0\0\0\x0b\x08key-next\0\x01"),
        ] {
            assert_eq!(action.encode_notification(0x1234), expected);
        }
    }

    #[test]
    fn seek_keeps_all_eight_position_bytes_in_network_order() {
        assert_eq!(
            Seek(0x0102_0304_0506_0708).encode_notification(7),
            b"$\0\x22\0\x07\0\0\0\x12\x08key-seek\x09\x01\x02\x03\x04\x05\x06\x07\x08"
        );
    }
}
