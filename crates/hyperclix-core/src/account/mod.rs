//! Single local account identity (`device_type = 4`), pure-Rust P-256 X.509 CSR/certs, and peer cert cache.
pub mod qr;

use crate::sys::save_private;
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use der::{
    Any, Decode, DecodePem, Encode, EncodePem, Tag,
    asn1::{BitString, ObjectIdentifier},
    pem::LineEnding,
};
use p256::{
    SecretKey,
    ecdsa::{DerSignature, SigningKey, VerifyingKey},
    elliptic_curve::Generate as _,
};
use pkcs8::{DecodePrivateKey, EncodePrivateKey};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use signature::{Signer as _, Verifier as _};
use spki::{AlgorithmIdentifierOwned, DecodePublicKey, EncodePublicKey, SubjectPublicKeyInfoOwned};
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use x509_cert::{
    Certificate,
    attr::AttributeTypeAndValue,
    name::{Name, RdnSequence, RelativeDistinguishedName},
    request::{CertReq, CertReqInfo, Version},
};

pub const LOCAL_DEVICE_TYPE: u32 = 4;
const OID_CN: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.3");
const OID_ECDSA_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");

/// Normalize a cloud region slug and return `(slug, idm_origin)`.
pub fn region_endpoint(raw: &str) -> (&'static str, &'static str) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sg" | "global" => ("sg", "https://sg-idm.api.io.mi.com"),
        "de" | "eu" => ("de", "https://de-idm.api.io.mi.com"),
        "ru" => ("ru", "https://ru-idm.api.io.mi.com"),
        "i2" | "in" => ("i2", "https://i2-idm.api.io.mi.com"),
        "us" => ("us", "https://us-idm.api.io.mi.com"),
        _ => ("cn", "https://idm.api.io.mi.com"),
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub sid: String,
    pub user_id: String,
    pub c_user_id: String,
    pub security: String,
    pub service_token: String,
    #[serde(default)]
    pub region: String,
}

/// Cached public display profile (nickname + avatar URL) stored beside local credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountProfile {
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// Result of refreshing an account's public display profile and cached avatar.
#[derive(Clone, Debug, Default)]
pub struct RefreshedProfile {
    pub nickname: Option<String>,
    pub avatar_path: Option<PathBuf>,
    pub avatar_bytes: Option<Vec<u8>>,
}

/// Serializable active account summary exposed directly to the UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub user_id: String,
    pub device_type: u32,
    pub region: String,
    pub directory: String,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub avatar_path: Option<String>,
}

#[derive(Clone)]
pub struct Account {
    pub directory: PathBuf,
    pub uid: String,
    pub device_id: String,
    pub region: String,
    pub nickname: Option<String>,
    pub avatar_path: Option<PathBuf>,
    pub pkey: SigningKey,
    pub cert2: Certificate,
    pub cert3: Certificate,
}

impl Account {
    pub fn summary(&self) -> AccountSummary {
        AccountSummary {
            user_id: self.uid.clone(),
            device_type: LOCAL_DEVICE_TYPE,
            region: region_endpoint(&self.region).0.to_owned(),
            directory: self.directory.display().to_string(),
            nickname: self.nickname.clone(),
            avatar_path: self.avatar_path.as_ref().map(|p| p.display().to_string()),
        }
    }

    pub fn short_id(&self) -> String {
        self.full_id()[..8].to_owned()
    }
    pub fn full_id(&self) -> String {
        hex::encode_upper(Sha256::digest(self.device_id.as_bytes()))
    }
    pub fn account_id(&self) -> String {
        hex::encode_upper(Sha256::digest(self.uid.as_bytes()))
    }
    pub fn ble_account_filter(&self) -> [u8; 2] {
        Sha256::digest(self.uid.as_bytes())[..2].try_into().unwrap()
    }

    pub async fn load(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let creds: Credentials =
            serde_json::from_slice(&tokio::fs::read(dir.join("credentials.json")).await?)?;
        ensure!(creds.sid == "miconnect", "requires miconnect credentials");
        let dev: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(dir.join("device.json")).await?)?;
        ensure!(
            dev["device_type"].as_u64() == Some(u64::from(LOCAL_DEVICE_TYPE)),
            "requires PC (type 4) identity"
        );
        let profile = tokio::fs::read(dir.join("profile.json"))
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<AccountProfile>(&b).ok())
            .unwrap_or_default();
        let avatar_candidate = dir.join("avatar.img");
        let avatar_path = tokio::fs::try_exists(&avatar_candidate)
            .await
            .ok()
            .filter(|&ok| ok)
            .map(|_| avatar_candidate);
        let acct = Self {
            uid: creds.user_id,
            device_id: qr::required(&dev, "device_id")?.to_owned(),
            region: region_endpoint(&creds.region).0.to_owned(),
            nickname: profile.nickname.filter(|s| !s.trim().is_empty()),
            avatar_path,
            pkey: parse_key(&tokio::fs::read_to_string(dir.join("device-key.pem")).await?)?,
            cert2: Certificate::from_pem(&tokio::fs::read(dir.join("cert2.pem")).await?)?,
            cert3: Certificate::from_pem(&tokio::fs::read(dir.join("cert3.pem")).await?)?,
            directory: dir,
        };
        acct.validate()?;
        Ok(acct)
    }

    /// Persist `new_creds` if supplied, then issue/refresh `cert2.pem` + `cert3.pem`.
    pub async fn register(dir: impl AsRef<Path>, new_creds: Option<&Credentials>) -> Result<Self> {
        let dir = dir.as_ref();
        let creds = if let Some(c) = new_creds {
            ensure!(!c.user_id.trim().is_empty(), "missing user_id");
            if let Ok(cur) = Self::load(dir).await
                && cur.uid != c.user_id
            {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
            save_private(
                &dir.join("credentials.json"),
                &serde_json::to_vec_pretty(c)?,
            )
            .await?;
            c.clone()
        } else {
            serde_json::from_slice(&tokio::fs::read(dir.join("credentials.json")).await?)?
        };

        let client = Client::new();
        let c2 = qr::account_post(
            &client,
            &creds,
            "/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert",
            b"{}",
        )
        .await?;
        save_private(
            &dir.join("cert2.pem"),
            qr::required(&c2, "cert")?.as_bytes(),
        )
        .await?;

        let dev_path = dir.join("device.json");
        let existing_id = tokio::fs::read(&dev_path)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .filter(|v| v["device_type"].as_u64() == Some(u64::from(LOCAL_DEVICE_TYPE)))
            .and_then(|v| v["device_id"].as_str().map(str::to_owned));
        let device_id = if let Some(id) = existing_id {
            id
        } else {
            let id = format!("hyperclix-{}", uuid::Uuid::new_v4().simple());
            let epoch = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let doc = serde_json::json!({ "device_id": &id, "device_type": LOCAL_DEVICE_TYPE, "created_epoch": epoch });
            save_private(&dev_path, &serde_json::to_vec_pretty(&doc)?).await?;
            id
        };

        let key_path = dir.join("device-key.pem");
        let pkey = match tokio::fs::read_to_string(&key_path).await {
            Ok(pem) => parse_key(&pem)?,
            Err(_) => {
                let key = SigningKey::from(SecretKey::generate());
                let pem = key
                    .to_pkcs8_pem(LineEnding::LF)
                    .map_err(|e| anyhow::anyhow!("encode key PEM: {e}"))?;
                save_private(&key_path, pem.as_bytes()).await?;
                key
            }
        };
        let mut req = serde_json::to_vec(&serde_json::json!({
            "did": URL_SAFE_NO_PAD.encode(Sha256::digest(device_id.as_bytes())),
            "deviceType": LOCAL_DEVICE_TYPE,
            "csr": build_csr(&device_subject(&creds.user_id, &device_id), &pkey)?,
        }))?;
        req.push(b'\n');
        let c3 = qr::account_post(
            &client,
            &creds,
            "/appgateway/miot/miconnect_server/MiconnectService/common/lyra/getCert",
            &req,
        )
        .await?;
        save_private(
            &dir.join("cert3.pem"),
            qr::required(&c3, "cert")?.as_bytes(),
        )
        .await?;
        Self::load(dir).await
    }

    pub fn remove(dir: impl AsRef<Path>) -> Result<()> {
        if dir.as_ref().exists() {
            std::fs::remove_dir_all(dir.as_ref()).context("remove account directory")?;
        }
        Ok(())
    }

    pub(crate) fn validate_peer_certificate(
        &self,
        cert: &Certificate,
        peer_type: u32,
        expected_short: Option<&str>,
    ) -> Result<String> {
        verify_cert_chain(cert, &certificate_public_key(&self.cert2)?)?;
        let cn = cert_cn(cert)?;
        let p: Vec<_> = cn.split('.').collect();
        ensure!(
            matches!(p.len(), 4 | 5) && p[0] == "lyra" && p[3].parse::<u32>()? == peer_type,
            "peer certificate device type mismatch"
        );
        let acct =
            URL_SAFE_NO_PAD.encode(Sha256::digest(format!("{}{}", p[2], self.uid).as_bytes()));
        ensure!(p[1] == acct, "peer belongs to a different account");
        ensure!(
            p.len() != 5 || p[4].parse::<u32>()? & 1 == 0,
            "unsupported IoT cert branch"
        );
        let short = hex::encode_upper(URL_SAFE_NO_PAD.decode(p[2])?);
        ensure!(short.len() >= 8, "certificate device hash too short");
        let short = short[..8].to_owned();
        if let Some(exp) = expected_short {
            ensure!(exp == short, "peer cert mismatches Physical identity");
        }
        Ok(short)
    }

    pub(crate) async fn cache_peer_certificate(
        &self,
        cert: &Certificate,
        short: &str,
        peer_type: u32,
    ) -> Result<()> {
        ensure!(
            short.len() == 8 && short.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid peer id"
        );
        let path = self
            .directory
            .join("peer-certificates")
            .join(format!("{short}-{peer_type}.pem"));
        save_private(&path, cert.to_pem(LineEnding::LF)?.as_bytes()).await
    }

    pub(crate) async fn load_peer_public_key(
        &self,
        short: &str,
        peer_type: u32,
    ) -> Result<Option<VerifyingKey>> {
        if short.len() != 8 || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let path = self
            .directory
            .join("peer-certificates")
            .join(format!("{short}-{peer_type}.pem"));
        let Ok(pem) = tokio::fs::read(path).await else {
            return Ok(None);
        };
        let cert = Certificate::from_pem(&pem)?;
        self.validate_peer_certificate(&cert, peer_type, Some(short))?;
        Ok(Some(certificate_public_key(&cert)?))
    }

    fn validate(&self) -> Result<()> {
        verify_dates(&self.cert2)?;
        verify_cert_chain(&self.cert3, &certificate_public_key(&self.cert2)?)?;
        ensure!(
            cert_cn(&self.cert3)? == device_subject(&self.uid, &self.device_id),
            "CN mismatch"
        );
        ensure!(
            certificate_public_key(&self.cert3)? == *self.pkey.verifying_key(),
            "key mismatch"
        );
        Ok(())
    }
}

const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;

/// Parse nickname and avatar URL from a Xiaomi `usersCard` JSON response.
fn parse_users_card(val: &serde_json::Value) -> AccountProfile {
    let entry = val
        .get("data")
        .and_then(|d| d.get("list"))
        .and_then(|l| l.as_array())
        .and_then(|list| list.first());
    let Some(entry) = entry else {
        return AccountProfile::default();
    };
    let pick = |key: &str| {
        entry
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let nickname = pick("miliaoNick").or_else(|| pick("aliasNick"));
    let avatar_url =
        pick("miliaoIcon").filter(|u| u.starts_with("https://") || u.starts_with("http://"));
    AccountProfile {
        nickname,
        avatar_url,
    }
}

/// Fetch and locally cache the account's public nickname and avatar image.
pub async fn refresh_profile(uid: &str, dir: &Path) -> Result<RefreshedProfile> {
    let client = Client::builder()
        .user_agent(format!("HyperClix/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()?;
    let resp: serde_json::Value = client
        .get("https://api.account.xiaomi.com/pass/usersCard")
        .query(&[("ids", uid)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let profile = parse_users_card(&resp);
    if profile.nickname.is_some() || profile.avatar_url.is_some() {
        save_private(
            &dir.join("profile.json"),
            &serde_json::to_vec_pretty(&profile)?,
        )
        .await?;
    }
    let avatar_dest = dir.join("avatar.img");
    let mut avatar_bytes = None;
    let mut avatar_path = None;
    if let Some(url) = &profile.avatar_url
        && let Ok(r) = client.get(url).send().await
        && let Ok(r) = r.error_for_status()
        && let Ok(bytes) = r.bytes().await
        && !bytes.is_empty()
        && bytes.len() <= MAX_AVATAR_BYTES
    {
        let raw = bytes.to_vec();
        if save_private(&avatar_dest, &raw).await.is_ok() {
            avatar_path = Some(avatar_dest);
        }
        avatar_bytes = Some(raw);
    } else if let Ok(cached) = tokio::fs::read(&avatar_dest).await
        && !cached.is_empty()
    {
        avatar_path = Some(avatar_dest);
        avatar_bytes = Some(cached);
    }
    Ok(RefreshedProfile {
        nickname: profile.nickname,
        avatar_path,
        avatar_bytes,
    })
}

pub(crate) fn certificate_public_key(cert: &Certificate) -> Result<VerifyingKey> {
    let spki = cert.tbs_certificate().subject_public_key_info().to_der()?;
    VerifyingKey::from_public_key_der(&spki).map_err(|e| anyhow::anyhow!("invalid SPKI: {e}"))
}

fn parse_key(pem: &str) -> Result<SigningKey> {
    SigningKey::from_pkcs8_pem(pem)
        .or_else(|_| SecretKey::from_sec1_pem(pem).map(SigningKey::from))
        .map_err(|e| anyhow::anyhow!("parse key PEM: {e}"))
}

fn device_subject(uid: &str, device_id: &str) -> String {
    let dev = URL_SAFE_NO_PAD.encode(Sha256::digest(device_id.as_bytes()));
    let acct = URL_SAFE_NO_PAD.encode(Sha256::digest(format!("{dev}{uid}").as_bytes()));
    format!("lyra.{acct}.{dev}.{LOCAL_DEVICE_TYPE}")
}

fn cert_cn(cert: &Certificate) -> Result<String> {
    let attr = cert
        .tbs_certificate()
        .subject()
        .iter()
        .find(|a| a.oid == OID_CN)
        .context("certificate missing CN")?;
    Ok(std::str::from_utf8(attr.value.value())?.to_owned())
}

fn verify_dates(cert: &Certificate) -> Result<()> {
    let now = SystemTime::now();
    let v = cert.tbs_certificate().validity();
    ensure!(
        v.not_before.to_system_time() <= now && v.not_after.to_system_time() >= now,
        "cert expired"
    );
    Ok(())
}

fn verify_cert_chain(cert: &Certificate, issuer: &VerifyingKey) -> Result<()> {
    verify_dates(cert)?;
    ensure!(
        cert.signature_algorithm().oid == OID_ECDSA_SHA256,
        "unsupported cert sig algorithm"
    );
    let sig = DerSignature::from_bytes(cert.signature().raw_bytes())
        .map_err(|e| anyhow::anyhow!("invalid ECDSA sig: {e}"))?;
    issuer
        .verify(&cert.tbs_certificate().to_der()?, &sig)
        .map_err(|_| anyhow::anyhow!("certificate signature invalid"))
}

fn build_csr(cn: &str, key: &SigningKey) -> Result<String> {
    let mut rdn = RelativeDistinguishedName::default();
    rdn.insert(AttributeTypeAndValue {
        oid: OID_CN,
        value: Any::new(Tag::Utf8String, cn.as_bytes())?,
    })?;
    let mut seq = RdnSequence::default();
    seq.push(rdn);
    let spki_der = key
        .verifying_key()
        .to_public_key_der()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let info = CertReqInfo {
        version: Version::V1,
        subject: Name::from_der(&seq.to_der()?)?,
        public_key: SubjectPublicKeyInfoOwned::from_der(spki_der.as_bytes())?,
        attributes: Default::default(),
    };
    let sig: DerSignature = key.sign(&info.to_der()?);
    let csr = CertReq {
        info,
        algorithm: AlgorithmIdentifierOwned {
            oid: OID_ECDSA_SHA256,
            parameters: None,
        },
        signature: BitString::from_bytes(sig.as_bytes())?,
    };
    Ok(csr.to_pem(LineEnding::LF)?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;
    use x509_cert::{
        builder::{Builder as _, CertificateBuilder, profile::BuilderProfile},
        serial_number::SerialNumber,
        time::Validity,
    };

    struct TestProfile {
        issuer: Name,
        subject: Name,
    }

    impl BuilderProfile for TestProfile {
        fn get_issuer(&self, _subject: &Name) -> Name {
            self.issuer.clone()
        }

        fn get_subject(&self) -> Name {
            self.subject.clone()
        }

        fn build_extensions(
            &self,
            _spk: spki::SubjectPublicKeyInfoRef<'_>,
            _issuer_spk: spki::SubjectPublicKeyInfoRef<'_>,
            _tbs: &x509_cert::certificate::TbsCertificate,
        ) -> x509_cert::builder::Result<Vec<x509_cert::ext::Extension>> {
            Ok(Vec::new())
        }
    }

    fn utf8_cn(cn: &str) -> Name {
        let mut rdn = RelativeDistinguishedName::default();
        rdn.insert(AttributeTypeAndValue {
            oid: OID_CN,
            value: Any::new(Tag::Utf8String, cn.as_bytes()).unwrap(),
        })
        .unwrap();
        let mut seq = RdnSequence::default();
        seq.push(rdn);
        Name::from_der(&seq.to_der().unwrap()).unwrap()
    }

    fn sign_cert(
        issuer: Name,
        subject: Name,
        subject_vk: &VerifyingKey,
        issuer_sk: &SigningKey,
        serial: u32,
    ) -> Certificate {
        let spki =
            SubjectPublicKeyInfoOwned::from_der(subject_vk.to_public_key_der().unwrap().as_bytes())
                .unwrap();
        CertificateBuilder::new(
            TestProfile { issuer, subject },
            SerialNumber::from(serial),
            Validity::from_now(Duration::from_secs(86_400)).unwrap(),
            spki,
        )
        .unwrap()
        .build::<_, DerSignature>(issuer_sk)
        .unwrap()
    }

    pub(crate) fn test_ca() -> (SigningKey, Certificate) {
        let key = SigningKey::from(SecretKey::generate());
        let name = utf8_cn("hyperclix-test-ca");
        let cert = sign_cert(name.clone(), name, key.verifying_key(), &key, 1);
        (key, cert)
    }

    pub(crate) fn test_account(
        directory: PathBuf,
        uid: &str,
        device_id: &str,
        device_type: u32,
        ca_key: &SigningKey,
        ca_cert: &Certificate,
    ) -> Account {
        let pkey = SigningKey::from(SecretKey::generate());
        let dev = URL_SAFE_NO_PAD.encode(Sha256::digest(device_id.as_bytes()));
        let acct = URL_SAFE_NO_PAD.encode(Sha256::digest(format!("{dev}{uid}").as_bytes()));
        let cn = format!("lyra.{acct}.{dev}.{device_type}");
        let cert3 = sign_cert(
            ca_cert.tbs_certificate().subject().clone(),
            utf8_cn(&cn),
            pkey.verifying_key(),
            ca_key,
            2,
        );
        Account {
            directory,
            uid: uid.to_owned(),
            device_id: device_id.to_owned(),
            region: "cn".into(),
            nickname: None,
            avatar_path: None,
            pkey,
            cert2: ca_cert.clone(),
            cert3,
        }
    }

    #[test]
    fn csr_generation_and_verification() {
        let key = SigningKey::from(SecretKey::generate());
        let cn = device_subject("10001", "hyperclix-pc");
        let csr = CertReq::from_pem(build_csr(&cn, &key).unwrap().as_bytes()).unwrap();
        let sig = DerSignature::from_bytes(csr.signature.raw_bytes()).unwrap();
        assert!(cn.starts_with("lyra.") && cn.ends_with(".4") && cn.len() > 64);
        key.verifying_key()
            .verify(&csr.info.to_der().unwrap(), &sig)
            .unwrap();
    }

    #[test]
    fn parses_users_card_nickname_and_avatar_url() {
        let payload = serde_json::json!({
            "result": "ok",
            "code": 0,
            "data": {
                "list": [{
                    "userId": 10001,
                    "miliaoNick": "Alice",
                    "aliasNick": "alice_alias",
                    "miliaoIcon": "https://cdn.example.com/avatar.jpg"
                }]
            }
        });
        let profile = parse_users_card(&payload);
        assert_eq!(profile.nickname.as_deref(), Some("Alice"));
        assert_eq!(
            profile.avatar_url.as_deref(),
            Some("https://cdn.example.com/avatar.jpg")
        );

        let fallback = serde_json::json!({
            "data": { "list": [{ "miliaoNick": " ", "aliasNick": "bob" }] }
        });
        assert_eq!(parse_users_card(&fallback).nickname.as_deref(), Some("bob"));
    }
}
