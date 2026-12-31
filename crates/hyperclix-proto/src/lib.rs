//! Pure wire formats and frozen `prost` schemas. Protocol modules never perform I/O.
pub type Result<T> = anyhow::Result<T>;

pub mod capabilities;
pub mod messages;
pub mod wire;

/// MessageCenter Networking module-1 envelope wrapper.
pub(crate) mod message_center {
    use crate::wire::lyra::{MessageCenterBody, MessageCenterNetworkingFrame};
    use prost::Message as _;

    /// Wrap a MessageCenter payload in the Networking module-1 envelope.
    pub fn networking_frame(body: &[u8]) -> Vec<u8> {
        MessageCenterNetworkingFrame {
            kind: Some(4),
            body: Some(MessageCenterBody {
                raw: Some(body.to_vec()),
            }),
        }
        .encode_to_vec()
    }
}

/// Lyra service names and trust levels.
pub mod service {
    pub const NETWORKING: &str = "00150323";
    pub const CAST: &str = "com.xiaomi.mirror:cast";
    pub const PHONE_CONTROL: &str = "com.milink.service:shared_channel";
    pub const FIND_DEVICE: &str = "com.xiaomi.finddevice:findDeviceService";
    pub const CAMERA_METADATA: &str = "com.milink.service:distributedHardware";
    pub const CAMERA_COMMAND: &str = "com.milink.service:cameraCommand";
    pub const CAMERA_P2P: &str = "com.milink.service:cameraP2P";
    pub const CLIPBOARD_PHONE: &str = "com.milink.service:universalClipboard";
    pub const CLIPBOARD_LOCAL: &str = "pcmanager:universalClipboard";
    pub const RECENT_APPS: &str = "com.xiaomi.mirror:RecentApps";
    pub const MISHARE_BASIC: &str = "com.miui.mishare.connectivity:miShareBasic";
    pub const MISHARE_TRANSFER: &str = "com.miui.mishare.connectivity:miLyraShareTransfer";
    pub const MISHARE_LYRA_SHARE: &str = "com.miui.mishare.connectivity:miLyraShare";
    pub const PC_MISHARE_BASIC: &str = "pcmanager:miShareBasic";
    pub const PC_MISHARE_TRANSFER: &str = "pcmanager:miLyraShareTransfer";
    pub const PC_MISHARE_LYRA_SHARE: &str = "pcmanager:miLyraShare";
    pub const NOTIFICATION_TRANS: &str = "com.milink.service:NotificationTrans";
    pub const PUBLIC_METADATA_VERSION: &str = "com.milink.service:publicMetadataVersion";
    pub const MI_HANDOFF: &str = "com.milink.service:miHandoff";
    pub const CALL_RELAY_PC: &str = "com.windows.phone:relayCall";
    pub const DIST_AUDIO: &str = "com.miui.audiomonitor:DistAudioService";
    /// Service names that mark relay-call support regardless of the advertising app.
    pub const RELAY_CALL_NAME: &str = "relayCall";
    pub const METADATA_VERSION_NAME: &str = "publicMetadataVersion";

    pub const TRUST_PAIR: u32 = 16;
    pub const TRUST_MISHARE: u32 = 48;

    /// Split an `app:name` service identifier into its wire fields.
    pub fn parts(full: &str) -> (&str, &str) {
        full.split_once(':').unwrap_or((full, ""))
    }
}

pub fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Encrypts `data` with AES-256-GCM using a fresh 12-byte IV, returning `[iv(12) | ciphertext | tag(16)]`.
pub fn aes_encrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::{Aes256Gcm, KeyInit, aead::Aead};
    use rand::RngCore;
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("invalid AES-256-GCM key length"))?;
    let mut iv = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let encrypted = cipher
        .encrypt(&iv.into(), data)
        .map_err(|_| anyhow::anyhow!("AES-256-GCM encryption failed"))?;
    let mut out = Vec::with_capacity(12 + encrypted.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&encrypted);
    Ok(out)
}

/// Decrypts an `[iv(12) | ciphertext | tag(16)]` AES-256-GCM payload.
pub fn aes_decrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::{Aes256Gcm, KeyInit, aead::Aead};
    use anyhow::ensure;
    ensure!(data.len() >= 28, "ciphertext shorter than IV + GCM tag");
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("invalid AES-256-GCM key length"))?;
    let iv: [u8; 12] = data[..12].try_into()?;
    cipher
        .decrypt(&iv.into(), &data[12..])
        .map_err(|_| anyhow::anyhow!("AES-256-GCM decryption failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_256_gcm_round_trip_and_tamper_detection() {
        let key = [0x42u8; 32];
        let plain = b"hyperclix pure-rust aes-256-gcm payload";
        let wire = aes_encrypt(&key, plain).unwrap();
        assert_eq!(wire.len(), 12 + plain.len() + 16);
        assert_eq!(aes_decrypt(&key, &wire).unwrap(), plain);

        let mut tampered = wire.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(aes_decrypt(&key, &tampered).is_err());
        assert!(aes_decrypt(&[0x42u8; 16], &wire).is_err());
    }

    #[test]
    fn aes_256_gcm_matches_nist_test_vector() {
        // NIST SP 800-38D Test Case 15 (AES-256-GCM, empty AAD).
        let key = hex::decode("0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();
        let iv = hex::decode("000000000000000000000000").unwrap();
        let ct = hex::decode("cea7403d4d606b6e074ec5d3baf39d18").unwrap();
        let tag = hex::decode("d0d1c8a799996bf0265b98b5d48ab919").unwrap();
        let expected_plain = hex::decode("00000000000000000000000000000000").unwrap();

        let mut wire = Vec::with_capacity(12 + ct.len() + 16);
        wire.extend_from_slice(&iv);
        wire.extend_from_slice(&ct);
        wire.extend_from_slice(&tag);
        assert_eq!(aes_decrypt(&key, &wire).unwrap(), expected_plain);
    }
}
