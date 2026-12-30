//! Pure-Rust P-256 ECDH + X.509 certificate + HKDF-SHA256 + AES-256-GCM peer authentication.
use crate::account::{Account, certificate_public_key};
use anyhow::{Context, Result, bail, ensure};
use der::{Decode, Encode};
use hkdf::Hkdf;
use hyperclix_proto::{
    aes_decrypt, aes_encrypt,
    messages::auth::{AuthFrame, Credential, EncryptionSuite, make_suite},
};
use p256::{
    PublicKey,
    ecdh::EphemeralSecret,
    ecdsa::{DerSignature, VerifyingKey},
    elliptic_curve::{Generate as _, sec1::ToSec1Point},
};
use prost::Message as _;
use rand::RngCore;
use sha2::Sha256;
use signature::{Signer as _, Verifier as _};
use subtle::ConstantTimeEq;
use x509_cert::Certificate;
use zeroize::Zeroizing;

const PAIR_SALT: [u8; 32] = [
    0x32, 0x9b, 0xfc, 0x53, 0x39, 0x36, 0x55, 0xd7, 0x5a, 0xb0, 0x83, 0x98, 0xca, 0x91, 0x91, 0xef,
    0xfa, 0xa3, 0x37, 0xf2, 0xe0, 0xbe, 0xb5, 0x73, 0xb1, 0xf9, 0xa3, 0xd0, 0x15, 0x57, 0x64, 0x80,
];
const CERT_SALT: [u8; 32] = [
    0x5e, 0xd5, 0xa3, 0xf8, 0x36, 0xf6, 0xb5, 0x4f, 0x7b, 0x1e, 0xfa, 0xd0, 0x27, 0x14, 0xd5, 0x17,
    0x7b, 0x8a, 0x1f, 0x0f, 0x19, 0xe3, 0x69, 0xcc, 0x0b, 0xe8, 0xd9, 0x8b, 0xa6, 0x29, 0x73, 0x17,
];

const PAIR_CAPABILITY: u64 = 16;
const PAIR_CIPHER: u64 = 8;
const CERT_CAPABILITY: u64 = 64;
const CERT_CIPHER: u64 = 2;

pub(crate) struct AuthOutcome {
    pub reply: Option<Vec<u8>>,
    pub key: Option<Zeroizing<[u8; 32]>>,
    pub peer_short: Option<String>,
    pub private_data: Option<Vec<u8>>,
}

/// Typed peer authentication state machine (pair client/server + cached-cert server).
/// Wire crypto semantics:
/// - Credentials/signatures are encrypted with the raw 32-byte ECDH `shared` secret.
/// - Session key `key` is derived via HKDF-SHA256(salt, shared, client_nonce || server_nonce).
/// - Completion proof encrypts `shared || server_point` under `key`.
pub(crate) enum PeerAuth {
    ClientInit {
        secret: EphemeralSecret,
        own_point: Vec<u8>,
        nonce: [u8; 32],
    },
    ClientWaitProof {
        shared: Zeroizing<[u8; 32]>,
        key: Zeroizing<[u8; 32]>,
        peer_point: Vec<u8>,
        peer_short: String,
    },
    ServerPairInit,
    ServerPairWaitClient {
        shared: Zeroizing<[u8; 32]>,
        key: Zeroizing<[u8; 32]>,
        own_point: Vec<u8>,
        peer_point: Vec<u8>,
    },
    ServerCertInit,
    ServerCertWaitClient {
        shared: Zeroizing<[u8; 32]>,
        own_point: Vec<u8>,
        peer_point: Vec<u8>,
        client_nonce: Vec<u8>,
        server_nonce: [u8; 32],
        peer_vk: VerifyingKey,
    },
    Done,
}

impl PeerAuth {
    pub fn start_client() -> (Self, Vec<u8>) {
        let (secret, own_point, nonce) = generate_ephemeral();
        let suite = make_suite(
            nonce.to_vec(),
            PAIR_CAPABILITY,
            PAIR_CIPHER,
            own_point.clone(),
        );
        (
            Self::ClientInit {
                secret,
                own_point,
                nonce,
            },
            AuthFrame::PairClientNotify { suite }.encode(),
        )
    }

    pub fn start_server(first_frame: &[u8]) -> Result<Self> {
        Ok(if AuthFrame::is_certificate_envelope(first_frame)? {
            Self::ServerCertInit
        } else {
            Self::ServerPairInit
        })
    }

    pub async fn step(
        &mut self,
        account: &Account,
        peer_type: u32,
        expected_short: Option<&str>,
        incoming: &[u8],
    ) -> Result<AuthOutcome> {
        let frame = AuthFrame::decode(incoming)?;
        match (std::mem::replace(self, Self::Done), frame) {
            (
                Self::ClientInit {
                    secret,
                    own_point,
                    nonce,
                },
                AuthFrame::PairServerNotify {
                    suite,
                    encrypted_credential,
                },
            ) => {
                let (peer_nonce, peer_point) = suite_parts(&suite, PAIR_CAPABILITY, PAIR_CIPHER)?;
                let shared = compute_ecdh(secret, peer_point)?;
                let peer_short = verify_credential(
                    account,
                    peer_type,
                    None,
                    &shared,
                    &encrypted_credential,
                    peer_point,
                    &own_point,
                )
                .await?;
                let key = derive_session_key(&PAIR_SALT, &shared, &nonce, peer_nonce)?;
                let reply = AuthFrame::PairClientFinished {
                    encrypted_credential: seal_credential(
                        account, &shared, &own_point, peer_point,
                    )?,
                    encrypted_private_data: None,
                }
                .encode();
                *self = Self::ClientWaitProof {
                    shared,
                    key,
                    peer_point: peer_point.to_vec(),
                    peer_short,
                };
                Ok(AuthOutcome {
                    reply: Some(reply),
                    key: None,
                    peer_short: None,
                    private_data: None,
                })
            }
            (
                Self::ClientWaitProof {
                    shared,
                    key,
                    peer_point,
                    peer_short,
                },
                AuthFrame::PairServerFinished { encrypted_proof },
            ) => {
                verify_proof(&key, &shared, &peer_point, &encrypted_proof)?;
                Ok(AuthOutcome {
                    reply: None,
                    key: Some(key),
                    peer_short: Some(peer_short),
                    private_data: None,
                })
            }
            (Self::ServerPairInit, AuthFrame::PairClientNotify { suite }) => {
                let (client_nonce, peer_point) = suite_parts(&suite, PAIR_CAPABILITY, PAIR_CIPHER)?;
                let (secret, own_point, server_nonce) = generate_ephemeral();
                let shared = compute_ecdh(secret, peer_point)?;
                let key = derive_session_key(&PAIR_SALT, &shared, client_nonce, &server_nonce)?;
                let reply = AuthFrame::PairServerNotify {
                    suite: make_suite(
                        server_nonce.to_vec(),
                        PAIR_CAPABILITY,
                        PAIR_CIPHER,
                        own_point.clone(),
                    ),
                    encrypted_credential: seal_credential(
                        account, &shared, &own_point, peer_point,
                    )?,
                }
                .encode();
                *self = Self::ServerPairWaitClient {
                    shared,
                    key,
                    own_point,
                    peer_point: peer_point.to_vec(),
                };
                Ok(AuthOutcome {
                    reply: Some(reply),
                    key: None,
                    peer_short: None,
                    private_data: None,
                })
            }
            (
                Self::ServerPairWaitClient {
                    shared,
                    key,
                    own_point,
                    peer_point,
                },
                AuthFrame::PairClientFinished {
                    encrypted_credential,
                    encrypted_private_data,
                },
            ) => {
                let peer_short = verify_credential(
                    account,
                    peer_type,
                    expected_short,
                    &shared,
                    &encrypted_credential,
                    &peer_point,
                    &own_point,
                )
                .await?;
                let private_data = encrypted_private_data
                    .as_deref()
                    .map(|ct| aes_decrypt(&*key, ct))
                    .transpose()?;
                let reply = AuthFrame::PairServerFinished {
                    encrypted_proof: seal_proof(&key, &shared, &own_point)?,
                }
                .encode();
                Ok(AuthOutcome {
                    reply: Some(reply),
                    key: Some(key),
                    peer_short: Some(peer_short),
                    private_data,
                })
            }
            (Self::ServerCertInit, AuthFrame::CertificateNotify { suite, marker }) => {
                ensure!(marker == 4, "unsupported certificate auth marker {marker}");
                let short = expected_short.context("cert auth requires peer short id")?;
                let peer_vk = account
                    .load_peer_public_key(short, peer_type)
                    .await?
                    .context("no cached peer certificate for cert auth")?;
                let (client_nonce, peer_point) = suite_parts(&suite, CERT_CAPABILITY, CERT_CIPHER)?;
                let (secret, own_point, server_nonce) = generate_ephemeral();
                let shared = compute_ecdh(secret, peer_point)?;
                let sig = sign_points(account, &own_point, peer_point);
                let reply = AuthFrame::CertificateReply {
                    suite: make_suite(
                        server_nonce.to_vec(),
                        CERT_CAPABILITY,
                        CERT_CIPHER,
                        own_point.clone(),
                    ),
                    encrypted_signature: aes_encrypt(&*shared, &sig)?,
                }
                .encode();
                *self = Self::ServerCertWaitClient {
                    shared,
                    own_point,
                    peer_point: peer_point.to_vec(),
                    client_nonce: client_nonce.to_vec(),
                    server_nonce,
                    peer_vk,
                };
                Ok(AuthOutcome {
                    reply: Some(reply),
                    key: None,
                    peer_short: None,
                    private_data: None,
                })
            }
            (
                Self::ServerCertWaitClient {
                    shared,
                    own_point,
                    peer_point,
                    client_nonce,
                    server_nonce,
                    peer_vk,
                },
                AuthFrame::CertificateFinished {
                    encrypted_signature,
                    private_data,
                },
            ) => {
                let sig = aes_decrypt(&*shared, &encrypted_signature)?;
                verify_points(&peer_vk, &peer_point, &own_point, &sig)?;
                let key = derive_session_key(&CERT_SALT, &shared, &client_nonce, &server_nonce)?;
                let private_data = private_data
                    .as_deref()
                    .map(|ct| aes_decrypt(&*key, ct))
                    .transpose()?;
                let reply = AuthFrame::CertificateProof {
                    encrypted_proof: seal_proof(&key, &shared, &own_point)?,
                }
                .encode();
                Ok(AuthOutcome {
                    reply: Some(reply),
                    key: Some(key),
                    peer_short: expected_short.map(str::to_owned),
                    private_data,
                })
            }
            (_, other) => bail!("unexpected auth frame in current state: {other:?}"),
        }
    }
}

fn generate_ephemeral() -> (EphemeralSecret, Vec<u8>, [u8; 32]) {
    let secret = EphemeralSecret::generate();
    let point = PublicKey::from(&secret)
        .to_sec1_point(false)
        .as_bytes()
        .to_vec();
    let mut nonce = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut nonce);
    (secret, point, nonce)
}

fn suite_parts(suite: &EncryptionSuite, capability: u64, cipher: u64) -> Result<(&[u8], &[u8])> {
    let point_msg = suite
        .point
        .as_ref()
        .context("auth suite missing ECDH point")?;
    ensure!(
        suite.id() == 1
            && suite.capability() & capability == capability
            && suite.cipher() & cipher == cipher
            && point_msg.kind() == 1,
        "peer returned unsupported auth cipher suite"
    );
    let nonce = suite.nonce.as_deref().context("auth suite missing nonce")?;
    let point = point_msg
        .data
        .as_deref()
        .context("auth suite missing ECDH point data")?;
    ensure!(nonce.len() == 32 && !point.is_empty(), "invalid auth suite");
    Ok((nonce, point))
}

fn compute_ecdh(secret: EphemeralSecret, peer_point: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    let peer = PublicKey::from_sec1_bytes(peer_point)
        .map_err(|_| anyhow::anyhow!("invalid peer P-256 point"))?;
    let raw = secret.diffie_hellman(&peer);
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(raw.raw_secret_bytes().as_slice());
    Ok(out)
}

fn derive_session_key(
    salt: &[u8; 32],
    shared: &[u8; 32],
    client_nonce: &[u8],
    server_nonce: &[u8],
) -> Result<Zeroizing<[u8; 32]>> {
    let hk = Hkdf::<Sha256>::new(Some(salt), shared);
    let mut key = Zeroizing::new([0u8; 32]);
    hk.expand(&[client_nonce, server_nonce].concat(), &mut *key)
        .map_err(|_| anyhow::anyhow!("HKDF expand failed"))?;
    Ok(key)
}

fn sign_points(account: &Account, first: &[u8], second: &[u8]) -> Vec<u8> {
    let sig: DerSignature = account.pkey.sign(&[first, second].concat());
    sig.as_bytes().to_vec()
}

fn verify_points(vk: &VerifyingKey, first: &[u8], second: &[u8], sig_der: &[u8]) -> Result<()> {
    let sig = DerSignature::from_bytes(sig_der)
        .map_err(|_| anyhow::anyhow!("invalid ECDSA signature"))?;
    vk.verify(&[first, second].concat(), &sig)
        .map_err(|_| anyhow::anyhow!("peer handshake signature invalid"))
}

fn seal_credential(
    account: &Account,
    shared: &[u8; 32],
    own_point: &[u8],
    peer_point: &[u8],
) -> Result<Vec<u8>> {
    let cred = Credential {
        certificate: Some(account.cert3.to_der()?),
        signature: Some(sign_points(account, own_point, peer_point)),
    };
    aes_encrypt(shared, &cred.encode_to_vec())
}

async fn verify_credential(
    account: &Account,
    peer_type: u32,
    expected_short: Option<&str>,
    shared: &[u8; 32],
    encrypted: &[u8],
    peer_point: &[u8],
    own_point: &[u8],
) -> Result<String> {
    let cred = Credential::decode(aes_decrypt(shared, encrypted)?.as_slice())?;
    let cert = Certificate::from_der(
        cred.certificate
            .as_deref()
            .context("missing peer certificate")?,
    )?;
    let sig = cred
        .signature
        .as_deref()
        .context("missing peer signature")?;
    let short = account.validate_peer_certificate(&cert, peer_type, expected_short)?;
    verify_points(&certificate_public_key(&cert)?, peer_point, own_point, sig)?;
    let _ = account
        .cache_peer_certificate(&cert, &short, peer_type)
        .await;
    Ok(short)
}

fn seal_proof(key: &[u8; 32], shared: &[u8; 32], server_point: &[u8]) -> Result<Vec<u8>> {
    let plain = Zeroizing::new([shared.as_slice(), server_point].concat());
    aes_encrypt(key, &plain)
}

fn verify_proof(
    key: &[u8; 32],
    shared: &[u8; 32],
    server_point: &[u8],
    encrypted: &[u8],
) -> Result<()> {
    let got = Zeroizing::new(aes_decrypt(key, encrypted)?);
    let expected = Zeroizing::new([shared.as_slice(), server_point].concat());
    ensure!(
        bool::from(got.as_slice().ct_eq(expected.as_slice())),
        "peer handshake proof mismatch"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{
        LOCAL_DEVICE_TYPE,
        tests::{test_account, test_ca},
    };

    #[test]
    fn ecdh_hkdf_and_proof_roundtrip() {
        let (sk_c, pk_c, nc) = generate_ephemeral();
        let (sk_s, pk_s, ns) = generate_ephemeral();
        let sh_c = compute_ecdh(sk_c, &pk_s).unwrap();
        let sh_s = compute_ecdh(sk_s, &pk_c).unwrap();
        assert_eq!(*sh_c, *sh_s);
        let k_c = derive_session_key(&PAIR_SALT, &sh_c, &nc, &ns).unwrap();
        let k_s = derive_session_key(&PAIR_SALT, &sh_s, &nc, &ns).unwrap();
        assert_eq!(*k_c, *k_s);
        let proof = seal_proof(&k_s, &sh_s, &pk_s).unwrap();
        verify_proof(&k_c, &sh_c, &pk_s, &proof).unwrap();
        assert!(verify_proof(&k_c, &sh_c, &pk_c, &proof).is_err());
    }

    #[tokio::test]
    async fn pair_and_cert_handshakes_roundtrip_with_private_data() {
        let pc_dir = std::env::temp_dir().join(format!("hc-pc-{}", uuid::Uuid::new_v4().simple()));
        let ph_dir = std::env::temp_dir().join(format!("hc-ph-{}", uuid::Uuid::new_v4().simple()));
        let (ca_key, ca_cert) = test_ca();
        let pc = test_account(
            pc_dir.clone(),
            "99001",
            "pc-1",
            LOCAL_DEVICE_TYPE,
            &ca_key,
            &ca_cert,
        );
        let phone = test_account(ph_dir.clone(), "99001", "phone-1", 1, &ca_key, &ca_cert);

        // 1. PairClient (PC) <-> PairServer (Phone), even when expected_short is mismatched/empty on client.
        let (mut client, m1) = PeerAuth::start_client();
        let mut server = PeerAuth::start_server(&m1).unwrap();
        let o2 = server
            .step(&phone, LOCAL_DEVICE_TYPE, Some(&pc.short_id()), &m1)
            .await
            .unwrap();
        let o3 = client
            .step(&pc, 1, Some(""), o2.reply.as_deref().unwrap())
            .await
            .unwrap();
        let o4 = server
            .step(
                &phone,
                LOCAL_DEVICE_TYPE,
                Some(&pc.short_id()),
                o3.reply.as_deref().unwrap(),
            )
            .await
            .unwrap();
        let o5 = client
            .step(&pc, 1, Some(""), o4.reply.as_deref().unwrap())
            .await
            .unwrap();
        assert_eq!(o4.key.as_deref(), o5.key.as_deref());
        assert_eq!(o5.peer_short.as_deref(), Some(phone.short_id().as_str()));

        // 2. CertServer (PC) with encrypted private_data from cached phone certificate.
        let (ph_sk, ph_pk, ph_nonce) = generate_ephemeral();
        let notify = AuthFrame::CertificateNotify {
            suite: make_suite(
                ph_nonce.to_vec(),
                CERT_CAPABILITY,
                CERT_CIPHER,
                ph_pk.clone(),
            ),
            marker: 4,
        }
        .encode();
        let mut cert_srv = PeerAuth::start_server(&notify).unwrap();
        let rep = cert_srv
            .step(&pc, 1, Some(&phone.short_id()), &notify)
            .await
            .unwrap();
        let AuthFrame::CertificateReply {
            suite,
            encrypted_signature,
        } = AuthFrame::decode(rep.reply.as_deref().unwrap()).unwrap()
        else {
            panic!("expected CertificateReply");
        };
        let (srv_nonce, srv_pk) = suite_parts(&suite, CERT_CAPABILITY, CERT_CIPHER).unwrap();
        let shared = compute_ecdh(ph_sk, srv_pk).unwrap();
        let srv_sig = aes_decrypt(&*shared, &encrypted_signature).unwrap();
        verify_points(pc.pkey.verifying_key(), srv_pk, &ph_pk, &srv_sig).unwrap();
        let key = derive_session_key(&CERT_SALT, &shared, &ph_nonce, srv_nonce).unwrap();
        let finished = AuthFrame::CertificateFinished {
            encrypted_signature: aes_encrypt(&*shared, &sign_points(&phone, &ph_pk, srv_pk))
                .unwrap(),
            private_data: Some(aes_encrypt(&*key, b"embedded-service-request").unwrap()),
        }
        .encode();
        let fin = cert_srv
            .step(&pc, 1, Some(&phone.short_id()), &finished)
            .await
            .unwrap();
        assert_eq!(fin.key.as_deref(), Some(&*key));
        assert_eq!(
            fin.private_data.as_deref(),
            Some(&b"embedded-service-request"[..])
        );

        let _ = std::fs::remove_dir_all(&pc_dir);
        let _ = std::fs::remove_dir_all(&ph_dir);
    }
}
