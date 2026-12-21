//! Only a configured provider may supply keys. Request headers never select a URL.
use anyhow::{Context, Result, ensure};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use url::Url;

#[derive(Deserialize)]
pub struct Trust {
    issuer: String,
    pub jwks: Url,
    #[serde(skip)]
    keys: Mutex<Option<(Instant, Value)>>,
}
impl Trust {
    pub async fn verify(&self, http: &Client, raw: &str, aud: &[&str]) -> Result<Value> {
        let header = decode_header(raw)?;
        ensure!(header.alg == Algorithm::RS256, "Expected RS256");
        let kid = header.kid.context("Key id required")?;
        let mut keys = self.keys.lock().await;
        if keys.as_ref().is_none_or(|(end, _)| *end <= Instant::now()) {
            let result: Value = http
                .get(self.jwks.clone())
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            *keys = Some((Instant::now() + Duration::from_secs(300), result));
        }
        let key = keys.as_ref().unwrap().1["keys"]
            .as_array()
            .context("Missing keys")?
            .iter()
            .find(|key| {
                key["kid"] == kid
                    && key["kty"] == "RSA"
                    && (key["use"].is_null() || key["use"] == "sig")
            })
            .context("Unknown signing key")?;
        let public = DecodingKey::from_rsa_components(
            key["n"].as_str().context("Missing n")?,
            key["e"].as_str().context("Missing e")?,
        )?;
        drop(keys);
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_required_spec_claims(&["iss", "aud", "sub", "exp"]);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(aud);
        validation.validate_nbf = true;
        validation.leeway = 0;
        let claims = decode::<Value>(raw, &public, &validation)?.claims;
        ensure!(
            claims["iat"].as_u64().is_some_and(|t| t <= now() + 30),
            "Invalid issued time"
        );
        Ok(claims)
    }
}
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub fn binding(kind: &str, origin: &str, vcap: &str) -> Result<Value> {
    let data: Value = serde_json::from_str(vcap)?;
    let ias = kind == "ias";
    let c = &data[if ias { "identity" } else { "xsuaa" }][0]["credentials"];
    let host = c["url"]
        .as_str()
        .context("Missing provider binding")?
        .trim_end_matches('/');
    let (auth, token, profile, logout, jwks, issuer) = if ias {
        (
            "/oauth2/authorize",
            "/oauth2/token",
            "/oauth2/userinfo",
            "/oauth2/logout",
            "/oauth2/certs",
            "",
        )
    } else {
        (
            "/oauth/authorize",
            "/oauth/token",
            "/userinfo",
            "/logout.do",
            "/token_keys",
            "/oauth/token",
        )
    };
    Ok(
        json!({"origin":origin,"kind":kind,"clientId":c["clientid"],"clientSecret":c["clientsecret"],
    "scope":"openid","appName":c["xsappname"],"authorize":format!("{host}{auth}"),"token":format!("{host}{token}"),
    "userinfo":format!("{host}{profile}"),"logout":format!("{host}{logout}"),
    "revocation":ias.then(||format!("{host}/oauth2/revoke")),
    "trust":{"issuer":format!("{host}{issuer}"),"jwks":format!("{host}{jwks}")}}),
    )
}
