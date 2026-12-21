use crate::{
    OAuth,
    policy::{Cors, CorsSpec, response_headers},
};
use anyhow::{Context, Result, bail, ensure};
use http::{HeaderMap, Method};
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
};
use url::Url;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Descriptor {
    websockets: Option<WebSockets>,
    welcome_file: Option<String>,
    authentication_method: Option<String>,
    routes: Vec<Rule>,
    #[serde(default)]
    cors: Vec<CorsSpec>,
    #[serde(default)]
    response_headers: Vec<Header>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Header {
    pub name: String,
    pub value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Rule {
    scope: Option<Scope>,
    source: String,
    target: Option<String>,
    destination: Option<String>,
    service: Option<String>,
    local_dir: Option<PathBuf>,
    redirect: Option<String>,
    authentication_type: Option<String>,
    http_methods: Option<Vec<String>>,
    csrf_protection: Option<bool>,
    cache_control: Option<String>,
}

pub(crate) enum Backend {
    Local(PathBuf),
    Repository,
    Redirect(String),
    UserApi,
    Destination(String, Option<Url>, bool),
}
pub(crate) struct Route {
    pub protected: bool,
    pub scopes: Vec<String>,
    pub source: Regex,
    pub target: Option<String>,
    pub methods: Vec<Method>,
    pub backend: Backend,
    pub csrf: bool,
    pub cache: Option<http::HeaderValue>,
}
pub struct Config {
    pub(crate) services: crate::destination::Services,
    pub(crate) identity: Option<crate::identity::Provider>,
    pub(crate) websockets: bool,
    pub(crate) routes: Vec<Route>,
    pub(crate) welcome: Option<String>,
    pub(crate) headers: HeaderMap,
    pub(crate) cors: Vec<Cors>,
    pub(crate) repo: Option<Url>,
    pub(crate) oauth: Option<OAuth>,
    pub(crate) local_ui: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Destination {
    name: String,
    url: String,
    #[serde(default)]
    forward_auth_token: bool,
}
fn directory(path: PathBuf) -> Result<PathBuf> {
    ensure!(path.is_dir(), "Missing UI directory {}", path.display());
    Ok(path.canonicalize()?)
}
fn redirect(path: String) -> Result<String> {
    let value = if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    };
    ensure!(
        crate::safe_path(&value) && value.is_ascii() && value.parse::<http::HeaderValue>().is_ok(),
        "Invalid redirect"
    );
    Ok(value)
}
impl Config {
    /// Parse routes without process-wide configuration, for embedding or testing.
    pub fn parse(json: &str, destinations: &str, root: &Path) -> Result<Self> {
        Self::with_services(json, destinations, root, None, "{}")
    }
    pub fn with_services(
        json: &str,
        destinations: &str,
        root: &Path,
        provider: Option<serde_json::Value>,
        vcap: &str,
    ) -> Result<Self> {
        let identity: Option<crate::identity::Provider> =
            provider.map(serde_json::from_value).transpose()?;
        if let Some(p) = &identity {
            p.validate()?;
        }
        let services = crate::destination::Services::parse(vcap)?;
        let spec: Descriptor = serde_json::from_str(json).context("invalid xs-app.json")?;
        let mut urls = HashMap::new();
        for d in serde_json::from_str::<Vec<Destination>>(destinations)
            .context("invalid destinations")?
        {
            let url = if d.forward_auth_token {
                crate::destination::secure_url(&d.url)?
            } else {
                crate::validated_url(&d.url)?
            };
            ensure!(
                !d.name.is_empty() && urls.insert(d.name, (url, d.forward_auth_token)).is_none(),
                "Duplicate or empty destination"
            );
        }
        let auth = spec.authentication_method.as_deref().unwrap_or("route");
        ensure!(
            matches!(auth, "route" | "none"),
            "Unsupported authenticationMethod"
        );
        ensure!(!spec.routes.is_empty(), "No routes configured");
        let mut routes = vec![];
        for rule in spec.routes {
            let protected = match rule.authentication_type.as_deref() {
                Some("none") => false,
                None if auth == "none" => false,
                Some(kind)
                    if auth == "route" && identity.as_ref().is_some_and(|p| p.kind == kind) =>
                {
                    true
                }
                _ => bail!("Route needs explicit matching authentication"),
            };
            let mut scopes = match rule.scope {
                Some(Scope::One(scope)) => vec![scope],
                Some(Scope::Many(list)) => list,
                None => vec![],
            };
            ensure!(
                scopes.is_empty() || protected,
                "Scope requires authentication"
            );
            for scope in &mut scopes {
                if scope.contains("$XSAPPNAME") {
                    *scope = scope.replace(
                        "$XSAPPNAME",
                        identity
                            .as_ref()
                            .and_then(|p| p.app_name.as_deref())
                            .context("Scope needs xsappname")?,
                    );
                }
            }
            let backend = match (
                rule.destination,
                rule.local_dir,
                rule.service,
                rule.redirect,
            ) {
                (Some(name), None, None, None) => {
                    ensure!(
                        !name.is_empty() && name != "." && name != ".." && !name.contains('/'),
                        "Invalid destination name"
                    );
                    if let Some((url, forward)) = urls.get(&name) {
                        ensure!(!forward || protected, "Token forwarding requires login");
                        Backend::Destination(name, Some(url.clone()), *forward)
                    } else {
                        ensure!(services.available(), "Unknown destination {name}");
                        Backend::Destination(name, None, false)
                    }
                }
                (None, None, Some(service), None)
                    if service == "sap-approuter-userapi" && protected =>
                {
                    Backend::UserApi
                }
                (None, Some(dir), None, None) => Backend::Local(directory(root.join(dir))?),
                (None, None, Some(service), None) if service == "html5-apps-repo-rt" => {
                    Backend::Repository
                }
                (None, None, None, Some(path)) if rule.target.is_none() => {
                    Backend::Redirect(redirect(path)?)
                }
                _ => bail!("Each route needs exactly one supported backend"),
            };
            let writable = matches!(backend, Backend::Destination(..));
            let methods = match rule.http_methods {
                Some(list) => {
                    ensure!(!list.is_empty(), "Empty httpMethods");
                    list.iter()
                        .map(|m| {
                            ensure!(
                                matches!(m.as_str(), "GET" | "HEAD")
                                    || (writable
                                        && matches!(
                                            m.as_str(),
                                            "PUT" | "POST" | "PATCH" | "DELETE" | "OPTIONS"
                                        )),
                                "Unsupported method {m}"
                            );
                            Ok(m.parse()?)
                        })
                        .collect::<Result<Vec<Method>>>()?
                }
                None if writable => vec![
                    Method::GET,
                    Method::HEAD,
                    Method::POST,
                    Method::PUT,
                    Method::DELETE,
                    Method::PATCH,
                    Method::OPTIONS,
                ],
                None => vec![Method::GET, Method::HEAD],
            };
            let source = Regex::new(&rule.source)?;
            if let Some(target) = &rule.target {
                ensure!(
                    !target.contains("://")
                        && !target.starts_with("//")
                        && !target.contains(['?', '#', '\\']),
                    "Invalid route target"
                );
                for part in target.split('$').skip(1) {
                    let n = part
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect::<String>()
                        .parse::<usize>()?;
                    ensure!(n < source.captures_len(), "Unknown capture in route target");
                }
            }
            routes.push(Route {
                protected,
                scopes,
                source,
                target: rule.target,
                backend,
                methods,
                csrf: rule.csrf_protection.unwrap_or(writable),
                cache: rule.cache_control.map(|s| s.parse()).transpose()?,
            });
        }
        Ok(Self {
            services,
            identity,
            websockets: spec.websockets.is_some_and(|w| w.enabled),
            routes,
            welcome: spec.welcome_file.map(redirect).transpose()?,
            headers: response_headers(spec.response_headers)?,
            cors: spec
                .cors
                .into_iter()
                .map(Cors::new)
                .collect::<Result<_>>()?,
            repo: None,
            oauth: None,
            local_ui: None,
        })
    }

    pub fn from_env() -> Result<Self> {
        let path =
            PathBuf::from(env::var_os("XS_APP_CONFIG").unwrap_or_else(|| "xs-app.json".into()));
        let json = std::fs::read_to_string(&path)
            .with_context(|| format!("Cannot read {}", path.display()))?;
        let destinations = match env::var("destinations") {
            Ok(raw) => raw,
            Err(_) => env::var("SRV_API_URL")
                .map(|url| serde_json::json!([{"name":"srv-api","url":url}]).to_string())
                .unwrap_or_else(|_| "[]".into()),
        };
        let vcap = env::var("VCAP_SERVICES").unwrap_or_else(|_| "{}".into());
        let provider = match env::var("RS_PROVIDER") {
            Ok(kind) => Some(crate::trust::binding(
                &kind,
                &env::var("RS_ORIGIN")?,
                &vcap,
            )?),
            Err(_) => env::var("RS_IDENTITY")
                .ok()
                .map(|s| serde_json::from_str(&s))
                .transpose()?,
        };
        let mut cfg = Self::with_services(
            &json,
            &destinations,
            path.parent().unwrap_or(Path::new(".")),
            provider,
            &vcap,
        )?;
        if cfg.needs_repo() {
            if let Some(ui) = env::var_os("UI_DIR") {
                cfg.local_ui = Some(directory(ui.into())?);
            } else if let Ok(url) = env::var("HTML5_REPO_URL") {
                cfg.repo = Some(crate::validated_url(&url)?);
            } else {
                cfg.bind_repo(&env::var("VCAP_SERVICES")?)?;
            }
        }
        Ok(cfg)
    }
    pub(crate) fn needs_repo(&self) -> bool {
        self.routes
            .iter()
            .any(|r| matches!(r.backend, Backend::Repository))
    }
    pub(crate) fn bind_repo(&mut self, vcap: &str) -> Result<()> {
        let binding = crate::parse_binding(vcap)?;
        self.repo = Some(crate::validated_url(&binding.credentials.uri)?);
        self.oauth = crate::oauth_from_credentials(&binding.credentials)?;
        ensure!(
            self.oauth.is_some(),
            "Missing HTML5 repository OAuth credentials"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSockets {
    enabled: bool,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Scope {
    One(String),
    Many(Vec<String>),
}
