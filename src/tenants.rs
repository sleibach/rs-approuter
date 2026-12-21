use crate::{App, Config, policy::text};
use anyhow::{Result, ensure};
use axum::{Router, body::Body, response::IntoResponse, routing::any};
use http::{Request, StatusCode};
use serde::Deserialize;
use std::{
    collections::HashMap,
    env,
    path::Path,
    sync::{Arc, RwLock},
};
use tower::ServiceExt;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Tenant {
    pub subscription_id: Option<String>,
    config: String,
    destinations: serde_json::Value,
    identity: Option<serde_json::Value>,
    services: Option<serde_json::Value>,
}

impl Tenant {
    pub fn load(&self) -> Result<Config> {
        let file = Path::new(&self.config);
        let services = self
            .services
            .clone()
            .unwrap_or(serde_json::json!({}))
            .to_string();
        let mut config = Config::with_services(
            &std::fs::read_to_string(file)?,
            &self.destinations.to_string(),
            file.parent().unwrap(),
            self.identity.clone(),
            &services,
        )?;
        if config.needs_repo() {
            config.bind_repo(&services)?;
        }
        Ok(config)
    }
}

pub fn from_env() -> Result<Router> {
    let Some(path) = env::var_os("RS_TENANTS") else {
        let app = App::new(Config::from_env()?)?.router();
        return match env::var("RS_SUBSCRIPTIONS") {
            Ok(settings) => crate::subscriptions::install(app, &settings),
            Err(_) => Ok(app),
        };
    };
    let tenants: HashMap<String, Tenant> = serde_json::from_slice(&std::fs::read(&path)?)?;
    ensure!(!tenants.is_empty(), "No tenants configured");
    let apps = Tenants::default();
    for (host, t) in tenants {
        let file = Path::new(&path).parent().unwrap().join(t.config);
        let t = Tenant {
            config: file.to_string_lossy().to_string(),
            ..t
        };
        ensure!(
            t.subscription_id.is_none(),
            "Use RS_SUBSCRIPTIONS for subscription-controlled tenants"
        );
        let config = t.load()?;
        apps.subscribe(host, config)?;
    }
    Ok(apps.router())
}

/// Trusted provisioning interface. No tenant management endpoint is exposed to clients.
#[derive(Clone, Default)]
pub struct Tenants(Arc<RwLock<HashMap<String, Router>>>);
impl Tenants {
    pub fn subscribe(&self, host: String, config: Config) -> Result<()> {
        host.parse::<http::uri::Authority>()?;
        if let Some(identity) = &config.identity {
            ensure!(identity.host() == host, "Tenant origin mismatch");
        }
        let app = App::new(config)?.router();
        let mut apps = self.0.write().unwrap();
        ensure!(!apps.contains_key(&host), "Host already subscribed");
        apps.insert(host, app);
        Ok(())
    }
    pub fn unsubscribe(&self, host: &str) -> bool {
        self.0.write().unwrap().remove(host).is_some()
    }
    pub fn router(&self) -> Router {
        let apps = self.clone();
        Router::new().fallback(any(move |req: Request<Body>| {
            let app = apps
                .0
                .read()
                .unwrap()
                .get(text(req.headers(), "host"))
                .cloned();
            async move {
                match app {
                    Some(app) => app.oneshot(req).await.unwrap(),
                    None => StatusCode::MISDIRECTED_REQUEST.into_response(),
                }
            }
        }))
    }
}
