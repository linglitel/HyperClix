//! QR login polling and signed cloud account HTTP helpers (`miconnect`).
use super::{Credentials, region_endpoint};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hyperclix_proto::{aes_decrypt, aes_encrypt};
use rand::RngCore;
use reqwest::{
    Client,
    cookie::{CookieStore, Jar},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SID: &str = "miconnect";

/// Serializable QR image payload returned directly to the UI.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QrLoginInfo {
    pub image_data_url: String,
    pub expires_in_secs: u64,
}

pub struct QrLogin {
    pub info: QrLoginInfo,
    region: String,
    polling_url: String,
    client: Client,
    cookies: Arc<Jar>,
    deadline: tokio::time::Instant,
}

impl QrLogin {
    pub async fn begin(region: &str, locale: &str) -> Result<Self> {
        let region = region_endpoint(region).0.to_owned();
        let cookies = Arc::new(Jar::default());
        let client = Client::builder()
            .cookie_provider(cookies.clone())
            .user_agent(format!("HyperClix/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        let init = parse_json(
            client
                .get("https://account.xiaomi.com/pass/serviceLogin")
                .query(&[("sid", SID), ("_json", "true")])
                .send()
                .await
                .map_err(http_err)?,
        )
        .await?;
        let loc = match locale.trim() {
            "" | "auto" => "en_US".to_owned(),
            s => s.replace('-', "_"),
        };
        let mut params: Vec<(&str, String)> = ["sid", "qs", "callback", "serviceParam", "_sign"]
            .into_iter()
            .map(|k| Ok((k, required(&init, k)?.to_owned())))
            .collect::<Result<_>>()?;
        params.extend([
            ("_qrsize", "400".into()),
            ("_locale", loc),
            ("_hasLogo", "false".into()),
        ]);
        let qr = parse_json(
            client
                .get("https://account.xiaomi.com/longPolling/loginUrl")
                .query(&params)
                .send()
                .await
                .map_err(http_err)?,
        )
        .await?;
        ensure!(
            qr["code"].as_i64() == Some(0),
            "QR init failed: {}",
            qr["code"]
        );
        let image = fetch_bytes(client.get(required(&qr, "qr")?).send().await).await?;
        let secs = qr["timeout"].as_u64().context("QR missing timeout")?;
        Ok(Self {
            info: QrLoginInfo {
                image_data_url: format!("data:image/png;base64,{}", STANDARD.encode(&image)),
                expires_in_secs: secs,
            },
            region,
            polling_url: required(&qr, "lp")?.to_owned(),
            client,
            cookies,
            deadline: tokio::time::Instant::now() + Duration::from_secs(secs),
        })
    }

    pub async fn wait(self) -> Result<Credentials> {
        let auth = loop {
            let rem = self
                .deadline
                .saturating_duration_since(tokio::time::Instant::now());
            ensure!(!rem.is_zero(), "QR code expired");
            match self
                .client
                .get(&self.polling_url)
                .timeout(rem.min(Duration::from_secs(50)))
                .send()
                .await
            {
                Ok(resp) => break parse_json(resp).await?,
                Err(e) if e.is_timeout() => continue,
                Err(e) => return Err(http_err(e)),
            }
        };
        ensure!(
            auth["code"].as_i64() == Some(0),
            "QR auth incomplete: {}",
            auth["code"]
        );
        let user_id = match &auth["userId"] {
            serde_json::Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => bail!("QR auth response missing userId"),
        };
        let exchange = reqwest::Url::parse(required(&auth, "location")?)?;
        let final_url = self
            .client
            .get(exchange.clone())
            .send()
            .await
            .map_err(http_err)?
            .error_for_status()
            .map_err(http_err)?
            .url()
            .clone();
        let urls = [
            exchange,
            final_url,
            reqwest::Url::parse(&format!("{}/", region_endpoint(&self.region).1))?,
            reqwest::Url::parse("https://idm.api.io.mi.com/")?,
        ];
        let (mut token, mut fallback) = (String::new(), String::new());
        for hdr in urls.iter().filter_map(|u| self.cookies.cookies(u)) {
            for (k, v) in hdr
                .to_str()?
                .split(';')
                .filter_map(|p| p.trim().split_once('='))
            {
                if k == "miconnect_serviceToken" {
                    token = v.to_owned();
                } else if k == "serviceToken" {
                    fallback = v.to_owned();
                }
            }
        }
        let service_token = if token.is_empty() { fallback } else { token };
        ensure!(!service_token.is_empty(), "callback missing serviceToken");
        Ok(Credentials {
            sid: SID.into(),
            user_id,
            c_user_id: auth["cUserId"].as_str().unwrap_or_default().into(),
            security: required(&auth, "ssecurity")?.into(),
            service_token,
            region: self.region,
        })
    }
}

pub(crate) fn required<'a>(v: &'a serde_json::Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("missing field {key}"))
}

pub(super) async fn account_post(
    client: &Client,
    c: &Credentials,
    path: &str,
    data: &[u8],
) -> Result<serde_json::Value> {
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce[..8]);
    let mins = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60;
    nonce[8..].copy_from_slice(&(mins as u32).to_be_bytes());
    let key = Sha256::digest([STANDARD.decode(&c.security)?, nonce.to_vec()].concat());
    let enc = STANDARD.encode(aes_encrypt(&key, data)?);
    let mut raw_h = [0u8; 10];
    rand::thread_rng().fill_bytes(&mut raw_h);
    const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let hash: String = raw_h
        .into_iter()
        .map(|v| ALNUM[(v % 62) as usize] as char)
        .collect();
    let sig_in = format!(
        "POST&{path}&data={enc}&rc4_hash__={hash}&{}",
        STANDARD.encode(key)
    );
    let sig = STANDARD.encode(Sha256::digest(sig_in.as_bytes()));
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("_nonce", &STANDARD.encode(nonce))
        .append_pair("data", &enc)
        .append_pair("rc4_hash__", &hash)
        .append_pair("signature", &sig)
        .finish();
    let raw = fetch_bytes(
        client
            .post(format!("{}/app{path}", region_endpoint(&c.region).1))
            .header("User-Agent", "IDM")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("X-XIAOMI-PROTOCAL-FLAG", "PROTOCAL-HTTPS")
            .header("MIOT-ENCRYPT-ALGORITHM", "ENCRYPT-AES")
            .header("SHA-ALGORITHM", "HASH-SHA256")
            .header(
                "Cookie",
                format!("serviceToken={}; cUserId={}", c.service_token, c.c_user_id),
            )
            .timeout(Duration::from_secs(25))
            .body(body)
            .send()
            .await,
    )
    .await?;
    let clear = if raw.starts_with(b"{") {
        raw
    } else {
        aes_decrypt(&key, &STANDARD.decode(raw)?)?
    };
    let val: serde_json::Value = serde_json::from_slice(&clear)?;
    ensure!(
        val["code"].as_i64() == Some(0),
        "account request failed: {}",
        val["code"]
    );
    Ok(val["result"].clone())
}

async fn fetch_bytes(
    res: std::result::Result<reqwest::Response, reqwest::Error>,
) -> Result<Vec<u8>> {
    let resp = res.and_then(|r| r.error_for_status()).map_err(http_err)?;
    Ok(resp.bytes().await.map_err(http_err)?.to_vec())
}

async fn parse_json(resp: reqwest::Response) -> Result<serde_json::Value> {
    let bytes = fetch_bytes(Ok(resp)).await?;
    Ok(serde_json::from_slice(
        bytes.strip_prefix(b"&&&START&&&").unwrap_or(&bytes),
    )?)
}

fn http_err(e: reqwest::Error) -> anyhow::Error {
    anyhow::anyhow!("account HTTP failed: {}", e.without_url())
}
