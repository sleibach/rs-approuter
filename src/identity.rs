use crate::{
    policy::{random, text},
    validated_url,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    response::{IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http::{HeaderMap, Method, StatusCode, Uri, header};
use reqwest::{Client, cookie::Jar};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use url::Url;

const SESSION: &str = "__Host-rs-session";
const STATE: &str = "__Host-rs-login";
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Provider {
    pub kind: String,
    origin: Url,
    authorize: Url,
    token: Url,
    userinfo: Url,
    logout: Url,
    client_id: String,
    client_secret: String,
    scope: String,
    pub app_name: Option<String>,
    trust: Option<crate::trust::Trust>,
    revocation: Option<Url>,
}
impl Provider {
    pub fn validate(&self) -> Result<()> {
        for url in self
            .revocation
            .iter()
            .chain(self.trust.iter().map(|t| &t.jwks))
        {
            crate::destination::secure_url(url.as_str())?;
        }
        for url in [
            &self.origin,
            &self.authorize,
            &self.token,
            &self.userinfo,
            &self.logout,
        ] {
            validated_url(url.as_str())?;
            ensure!(
                url.scheme() == "https" || url.host_str() == Some("127.0.0.1"),
                "Identity endpoints require HTTPS"
            );
        }
        ensure!(
            self.origin.path() == "/"
                && !self.client_id.is_empty()
                && !self.client_secret.is_empty()
                && matches!(self.kind.as_str(), "xsuaa" | "ias"),
            "Invalid identity settings"
        );
        Ok(())
    }
    pub async fn bearer(&self, http: &Client, raw: &str) -> Result<Arc<User>> {
        let claims = self
            .trust
            .as_ref()
            .context("No token trust")?
            .verify(
                http,
                raw,
                &[
                    &self.client_id,
                    self.app_name.as_ref().unwrap_or(&self.client_id),
                ],
            )
            .await?;
        ensure!(
            claims["events"].is_null()
                && (claims["grant_type"].is_string() || claims["sap_id_type"].is_string()),
            "Expected an access token"
        );
        let scopes = match &claims["scope"] {
            serde_json::Value::Array(values) => values
                .iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect(),
            _ => claims["scope"]
                .as_str()
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        };
        let end = Instant::now()
            + Duration::from_secs(
                claims["exp"]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_sub(crate::trust::now())
                    .min(3600),
            );
        Ok(Arc::new(User {
            access: Mutex::new(Access {
                token: raw.into(),
                scopes,
                refresh: None,
                end,
            }),
            refresh_lock: Default::default(),
            closed: Default::default(),
            csrf: crate::policy::Csrf::for_user(),
            profile: serde_json::json!({"sub":claims["sub"]}),
            jars: Mutex::default(),
        }))
    }
    pub fn host(&self) -> &str {
        &self.origin[url::Position::BeforeHost..url::Position::AfterPort]
    }
    fn callback(&self) -> String {
        format!("{}login/callback", self.origin)
    }
}

struct Pending {
    verifier: String,
    return_to: String,
}
pub struct User {
    access: Mutex<Access>,
    refresh_lock: tokio::sync::Mutex<()>,
    pub closed: tokio_util::sync::CancellationToken,
    pub csrf: crate::policy::Csrf,

    profile: serde_json::Value,
    jars: Mutex<HashMap<String, Arc<Jar>>>,
}
struct Access {
    token: String,
    scopes: Vec<String>,
    refresh: Option<String>,
    end: Instant,
}
impl User {
    pub fn token(&self) -> String {
        self.access.lock().unwrap().token.clone()
    }
    pub fn lifetime(&self) -> Duration {
        self.access
            .lock()
            .unwrap()
            .end
            .saturating_duration_since(Instant::now())
    }
    pub async fn refresh(&self, p: &Provider, http: &Client) -> Result<()> {
        let _guard = self.refresh_lock.lock().await;
        let refresh = {
            let a = self.access.lock().unwrap();
            if a.end > Instant::now() + Duration::from_secs(30) || a.refresh.is_none() {
                return Ok(());
            }
            a.refresh.clone().unwrap()
        };
        let grant: Grant = http
            .post(p.token.clone())
            .basic_auth(&p.client_id, Some(&p.client_secret))
            .form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            !grant.access_token.is_empty() && grant.expires_in > 0,
            "Invalid refresh response"
        );
        let mut a = self.access.lock().unwrap();
        a.token = grant.access_token;
        a.end = Instant::now() + Duration::from_secs(grant.expires_in.min(3600));
        if let Some(scope) = grant.scope {
            a.scopes = scope.split_whitespace().map(str::to_owned).collect();
        }
        if let Some(token) = grant.refresh_token {
            a.refresh = Some(token);
        }
        Ok(())
    }

    pub fn allowed(&self, required: &[String]) -> bool {
        required.is_empty()
            || required
                .iter()
                .any(|s| self.access.lock().unwrap().scopes.contains(s))
    }
    pub fn jar(&self, name: &str) -> Arc<Jar> {
        self.jars
            .lock()
            .unwrap()
            .entry(name.into())
            .or_default()
            .clone()
    }
    pub fn info(&self, path: &str) -> Response {
        match path {
            "/currentUser" => Json(&self.profile).into_response(),
            "/attributes" => Json(serde_json::json!({"scopes":self.access.lock().unwrap().scopes}))
                .into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
}
#[derive(Default)]
pub struct Sessions {
    seen: Mutex<HashMap<String, u64>>,
    pending: Mutex<HashMap<String, (Pending, Instant)>>,
    users: Mutex<HashMap<String, (Arc<User>, Instant)>>,
}
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    text(headers, "cookie")
        .split(';')
        .filter_map(|s| s.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}
fn redirect(location: &str, name: &str, value: &str, age: u64) -> Result<Response> {
    let mut res = Redirect::to(location).into_response();
    res.headers_mut().insert(
        header::SET_COOKIE,
        format!("{name}={value}; Path=/; Max-Age={age}; Secure; HttpOnly; SameSite=Lax").parse()?,
    );
    Ok(res)
}
fn put<T>(store: &Mutex<HashMap<String, (T, Instant)>>, value: T, seconds: u64) -> Result<String> {
    let key = random()?;
    let mut map = store.lock().unwrap();
    let now = Instant::now();
    if map.len() >= 8192 {
        map.retain(|_, (_, end)| *end > now);
    }
    ensure!(map.len() < 8192, "Session capacity exhausted");
    map.insert(key.clone(), (value, now + Duration::from_secs(seconds)));
    Ok(key)
}
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    expires_in: u64,
    scope: Option<String>,
    refresh_token: Option<String>,
}
impl Sessions {
    pub fn get(&self, headers: &HeaderMap) -> Option<Arc<User>> {
        let id = cookie(headers, SESSION)?;
        let mut users = self.users.lock().unwrap();
        let (user, end) = users.get(id)?;
        if *end <= Instant::now() {
            users.remove(id);
            return None;
        }
        Some(user.clone())
    }
    pub fn login(&self, p: &Provider, uri: &Uri) -> Result<Response> {
        let verifier = random()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = put(
            &self.pending,
            Pending {
                verifier,
                return_to: uri.path_and_query().context("Missing path")?.to_string(),
            },
            300,
        )?;
        let mut location = p.authorize.clone();
        location.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", &p.client_id),
            ("scope", &p.scope),
            ("redirect_uri", &p.callback()),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
        ]);
        redirect(location.as_str(), STATE, &state, 300)
    }
    pub async fn callback(
        &self,
        p: &Provider,
        client: &Client,
        uri: &Uri,
        headers: &HeaderMap,
    ) -> Result<Response> {
        let args: HashMap<_, _> =
            url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()).collect();
        let Some(state) =
            cookie(headers, STATE).filter(|s| args.get("state").is_some_and(|v| v == s))
        else {
            return Ok(StatusCode::BAD_REQUEST.into_response());
        };
        let pending = self.pending.lock().unwrap().remove(state);
        let (Some((pending, _)), Some(code)) = (
            pending.filter(|(_, expires)| *expires > Instant::now()),
            args.get("code"),
        ) else {
            return Ok(StatusCode::BAD_REQUEST.into_response());
        };
        let grant: Grant = client
            .post(p.token.clone())
            .basic_auth(&p.client_id, Some(&p.client_secret))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_ref()),
                ("redirect_uri", &p.callback()),
                ("code_verifier", &pending.verifier),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            grant.expires_in > 0 && !grant.access_token.is_empty(),
            "Invalid grant"
        );
        let profile: serde_json::Value = client
            .get(p.userinfo.clone())
            .bearer_auth(&grant.access_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            profile["sub"].as_str().is_some_and(|v| !v.is_empty()),
            "Missing subject"
        );
        let expires = grant.expires_in.min(3600);
        let ttl = if grant.refresh_token.is_some() {
            3600
        } else {
            expires
        };
        let user = User {
            access: Mutex::new(Access {
                token: grant.access_token,
                refresh: grant.refresh_token,
                end: Instant::now() + Duration::from_secs(expires),
                scopes: grant
                    .scope
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect(),
            }),
            refresh_lock: Default::default(),
            closed: Default::default(),
            profile,
            csrf: crate::policy::Csrf::for_user(),
            jars: Mutex::default(),
        };
        let id = put(&self.users, Arc::new(user), ttl)?;
        let mut res = redirect(&pending.return_to, SESSION, &id, ttl)?;
        res.headers_mut().append(
            header::SET_COOKIE,
            format!("{STATE}=; Path=/; Max-Age=0; Secure; HttpOnly; SameSite=Lax").parse()?,
        );
        Ok(res)
    }
    pub async fn backchannel(
        &self,
        p: &Provider,
        http: &Client,
        body: axum::body::Body,
    ) -> Result<()> {
        let bytes = axum::body::to_bytes(body, 65536).await?;
        let token = url::form_urlencoded::parse(&bytes)
            .find(|(k, _)| k == "logout_token")
            .context("Missing logout token")?
            .1;
        let claims = p
            .trust
            .as_ref()
            .context("No logout trust")?
            .verify(http, &token, &[&p.client_id])
            .await?;
        let now = crate::trust::now();
        let jti = claims["jti"]
            .as_str()
            .filter(|v| !v.is_empty())
            .context("Missing token id")?;
        ensure!(
            claims["events"]["http://schemas.openid.net/event/backchannel-logout"].is_object()
                && claims.get("nonce").is_none()
                && claims["iat"].as_u64().unwrap_or_default() >= now.saturating_sub(300),
            "Invalid logout event"
        );
        let mut seen = self.seen.lock().unwrap();
        seen.retain(|_, expiry| *expiry > now);
        ensure!(
            seen.len() < 8192 && !seen.contains_key(jti),
            "Duplicate logout token"
        );
        seen.insert(jti.to_owned(), now + 360);
        self.users.lock().unwrap().retain(|_, (user, _)| {
            let matches = user.profile["sub"] == claims["sub"]
                && (claims["sid"].is_null() || claims["sid"] == user.profile["sid"]);
            if matches {
                user.closed.cancel();
            }
            !matches
        });
        Ok(())
    }
    pub async fn logout(
        &self,
        http: &Client,
        p: &Provider,
        method: &Method,
        headers: &HeaderMap,
    ) -> Result<Response> {
        if *method != Method::POST
            || text(headers, "origin") != p.origin.origin().ascii_serialization()
        {
            return Ok(StatusCode::FORBIDDEN.into_response());
        }
        if let Some(id) = cookie(headers, SESSION) {
            let removed = self.users.lock().unwrap().remove(id);
            if let Some((user, _)) = removed {
                user.closed.cancel();
                if let Some(url) = &p.revocation {
                    let _guard = user.refresh_lock.lock().await;
                    let token = {
                        let a = user.access.lock().unwrap();
                        a.refresh.as_ref().unwrap_or(&a.token).clone()
                    };
                    let _ = http
                        .post(url.clone())
                        .basic_auth(&p.client_id, Some(&p.client_secret))
                        .form(&[("token", token)])
                        .send()
                        .await;
                }
            }
        }
        redirect(p.logout.as_str(), SESSION, "", 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn expiry_and_capacity() {
        let sessions = Sessions::default();
        let p:Provider=serde_json::from_value(serde_json::json!({"origin":"https://app.example","kind":"xsuaa","clientId":"id","clientSecret":"key","scope":"openid","token":"https://id.example/token","userinfo":"https://id.example/me","authorize":"https://id.example/login","logout":"https://id.example/logout"})).unwrap();
        p.validate().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("{SESSION}=old; {STATE}=stale").parse().unwrap(),
        );
        let user = User {
            access: Mutex::new(Access {
                token: "gone".into(),
                refresh: None,
                end: Instant::now(),
                scopes: vec![],
            }),
            closed: Default::default(),
            refresh_lock: Default::default(),
            profile: serde_json::Value::Null,
            csrf: crate::policy::Csrf::for_user(),
            jars: Mutex::default(),
        };
        let user = Arc::new(user);
        sessions.users.lock().unwrap().insert(
            "old".into(),
            (user.clone(), Instant::now() + Duration::from_secs(60)),
        );
        assert!(sessions.get(&headers).is_some());
        sessions.users.lock().unwrap().get_mut("old").unwrap().1 = Instant::now();
        assert!(sessions.get(&headers).is_none());
        let pending = || Pending {
            verifier: "check".into(),
            return_to: "/".into(),
        };
        sessions
            .pending
            .lock()
            .unwrap()
            .insert("stale".into(), (pending(), Instant::now()));
        let callback = "/login/callback?state=stale&code=code".parse().unwrap();
        assert_eq!(
            sessions
                .callback(&p, &Client::new(), &callback, &headers)
                .await
                .unwrap()
                .status(),
            400
        );
        assert_eq!(
            sessions
                .login(&p, &Uri::from_static("/start"))
                .unwrap()
                .status(),
            303
        );
        sessions.pending.lock().unwrap().clear();
        sessions
            .users
            .lock()
            .unwrap()
            .extend((0..8192).map(|i| (i.to_string(), (user.clone(), Instant::now()))));
        let key = put(&sessions.users, user, 60).unwrap();
        assert_eq!(sessions.users.lock().unwrap().len(), 1);
        assert!(sessions.users.lock().unwrap().contains_key(&key));
        let end = Instant::now() + Duration::from_secs(60);
        sessions
            .pending
            .lock()
            .unwrap()
            .extend((0..8192).map(|i| (i.to_string(), (pending(), end))));
        assert!(sessions.login(&p, &Uri::from_static("/")).is_err());
        sessions.pending.lock().unwrap().get_mut("99").unwrap().1 = Instant::now();
        assert_eq!(
            sessions.login(&p, &Uri::from_static("/")).unwrap().status(),
            303
        );
        headers.insert(header::ORIGIN, "https://app.example".parse().unwrap());
        assert_eq!(
            sessions
                .logout(&Client::new(), &p, &Method::POST, &headers)
                .await
                .unwrap()
                .status(),
            303
        );
        let mut invalid = p;
        invalid.revocation = Some(Url::parse("https://id.example/revoke").unwrap());
        invalid.kind = "other".into();
        assert!(invalid.validate().is_err());
        invalid.token = Url::parse("http://insecure.example").unwrap();
        assert!(invalid.validate().is_err());
    }
}
