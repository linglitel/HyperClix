//! AccountPair / cached-certificate AuthHandshake envelopes backed directly by `auth.proto`.
use crate::Result;
use crate::wire::auth as pb;
pub use crate::wire::auth::{Credential, EncryptionSuite, KeyPoint};
use anyhow::ensure;
use prost::Message as _;

pub fn make_suite(nonce: Vec<u8>, capability: u64, cipher: u64, point: Vec<u8>) -> EncryptionSuite {
    EncryptionSuite {
        id: Some(1),
        nonce: Some(nonce),
        capability: Some(capability),
        cipher: Some(cipher),
        point: Some(KeyPoint {
            kind: Some(1),
            data: Some(point),
        }),
    }
}

fn auth_flag() -> pb::AuthFlag {
    pb::AuthFlag { enabled: Some(1) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthFrame {
    PairClientNotify {
        suite: EncryptionSuite,
    },
    PairServerNotify {
        suite: EncryptionSuite,
        encrypted_credential: Vec<u8>,
    },
    PairClientFinished {
        encrypted_credential: Vec<u8>,
        encrypted_private_data: Option<Vec<u8>>,
    },
    PairServerFinished {
        encrypted_proof: Vec<u8>,
    },
    CertificateNotify {
        suite: EncryptionSuite,
        marker: u64,
    },
    CertificateReply {
        suite: EncryptionSuite,
        encrypted_signature: Vec<u8>,
    },
    CertificateFinished {
        encrypted_signature: Vec<u8>,
        private_data: Option<Vec<u8>>,
    },
    CertificateProof {
        encrypted_proof: Vec<u8>,
    },
}

impl AuthFrame {
    /// True if `data` is an inbound cached-certificate auth handshake envelope `(4, 5)`.
    pub fn is_certificate_envelope(data: &[u8]) -> Result<bool> {
        let env = pb::AuthEnvelope::decode(data)?;
        Ok((env.family(), env.subkind()) == (4, 5))
    }

    pub fn encode(&self) -> Vec<u8> {
        let envelope = match self {
            Self::PairClientNotify { suite } => pb::AuthEnvelope {
                family: Some(2),
                subkind: Some(4),
                pair: Some(pb::PairAuthMessage {
                    kind: Some(1),
                    notify: Some(pb::PairClientNotify {
                        suite: Some(suite.clone()),
                        flag2: Some(auth_flag()),
                        flag3: Some(auth_flag()),
                    }),
                    ..Default::default()
                }),
                certificate: None,
            },
            Self::PairServerNotify {
                suite,
                encrypted_credential,
            } => pb::AuthEnvelope {
                family: Some(2),
                subkind: Some(4),
                pair: Some(pb::PairAuthMessage {
                    kind: Some(2),
                    reply: Some(pb::PairServerNotify {
                        suite: Some(suite.clone()),
                        encrypted_credential: Some(encrypted_credential.clone()),
                        flag3: Some(auth_flag()),
                        flag4: Some(auth_flag()),
                    }),
                    ..Default::default()
                }),
                certificate: None,
            },
            Self::PairClientFinished {
                encrypted_credential,
                encrypted_private_data,
            } => pb::AuthEnvelope {
                family: Some(2),
                subkind: Some(4),
                pair: Some(pb::PairAuthMessage {
                    kind: Some(3),
                    finished: Some(pb::PairClientFinished {
                        encrypted_credential: Some(encrypted_credential.clone()),
                        encrypted_private_data: encrypted_private_data.clone(),
                    }),
                    ..Default::default()
                }),
                certificate: None,
            },
            Self::PairServerFinished { encrypted_proof } => pb::AuthEnvelope {
                family: Some(2),
                subkind: Some(4),
                pair: Some(pb::PairAuthMessage {
                    kind: Some(4),
                    proof: Some(pb::PairServerFinished {
                        encrypted_proof: Some(encrypted_proof.clone()),
                    }),
                    ..Default::default()
                }),
                certificate: None,
            },
            Self::CertificateNotify { suite, marker } => pb::AuthEnvelope {
                family: Some(4),
                subkind: Some(5),
                pair: None,
                certificate: Some(pb::CertificateAuthMessage {
                    kind: Some(1),
                    notify: Some(pb::CertificateNotify {
                        suite: Some(suite.clone()),
                        marker: Some(*marker),
                    }),
                    ..Default::default()
                }),
            },
            Self::CertificateReply {
                suite,
                encrypted_signature,
            } => pb::AuthEnvelope {
                family: Some(4),
                subkind: Some(5),
                pair: None,
                certificate: Some(pb::CertificateAuthMessage {
                    kind: Some(2),
                    reply: Some(pb::CertificateReply {
                        suite: Some(suite.clone()),
                        encrypted_signature: Some(encrypted_signature.clone()),
                        flag4: Some(auth_flag()),
                        flag5: Some(auth_flag()),
                    }),
                    ..Default::default()
                }),
            },
            Self::CertificateFinished {
                encrypted_signature,
                private_data,
            } => pb::AuthEnvelope {
                family: Some(4),
                subkind: Some(5),
                pair: None,
                certificate: Some(pb::CertificateAuthMessage {
                    kind: Some(3),
                    finished: Some(pb::CertificateFinished {
                        encrypted_signature: Some(encrypted_signature.clone()),
                        private_data: private_data.clone(),
                    }),
                    ..Default::default()
                }),
            },
            Self::CertificateProof { encrypted_proof } => pb::AuthEnvelope {
                family: Some(4),
                subkind: Some(5),
                pair: None,
                certificate: Some(pb::CertificateAuthMessage {
                    kind: Some(4),
                    proof: Some(pb::CertificateProof {
                        encrypted_proof: Some(encrypted_proof.clone()),
                    }),
                    ..Default::default()
                }),
            },
        };
        envelope.encode_to_vec()
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let outer = pb::AuthEnvelope::decode(data)?;
        ensure!(outer.subkind() != 1, "peer rejected account authentication");
        match (outer.family(), outer.subkind()) {
            (2, 4) => {
                let msg = outer.pair.unwrap_or_default();
                Ok(match msg.kind() {
                    1 => Self::PairClientNotify {
                        suite: msg.notify.unwrap_or_default().suite.unwrap_or_default(),
                    },
                    2 => {
                        let body = msg.reply.unwrap_or_default();
                        Self::PairServerNotify {
                            suite: body.suite.unwrap_or_default(),
                            encrypted_credential: body.encrypted_credential.unwrap_or_default(),
                        }
                    }
                    3 => {
                        let body = msg.finished.unwrap_or_default();
                        Self::PairClientFinished {
                            encrypted_credential: body.encrypted_credential.unwrap_or_default(),
                            encrypted_private_data: body
                                .encrypted_private_data
                                .filter(|v| !v.is_empty()),
                        }
                    }
                    4 => Self::PairServerFinished {
                        encrypted_proof: msg
                            .proof
                            .unwrap_or_default()
                            .encrypted_proof
                            .unwrap_or_default(),
                    },
                    kind => anyhow::bail!("unknown account auth message kind {kind}"),
                })
            }
            (4, 5) => {
                let msg = outer.certificate.unwrap_or_default();
                Ok(match msg.kind() {
                    1 => {
                        let body = msg.notify.unwrap_or_default();
                        let marker = body.marker();
                        Self::CertificateNotify {
                            suite: body.suite.unwrap_or_default(),
                            marker,
                        }
                    }
                    2 => {
                        let body = msg.reply.unwrap_or_default();
                        Self::CertificateReply {
                            suite: body.suite.unwrap_or_default(),
                            encrypted_signature: body.encrypted_signature.unwrap_or_default(),
                        }
                    }
                    3 => {
                        let body = msg.finished.unwrap_or_default();
                        Self::CertificateFinished {
                            encrypted_signature: body.encrypted_signature.unwrap_or_default(),
                            private_data: body.private_data.filter(|v| !v.is_empty()),
                        }
                    }
                    4 => Self::CertificateProof {
                        encrypted_proof: msg
                            .proof
                            .unwrap_or_default()
                            .encrypted_proof
                            .unwrap_or_default(),
                    },
                    kind => anyhow::bail!("unknown account auth message kind {kind}"),
                })
            }
            _ => anyhow::bail!("unexpected account auth message kind"),
        }
    }
}
