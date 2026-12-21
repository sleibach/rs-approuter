use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{Method, Request, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::any,
};
use reqwest::Client;
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use url::Url;

mod config;
mod runtime;
mod subscriptions;
mod trust;
use axum::body::HttpBody;
use http_body_util::Limited;
pub use runtime::protect;
mod destination;
mod identity;
mod tenants;
use reqwest::cookie::CookieStore;
pub use tenants::{Tenants, from_env};
mod policy;
pub use config::Config;
use config::{Backend, Route};
use http::{HeaderMap, Uri, header};
use policy::{Csrf, text};
const LIMIT: usize = 16 * 1024 * 1024;

pub trait Extension: Send + Sync {
    fn before(&self, _method: &Method, _uri: &Uri, _headers: &mut HeaderMap) -> Option<Response> {
        None
    }
    fn after(&self, _method: &Method, _uri: &Uri, _response: &mut Response) {}
}
pub struct App {
    config: Config,
    sessions: identity::Sessions,
    client: Client,
    token: Mutex<Option<Token>>,
    csrf: Csrf,
    extensions: Vec<Box<dyn Extension>>,
}
#[derive(Clone)]
pub struct OAuth {
    token_url: Url,
    client_id: String,
    client_secret: String,
}
struct Token {
    value: String,
    expires: Instant,
}

#[derive(Deserialize)]
struct Binding {
    credentials: Credentials,
}
#[derive(Deserialize)]
struct Credentials {
    uri: String,
    #[serde(default)]
    uaa: Option<Uaa>,
    #[serde(default)]
    clientid: Option<String>,
    #[serde(default)]
    clientsecret: Option<String>,
}
#[derive(Deserialize)]
struct Uaa {
    url: String,
    clientid: Option<String>,
    clientsecret: Option<String>,
}

fn parse_binding(raw: &str) -> Result<Binding> {
    let services: HashMap<String, Vec<serde_json::Value>> = serde_json::from_str(raw)?;
    let binding = services
        .into_values()
        .flatten()
        .find(|b| {
            (b["label"] == "html5-apps-repo"
                || b["tags"]
                    .as_array()
                    .is_some_and(|tags| tags.iter().any(|t| t == "html5-apps-repo-rt")))
                && (b["plan"].is_null() || b["plan"] == "app-runtime")
        })
        .context("Missing HTML5 runtime binding")?;
    Ok(serde_json::from_value(binding)?)
}
fn oauth_from_credentials(c: &Credentials) -> Result<Option<OAuth>> {
    let uaa = match &c.uaa {
        Some(uaa) => uaa,
        None => return Ok(None),
    };
    let client_id = uaa
        .clientid
        .clone()
        .or_else(|| c.clientid.clone())
        .context("HTML5 binding misses clientid")?;
    let client_secret = uaa
        .clientsecret
        .clone()
        .or_else(|| c.clientsecret.clone())
        .context("HTML5 binding misses clientsecret")?;
    Ok(Some(OAuth {
        token_url: validated_url(&uaa.url)?.join("/oauth/token")?,
        client_id,
        client_secret,
    }))
}
fn validated_url(value: &str) -> Result<Url> {
    let mut url = Url::parse(value)?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Expected a plain base URL"
    );
    if !url.path().ends_with('/') {
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid base"))?
            .push("");
    }
    ensure!(
        matches!(url.scheme(), "https" | "http") && url.host_str().is_some(),
        "Expected an absolute http(s) URL"
    );
    Ok(url)
}

fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
}
impl App {
    pub fn new(config: Config) -> Result<Self> {
        Ok(Self {
            config,
            sessions: identity::Sessions::default(),
            client: client_builder().build()?,
            token: Mutex::new(None),
            csrf: Csrf::default(),
            extensions: vec![],
        })
    }
    pub fn with_extension(mut self, extension: impl Extension + 'static) -> Self {
        self.extensions.push(Box::new(extension));
        self
    }
    pub fn router(self) -> Router {
        Router::new()
            .fallback(any(handle))
            .with_state(Arc::new(self))
    }
    async fn bearer(&self) -> Result<Option<String>> {
        let Some(oauth) = &self.config.oauth else {
            return Ok(None);
        };
        let mut saved = self.token.lock().await;
        if let Some(token) = &*saved
            && token.expires > Instant::now() + Duration::from_secs(30)
        {
            return Ok(Some(token.value.clone()));
        }
        let response = self
            .client
            .post(oauth.token_url.clone())
            .basic_auth(&oauth.client_id, Some(&oauth.client_secret))
            .form(&[("grant_type", "client_credentials")])
            .send()
            .await?
            .error_for_status()?;
        #[derive(Deserialize)]
        struct Grant {
            access_token: String,
            expires_in: Option<u64>,
        }
        let grant: Grant = response.json().await?;
        *saved = Some(Token {
            value: grant.access_token.clone(),
            expires: Instant::now()
                + Duration::from_secs(grant.expires_in.unwrap_or(300).min(86400)),
        });
        Ok(Some(grant.access_token))
    }
}

fn safe_path(path: &str) -> bool {
    if !path.starts_with('/') || path.contains("//") {
        return false;
    }
    path.split('/').all(|segment| {
        percent_encoding::percent_decode_str(segment)
            .decode_utf8()
            .is_ok_and(|s| {
                !matches!(s.as_ref(), "." | "..")
                    && !s.contains(['/', '\\', '%', '?', '#'])
                    && !s.chars().any(char::is_control)
            })
    })
}

async fn handle(State(app): State<Arc<App>>, mut req: Request<Body>) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let mut entered = 0;
    let early = app.extensions.iter().find_map(|e| {
        entered += 1;
        e.before(&method, &uri, req.headers_mut())
    });
    let mut response = match early {
        Some(r) => r,
        None => dispatch(&app, req)
            .await
            .unwrap_or_else(|_| (StatusCode::BAD_GATEWAY, "Upstream unavailable").into_response()),
    };
    response.headers_mut().extend(app.config.headers.clone());
    if app.config.identity.is_some() || response.headers().contains_key("x-csrf-token") {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    // Gorouter uses JSESSIONID to establish affinity before the OAuth redirect.
    if response.headers().contains_key(header::SET_COOKIE) {
        let key = policy::random().expect("system entropy");
        response.headers_mut().append(
            header::SET_COOKIE,
            format!("JSESSIONID={key}; Path=/; Secure; HttpOnly; SameSite=Lax")
                .parse()
                .unwrap(),
        );
    }
    for e in app.extensions[..entered].iter().rev() {
        e.after(&method, &uri, &mut response);
    }
    response
}

async fn dispatch(app: &App, req: Request<Body>) -> Result<Response> {
    let (mut parts, body) = req.into_parts();
    let upgrade = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();
    let path = parts.uri.path();
    if !safe_path(path) {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    let config = &app.config;
    if let Some(p) = &config.identity {
        if text(&parts.headers, "host") != p.host() {
            return Ok(StatusCode::MISDIRECTED_REQUEST.into_response());
        }
        if path == "/login/callback" && parts.method == Method::GET {
            return app
                .sessions
                .callback(p, &app.client, &parts.uri, &parts.headers)
                .await;
        }
        if path == "/logout/backchannel" && parts.method == Method::POST {
            return Ok(
                if app.sessions.backchannel(p, &app.client, body).await.is_ok() {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_REQUEST
                }
                .into_response(),
            );
        }
        if path == "/logout" {
            return app
                .sessions
                .logout(&app.client, p, &parts.method, &parts.headers)
                .await;
        }
    }
    let preflight = parts.method == Method::OPTIONS
        && parts
            .headers
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let method = if preflight {
        text(&parts.headers, "access-control-request-method")
    } else {
        parts.method.as_str()
    };
    if path == "/"
        && !preflight
        && matches!(method, "GET" | "HEAD")
        && let Some(w) = &config.welcome
    {
        return Ok(Redirect::temporary(w).into_response());
    }
    let mut allow = vec![];
    for route in &config.routes {
        let Some(captures) = route.source.captures(path) else {
            continue;
        };
        if !route.methods.iter().any(|m| m.as_str() == method) {
            allow.extend(route.methods.iter().map(Method::as_str));
            continue;
        }
        let mut rewritten = String::new();
        if let Some(target) = &route.target {
            if !target.starts_with('/') {
                rewritten.push('/')
            }
            captures.expand(target, &mut rewritten);
        } else {
            rewritten.push_str(path)
        }
        if !safe_path(&rewritten) {
            return Ok(StatusCode::BAD_REQUEST.into_response());
        }
        let cors = config.cors.iter().find(|c| c.applies(path, &parts.headers));
        let grant = cors.and_then(|c| c.grant(&parts.headers, method, preflight));
        let bearer = text(&parts.headers, "authorization").strip_prefix("Bearer ");
        let user = if route.protected && !preflight {
            let provider = config.identity.as_ref().unwrap();
            let authenticated = match bearer {
                Some(token) => provider.bearer(&app.client, token).await.ok(),
                None => app.sessions.get(&parts.headers),
            };
            let Some(user) = authenticated else {
                if method == "GET" && text(&parts.headers, "accept").contains("text/html") {
                    return app
                        .sessions
                        .login(config.identity.as_ref().unwrap(), &parts.uri);
                }
                return Ok(StatusCode::UNAUTHORIZED.into_response());
            };
            user.refresh(provider, &app.client).await?;
            if !user.allowed(&route.scopes) {
                return Ok(StatusCode::FORBIDDEN.into_response());
            }
            Some(user)
        } else {
            None
        };
        let csrf = user.as_ref().map_or(&app.csrf, |u| &u.csrf);
        let mut response = if preflight {
            if grant.is_some() {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::FORBIDDEN
            }
            .into_response()
        } else if route.csrf
            && !(route.protected && bearer.is_some())
            && !matches!(method, "GET" | "HEAD" | "OPTIONS")
            && !csrf.valid(&parts.headers)
        {
            (StatusCode::FORBIDDEN, [("x-csrf-token", "Required")]).into_response()
        } else {
            let mut response = forward(
                app,
                route,
                &rewritten,
                &parts,
                body,
                user.as_deref(),
                upgrade,
            )
            .await?;
            if response.status().is_success() {
                if let Some(cache) = &route.cache {
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, cache.clone());
                }
                if route.csrf
                    && matches!(method, "GET" | "HEAD")
                    && text(&parts.headers, "x-csrf-token").eq_ignore_ascii_case("fetch")
                {
                    csrf.issue(&parts.headers, &mut response)?;
                }
            }
            response
        };
        if let Some(headers) = grant {
            response.headers_mut().extend(headers);
        }
        if cors.is_some() {
            response
                .headers_mut()
                .append(header::VARY, "Origin".parse()?);
        }
        if preflight {
            response.headers_mut().append(
                header::VARY,
                "Access-Control-Request-Method, Access-Control-Request-Headers".parse()?,
            );
        }
        return Ok(response);
    }
    if allow.is_empty() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    allow.sort_unstable();
    allow.dedup();
    Ok((
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, allow.join(", "))],
    )
        .into_response())
}

async fn forward(
    app: &App,
    route: &Route,
    path: &str,
    parts: &http::request::Parts,
    body: Body,
    user: Option<&identity::User>,
    upgrade: Option<hyper::upgrade::OnUpgrade>,
) -> Result<Response> {
    let mut jar = None;
    let mut auth = None;
    let mut client = app.client.clone();
    let ws = parts.headers.contains_key(header::UPGRADE);
    if ws
        && (!app.config.websockets
            || !matches!(route.backend, Backend::Destination(..))
            || parts.method != Method::GET
            || !text(&parts.headers, "upgrade").eq_ignore_ascii_case("websocket")
            || upgrade.is_none())
    {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    if ws && let Some(origin) = parts.headers.get(header::ORIGIN) {
        let expected = format!("https://{}", text(&parts.headers, "host"));
        if origin != expected.as_str() {
            return Ok(StatusCode::FORBIDDEN.into_response());
        }
    }
    let base = match &route.backend {
        Backend::UserApi => return Ok(user.unwrap().info(path)),
        Backend::Redirect(to) => return Ok(Redirect::temporary(to).into_response()),
        Backend::Local(root) => return local_file(root, &path[1..], &parts.method).await,
        Backend::Repository => {
            if let Some(root) = &app.config.local_ui {
                let relative = path[1..].split_once('/').map_or("", |(_, file)| file);
                return local_file(root, relative, &parts.method).await;
            }
            if let Some(token) = app.bearer().await? {
                auth = Some(format!("Bearer {token}"));
            }
            app.config.repo.clone().context("Missing repository URL")?
        }
        Backend::Destination(name, url, forward) => {
            if let Some(u) = user {
                jar = Some(u.jar(name));
            }
            if let Some(url) = url {
                if *forward {
                    auth = Some(format!("Bearer {}", user.unwrap().token()));
                }
                url.clone()
            } else {
                let target = app.config.services.resolve(&client, name, user).await?;
                auth = target.auth;
                client = target.client;
                target.url
            }
        }
    };
    let mut url = scoped_url(&base, path)?;
    url.set_query(parts.uri.query());
    if body.size_hint().lower() > LIMIT as u64 {
        return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    }
    let mut upstream = client.request(parts.method.clone(), url.clone());
    if !body.is_end_stream() {
        if let Some(size) = body.size_hint().exact() {
            upstream = upstream.header(header::CONTENT_LENGTH, size);
        }
        upstream = upstream.body(reqwest::Body::wrap_stream(
            Body::new(Limited::new(body, LIMIT)).into_data_stream(),
        ));
    }
    if let Some(value) = auth {
        upstream = upstream.header(header::AUTHORIZATION, value);
    }
    if let Some(value) = jar.as_ref().and_then(|j| j.cookies(&url)) {
        upstream = upstream.header(header::COOKIE, value);
    }
    if ws {
        upstream = upstream
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket");
        for h in [
            "sec-websocket-key",
            "sec-websocket-version",
            "sec-websocket-protocol",
        ] {
            if let Some(v) = parts.headers.get(h) {
                upstream = upstream.header(h, v);
            }
        }
    }
    for name in [
        "accept",
        "accept-language",
        "content-type",
        "if-none-match",
        "if-modified-since",
        "if-match",
        "if-unmodified-since",
        "range",
        "if-range",
        "prefer",
        "odata-version",
        "odata-maxversion",
        "maxdataserviceversion",
        "x-correlation-id",
        "traceparent",
    ] {
        if let Some(v) = parts.headers.get(name) {
            upstream = upstream.header(name, v)
        }
    }
    let response = upstream.send().await?;
    if let Some(jar) = jar {
        jar.set_cookies(
            &mut response.headers().get_all(header::SET_COOKIE).iter(),
            &url,
        );
    }
    let mut out = Response::builder().status(response.status());
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        ensure!(
            ws && text(response.headers(), "upgrade").eq_ignore_ascii_case("websocket"),
            "Unexpected protocol"
        );
        for h in [
            "connection",
            "upgrade",
            "sec-websocket-accept",
            "sec-websocket-protocol",
        ] {
            if let Some(v) = response.headers().get(h) {
                out = out.header(h, v);
            }
        }
        let mut remote = response.upgrade().await?;
        let closed = user.map(|u| u.closed.clone()).unwrap_or_default();
        let ttl = user.map_or(Duration::from_secs(86400), |u| u.lifetime());
        let lease = parts.extensions.get::<runtime::Lease>().cloned();
        tokio::spawn(async move {
            let _lease = lease;
            let local = upgrade.unwrap().await?;
            let mut socket = hyper_util::rt::TokioIo::new(local);
            let copy = tokio::io::copy_bidirectional(&mut socket, &mut remote);
            tokio::select! { _=closed.cancelled()=>{}, _=tokio::time::timeout(ttl,copy)=>{} }
            Ok::<_, anyhow::Error>(())
        });
        return Ok(out.body(Body::empty())?);
    }
    for name in [
        "content-type",
        "cache-control",
        "etag",
        "last-modified",
        "odata-version",
        "content-language",
        "vary",
        "preference-applied",
        "content-range",
        "accept-ranges",
        "content-disposition",
        "retry-after",
        "x-correlation-id",
    ] {
        for v in response.headers().get_all(name) {
            out = out.header(name, v);
        }
    }
    ensure!(
        response.content_length().is_none_or(|n| n <= LIMIT as u64),
        "Upstream body too large"
    );
    let stream = Body::from_stream(response.bytes_stream());
    Ok(out.body(Body::new(Limited::new(stream, LIMIT)))?)
}
async fn local_file(root: &Path, relative: &str, method: &Method) -> Result<Response> {
    let mut file = root.join(
        percent_encoding::percent_decode_str(relative)
            .decode_utf8()?
            .as_ref(),
    );
    if relative.is_empty() || relative.ends_with('/') {
        file.push("index.html")
    }
    let Ok(file) = tokio::fs::canonicalize(file).await else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if !file.starts_with(root) || !file.is_file() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let mime = mime_guess::from_path(&file).first_or_octet_stream();
    let bytes = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(tokio_util::io::ReaderStream::new(
            tokio::fs::File::open(file).await?,
        ))
    };
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime.as_ref())
        .body(bytes)?)
}
#[test]
fn mixed_bindings() {
    let b=parse_binding(r#"{"other":[{"credentials":{}}],"repo":[{"label":"html5-apps-repo","plan":"app-host"},{"label":"html5-apps-repo","plan":"app-runtime","credentials":{"uri":"https://repo.example"}}]}"#).unwrap();
    assert_eq!(b.credentials.uri, "https://repo.example");
}

fn scoped_url(base: &Url, path: &str) -> Result<Url> {
    let url = base.join(&format!(".{path}"))?;
    ensure!(
        url.origin() == base.origin() && url.path().starts_with(base.path()),
        "Invalid target"
    );
    Ok(url)
}
#[test]
fn destination_base_is_confined() {
    let url = validated_url("https://example.com/prefix/").unwrap();
    assert!(scoped_url(&url, "/../secret").is_err());
    assert_eq!(scoped_url(&url, "/ok").unwrap().path(), "/prefix/ok");
}
