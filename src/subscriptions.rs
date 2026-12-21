//! SaaS callbacks activate only host and tenant pairs provisioned by an operator.
//! A fresh generation prevents reuse of an old tenant's sessions on resubscription.
use crate::{
    App,
    identity::Provider,
    policy::{random, text},
    tenants::Tenant,
    trust,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Body,
    response::{IntoResponse, Response},
    routing::any,
};
use http::{Method, Request, StatusCode};
use serde::Deserialize;
use std::{collections::HashMap, env, path::PathBuf, sync::Arc};
use tokio::{fs, sync::Mutex};
use tower::ServiceExt;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    directory: PathBuf,
    tenants: HashMap<String, Tenant>,
}
struct Site {
    host: String,
    tenant: Tenant,
    marker: PathBuf,
    current: Mutex<Option<(String, Router)>>,
}
impl Site {
    async fn router(&self) -> Result<Option<Router>> {
        let mut current = self.current.lock().await;
        if !fs::try_exists(&self.marker).await? {
            *current = None;
            return Ok(None);
        }
        let generation = fs::read_to_string(&self.marker).await?;
        if let Some((id, router)) = &*current
            && id == &generation
        {
            return Ok(Some(router.clone()));
        }
        let config = self.tenant.load()?;
        if let Some(identity) = &config.identity {
            ensure!(identity.host() == self.host, "Subscription origin mismatch");
        }
        let router = App::new(config)?.router();
        *current = Some((generation, router.clone()));
        Ok(Some(router))
    }
    async fn change(&self, method: &Method) -> Result<Response> {
        match *method {
            Method::PUT => {
                if !fs::try_exists(&self.marker).await? {
                    let key = random()?;
                    let tmp = self.marker.with_extension(&key);
                    fs::write(&tmp, &key).await?;
                    fs::rename(tmp, &self.marker).await?;
                }
                Ok(format!("https://{}", self.host).into_response())
            }
            Method::DELETE => {
                if fs::try_exists(&self.marker).await? {
                    fs::remove_file(&self.marker).await?;
                }
                *self.current.lock().await = None;
                Ok(StatusCode::OK.into_response())
            }
            _ => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
        }
    }
}
struct Registry {
    provider: Provider,
    client: reqwest::Client,
    sites: HashMap<String, Site>,
    base: Router,
}
impl Registry {
    async fn request(&self, req: Request<Body>) -> Result<Response> {
        let host = text(req.headers(), "host");
        if host != self.provider.host() {
            if let Some(site) = self.sites.values().find(|s| s.host == host)
                && let Some(router) = site.router().await?
            {
                return Ok(router.oneshot(req).await.unwrap());
            }
            return Ok(StatusCode::MISDIRECTED_REQUEST.into_response());
        }
        let Some(path) = req.uri().path().strip_prefix("/callback/v1.0/") else {
            return Ok(self.base.clone().oneshot(req).await.unwrap());
        };
        let token = text(req.headers(), "authorization")
            .strip_prefix("Bearer ")
            .unwrap_or_default();
        let Ok(user) = self.provider.bearer(&self.client, token).await else {
            return Ok(StatusCode::UNAUTHORIZED.into_response());
        };
        let scope = format!(
            "{}.Callback",
            self.provider
                .app_name
                .as_deref()
                .context("Missing XSUAA application name")?
        );
        if !user.allowed(&[scope]) {
            return Ok(StatusCode::FORBIDDEN.into_response());
        }
        if path == "dependencies" && req.method() == Method::GET {
            return Ok(Json(serde_json::json!([])).into_response());
        }
        let Some(site) = path
            .strip_prefix("tenants/")
            .and_then(|id| self.sites.get(id))
        else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        site.change(req.method()).await
    }
}
pub fn install(base: Router, settings: &str) -> Result<Router> {
    let config: Settings = serde_json::from_str(settings)?;
    let provider: Provider = serde_json::from_value(trust::binding(
        "xsuaa",
        &env::var("RS_ORIGIN")?,
        &env::var("VCAP_SERVICES")?,
    )?)?;
    provider.validate()?;
    std::fs::create_dir_all(&config.directory)?;
    let mut sites = HashMap::new();
    for (host, t) in config.tenants {
        let id = t
            .subscription_id
            .clone()
            .context("Missing subscription id")?;
        ensure!(
            !id.is_empty()
                && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && !sites.contains_key(&id),
            "Invalid or duplicate subscription id"
        );
        let authority = host.parse::<http::uri::Authority>()?;
        ensure!(
            authority.host() == host && host != provider.host(),
            "Invalid subscriber host"
        );
        t.load()?;
        sites.insert(
            id.clone(),
            Site {
                host,
                tenant: t,
                marker: config.directory.join(id),
                current: Mutex::default(),
            },
        );
    }
    let registry = Arc::new(Registry {
        provider,
        sites,
        client: crate::client_builder().build()?,
        base,
    });
    Ok(Router::new().fallback(any(move |req: Request<Body>| {
        let registry = registry.clone();
        async move {
            match registry.request(req).await {
                Ok(response) => response,
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    })))
}
