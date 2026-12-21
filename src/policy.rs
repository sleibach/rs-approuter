use crate::config::Header;
use anyhow::{Result, ensure};
use axum::response::{IntoResponse, Response};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use url::Url;

pub(crate) fn response_headers(list: Vec<Header>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for h in list {
        let name = h.name.parse::<HeaderName>()?;
        ensure!(
            !name.as_str().starts_with("access-control-")
                && !matches!(
                    name.as_str(),
                    "set-cookie"
                        | "transfer-encoding"
                        | "content-length"
                        | "connection"
                        | "location"
                        | "x-csrf-token"
                        | "vary"
                ),
            "Reserved response header"
        );
        headers.insert(name, h.value.parse()?);
    }
    Ok(headers)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct CorsSpec {
    uri_pattern: String,
    host_pattern: Option<String>,
    allowed_origin: Vec<Origin>,
    allowed_methods: Vec<String>,
    #[serde(default)]
    allowed_headers: Vec<String>,
    #[serde(default)]
    expose_headers: Vec<String>,
    #[serde(default)]
    allowed_credentials: bool,
    max_age: Option<u32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    protocol: String,
    host: String,
    port: Option<u16>,
}
pub(crate) struct Cors {
    path: Regex,
    host: Option<Regex>,
    origins: Vec<String>,
    methods: Vec<String>,
    allowed: Vec<String>,
    expose: Vec<String>,
    credentials: bool,
    age: Option<u32>,
}
impl Cors {
    pub fn new(s: CorsSpec) -> Result<Self> {
        let mut origins = vec![];
        for o in s.allowed_origin {
            ensure!(
                matches!(o.protocol.as_str(), "http" | "https")
                    && !o.host.contains(['*', '/', '@', '?', '#', '\\', ':']),
                "Expected exact CORS host and protocol"
            );
            let port = o.port.map(|p| format!(":{p}")).unwrap_or_default();
            let u = Url::parse(&format!("{}://{}{port}", o.protocol, o.host))?;
            origins.push(u.origin().ascii_serialization());
        }
        ensure!(
            !origins.is_empty() && !s.allowed_methods.is_empty(),
            "Missing CORS origin or methods"
        );
        for m in &s.allowed_methods {
            m.parse::<Method>()?;
        }
        for h in s.allowed_headers.iter().chain(&s.expose_headers) {
            h.parse::<HeaderName>()?;
        }
        Ok(Self {
            path: Regex::new(&s.uri_pattern)?,
            host: s.host_pattern.map(|p| Regex::new(&p)).transpose()?,
            origins,
            methods: s.allowed_methods,
            allowed: s.allowed_headers,
            expose: s.expose_headers,
            credentials: s.allowed_credentials,
            age: s.max_age,
        })
    }
    pub fn applies(&self, path: &str, headers: &HeaderMap) -> bool {
        self.path.is_match(path)
            && self
                .host
                .as_ref()
                .is_none_or(|h| h.is_match(text(headers, "host")))
    }
    pub fn grant(&self, headers: &HeaderMap, method: &str, preflight: bool) -> Option<HeaderMap> {
        let origin = text(headers, "origin");
        if !self.origins.iter().any(|o| o == origin) || !self.methods.iter().any(|m| m == method) {
            return None;
        }
        let mut out = HeaderMap::new();
        out.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.parse().ok()?);
        if self.credentials {
            out.insert(
                header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        }
        if preflight {
            let requested = text(headers, "access-control-request-headers");
            if !requested.is_empty()
                && requested.split(',').any(|h| {
                    !self
                        .allowed
                        .iter()
                        .any(|v| v.eq_ignore_ascii_case(h.trim()))
                })
            {
                return None;
            }
            out.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                self.methods.join(", ").parse().ok()?,
            );
            if !self.allowed.is_empty() {
                out.insert(
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    self.allowed.join(", ").parse().ok()?,
                );
            }
            if let Some(age) = self.age {
                out.insert(header::ACCESS_CONTROL_MAX_AGE, age.into());
            }
        } else if !self.expose.is_empty() {
            out.insert(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                self.expose.join(", ").parse().ok()?,
            );
        }
        Some(out)
    }
}
pub(crate) fn text<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

const COOKIE: &str = "__Host-cap-router=";
const TTL: Duration = Duration::from_secs(1800);
#[derive(Default)]
pub(crate) struct Csrf(Mutex<HashMap<String, (String, Instant)>>, Option<usize>);
pub(crate) fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
fn session(headers: &HeaderMap) -> Option<&str> {
    text(headers, "cookie")
        .split(';')
        .find_map(|s| s.trim().strip_prefix(COOKIE))
}
impl Csrf {
    pub fn for_user() -> Self {
        Self(Mutex::default(), Some(8))
    }
    pub fn valid(&self, headers: &HeaderMap) -> bool {
        let Some(id) = session(headers) else {
            return false;
        };
        let sessions = self.0.lock().unwrap();
        sessions.get(id).is_some_and(|(token, expires)| {
            *expires > Instant::now()
                && bool::from(
                    token
                        .as_bytes()
                        .ct_eq(text(headers, "x-csrf-token").as_bytes()),
                )
        })
    }
    pub fn issue(&self, headers: &HeaderMap, response: &mut Response) -> Result<()> {
        let now = Instant::now();
        let mut sessions = self.0.lock().unwrap();
        let token = if let Some((token, expires)) = session(headers).and_then(|id| sessions.get(id))
            && *expires > now
        {
            token.clone()
        } else {
            if sessions.len() >= self.1.unwrap_or(8192) {
                sessions.retain(|_, (_, end)| *end > now);
            }
            if sessions.len() >= self.1.unwrap_or(8192) {
                *response = StatusCode::SERVICE_UNAVAILABLE.into_response();
                return Ok(());
            }
            let id = random()?;
            let token = random()?;
            response.headers_mut().append(
                header::SET_COOKIE,
                format!(
                    "{COOKIE}{id}; Path=/; Max-Age={}; Secure; HttpOnly; SameSite=Strict",
                    TTL.as_secs()
                )
                .parse()?,
            );
            sessions.insert(id, (token.clone(), now + TTL));
            token
        };
        response
            .headers_mut()
            .insert("x-csrf-token", token.parse()?);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn sessions_reuse_and_expire() {
        let csrf = Csrf::default();
        let mut h = HeaderMap::new();
        let mut res = StatusCode::OK.into_response();
        csrf.issue(&h, &mut res).unwrap();
        let id = res.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        h.insert(header::COOKIE, id.parse().unwrap());
        let mut second = StatusCode::OK.into_response();
        csrf.issue(&h, &mut second).unwrap();
        assert_eq!(
            second.headers()["x-csrf-token"],
            res.headers()["x-csrf-token"]
        );
        assert!(!second.headers().contains_key(header::SET_COOKIE));
        let end = Instant::now() + TTL;
        csrf.0
            .lock()
            .unwrap()
            .extend((1..8192).map(|i| (i.to_string(), ("valid".into(), end))));
        csrf.issue(&HeaderMap::new(), &mut second).unwrap();
        assert_eq!(second.status(), 503);
        csrf.0
            .lock()
            .unwrap()
            .get_mut(session(&h).unwrap())
            .unwrap()
            .1 = Instant::now();
        let mut refreshed = StatusCode::OK.into_response();
        csrf.issue(&h, &mut refreshed).unwrap();
        assert_ne!(
            refreshed.headers()["x-csrf-token"],
            res.headers()["x-csrf-token"]
        );
    }
    #[test]
    fn cors_boundaries() {
        let spec = json!({"uriPattern":".","hostPattern":"^site$","allowedOrigin":[{"protocol":"https","host":"app.example","port":8443}],"allowedMethods":["GET"],"maxAge":60,"exposeHeaders":["etag"]});
        let parse = |v| Cors::new(serde_json::from_value(v).unwrap());
        let policy = parse(spec.clone()).unwrap();
        let mut h = HeaderMap::new();
        h.insert(header::ORIGIN, "https://app.example:8443".parse().unwrap());
        assert!(!policy.applies("/", &h));
        h.insert(header::HOST, "site".parse().unwrap());
        assert!(policy.applies("/", &h));
        let options = policy.grant(&h, "GET", true).unwrap();
        assert_eq!(options["access-control-max-age"], "60");
        assert!(!options.contains_key("access-control-allow-credentials"));
        assert_eq!(
            policy.grant(&h, "GET", false).unwrap()["access-control-expose-headers"],
            "etag"
        );
        assert!(policy.grant(&h, "POST", false).is_none());
        let mut credentialed = spec.clone();
        credentialed["allowedCredentials"] = json!(true);
        credentialed["allowedHeaders"] = json!(["content-type"]);
        credentialed["exposeHeaders"] = json!([]);
        credentialed["maxAge"] = json!(null);
        let cors = parse(credentialed).unwrap();
        h.insert(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "other".parse().unwrap(),
        );
        assert!(cors.grant(&h, "GET", true).is_none());
        h.insert(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "Content-Type".parse().unwrap(),
        );
        let grant = cors.grant(&h, "GET", true).unwrap();
        assert_eq!(grant["access-control-allow-credentials"], "true");
        assert_eq!(grant["access-control-allow-headers"], "content-type");
        assert!(
            !cors
                .grant(&h, "GET", false)
                .unwrap()
                .contains_key("access-control-expose-headers")
        );
        assert_eq!(
            response_headers(vec![Header {
                name: "x-test".into(),
                value: "ok".into()
            }])
            .unwrap()["x-test"],
            "ok"
        );
        let mut invalid = spec;
        invalid["allowedOrigin"][0]["host"] = json!("*");
        assert!(parse(invalid.clone()).is_err());
        invalid["allowedOrigin"] = json!([]);
        assert!(parse(invalid).is_err());
        assert!(
            response_headers(vec![Header {
                name: "set-cookie".into(),
                value: "x".into()
            }])
            .is_err()
        );
    }
}
