use crate::{identity::User, validated_url};
use anyhow::{Context, Result, ensure};
use http::{HeaderMap, header};
use reqwest::{Client, Proxy};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use url::Url;

#[derive(Deserialize)]
pub struct Service {
    #[serde(skip)]
    cached: Mutex<Option<(Instant, String)>>,
    url: String,
    clientid: String,
    clientsecret: String,
    uri: Option<String>,
    onpremise_proxy_host: Option<String>,
    onpremise_proxy_http_port: Option<Value>,
}
impl Service {
    async fn grant(&self, client: &Client) -> Result<String> {
        let mut cached = self.cached.lock().await;
        if let Some((end, token)) = &*cached
            && *end > Instant::now()
        {
            return Ok(token.clone());
        }
        let url = secure_url(&self.url)?.join("/oauth/token")?;
        let grant: Value = client
            .post(url)
            .basic_auth(&self.clientid, Some(&self.clientsecret))
            .form(&[("grant_type", "client_credentials")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let token = grant["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing service token")?
            .to_owned();
        if let Some(ttl) = grant["expires_in"].as_u64().filter(|ttl| *ttl > 30) {
            *cached = Some((
                Instant::now() + Duration::from_secs(ttl.min(3600) - 30),
                token.clone(),
            ));
        }
        Ok(token)
    }
}
pub fn secure_url(raw: &str) -> Result<Url> {
    let url = validated_url(raw)?;
    ensure!(
        url.scheme() == "https" || url.host_str() == Some("127.0.0.1"),
        "Token transfer requires TLS"
    );
    Ok(url)
}
#[derive(Clone)]
pub struct Target {
    pub url: Url,
    pub auth: Option<String>,
    pub client: Client,
}
#[derive(Default)]
pub struct Services {
    public: Mutex<HashMap<String, (Instant, Target)>>,
    destination: Option<Service>,
    connectivity: Option<Service>,
}
impl Services {
    pub fn parse(raw: &str) -> Result<Self> {
        let bindings: Value = serde_json::from_str(raw)?;
        let get = |name: &str| {
            bindings[name]
                .as_array()
                .and_then(|list| list.first())
                .map(|b| serde_json::from_value(b["credentials"].clone()))
                .transpose()
        };
        Ok(Self {
            public: Mutex::default(),
            destination: get("destination")?,
            connectivity: get("connectivity")?,
        })
    }
    pub fn available(&self) -> bool {
        self.destination.is_some()
    }
    pub async fn resolve(&self, http: &Client, name: &str, user: Option<&User>) -> Result<Target> {
        if user.is_none()
            && let Some((until, t)) = self.public.lock().await.get(name)
            && *until > Instant::now()
        {
            return Ok(t.clone());
        }
        let service = self
            .destination
            .as_ref()
            .context("Destination binding required")?;
        let mut endpoint = secure_url(service.uri.as_deref().context("Destination URI missing")?)?
            .join("destination-configuration/v1/destinations/")?;
        endpoint
            .path_segments_mut()
            .expect("HTTP base")
            .pop_if_empty()
            .push(name);
        let mut request = http.get(endpoint).bearer_auth(service.grant(http).await?);
        if let Some(user) = user {
            request = request.header("X-user-token", user.token());
        }
        let result: Value = request.send().await?.error_for_status()?.json().await?;
        let cfg = &result["destinationConfiguration"];
        let raw = cfg["URL"].as_str().context("Destination URL missing")?;
        let auth = cfg["Authentication"]
            .as_str()
            .context("Missing authentication type")?;
        if cfg["ProxyType"] == "OnPremise" {
            let conn = self
                .connectivity
                .as_ref()
                .context("Connectivity required")?;
            let host = conn
                .onpremise_proxy_host
                .as_deref()
                .context("Missing proxy host")?;
            let port = conn
                .onpremise_proxy_http_port
                .as_ref()
                .context("Missing proxy port")?;
            let port = port
                .as_str()
                .map_or_else(|| port.to_string(), str::to_owned)
                .parse::<u16>()?;
            let mut headers = HeaderMap::new();
            if auth == "PrincipalPropagation" {
                headers.insert(
                    "sap-connectivity-authentication",
                    format!("Bearer {}", user.context("Login required")?.token()).parse()?,
                );
            } else {
                ensure!(
                    auth == "NoAuthentication",
                    "Unsupported on-premise authentication"
                );
            }
            if let Some(id) = cfg["CloudConnectorLocationId"].as_str() {
                headers.insert("sap-connectivity-scc-location_id", id.parse()?);
            }
            let proxy = Proxy::all(format!("http://{host}:{port}"))?
                .custom_http_auth(format!("Bearer {}", conn.grant(http).await?).parse()?)
                .headers(headers);
            let client = crate::client_builder().proxy(proxy).build()?;
            return Ok(Target {
                url: validated_url(raw)?,
                client,
                auth: None,
            });
        }
        ensure!(cfg["ProxyType"] == "Internet", "Unsupported proxy type");
        let auth = match auth {
            "NoAuthentication" => None,
            "OAuth2UserTokenExchange" | "OAuth2ClientCredentials" | "BasicAuthentication" => {
                ensure!(
                    auth != "OAuth2UserTokenExchange" || user.is_some(),
                    "User token required"
                );
                let h = &result["authTokens"][0]["http_header"];
                ensure!(
                    h["key"]
                        .as_str()
                        .is_some_and(|k| k.eq_ignore_ascii_case(header::AUTHORIZATION.as_str())),
                    "Invalid authorization header"
                );
                Some(
                    h["value"]
                        .as_str()
                        .context("Missing authorization")?
                        .to_owned(),
                )
            }
            _ => anyhow::bail!("Unsupported destination authentication"),
        };
        let url = if auth.is_some() {
            secure_url(raw)?
        } else {
            validated_url(raw)?
        };
        let target = Target {
            url,
            auth,
            client: http.clone(),
        };
        if target.auth.is_none() && user.is_none() {
            self.public.lock().await.insert(
                name.to_owned(),
                (Instant::now() + Duration::from_secs(30), target.clone()),
            );
        }
        Ok(target)
    }
}
