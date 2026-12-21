//! One admission budget per process, shared by every mounted tenant.
use crate::policy::text;
use anyhow::{Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::State,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use std::{
    env,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub type Lease = Arc<OwnedSemaphorePermit>;
struct Runtime {
    slots: Arc<Semaphore>,
    limit: usize,
    rate: u32,
    window: Mutex<(Instant, u32)>,
    requests: AtomicU64,
    rejected: AtomicU64,
    errors: AtomicU64,
    metrics: Option<String>,
    log: bool,
}
pub fn protect(router: Router) -> Result<Router> {
    let limit: usize = env::var("RS_MAX_INFLIGHT")
        .unwrap_or("128".into())
        .parse()?;
    let rate: u32 = env::var("RS_RATE_PER_SECOND")
        .unwrap_or("0".into())
        .parse()?;
    ensure!((1..=65536).contains(&limit), "Invalid RS_MAX_INFLIGHT");
    let metrics = env::var("RS_METRICS_TOKEN").ok();
    ensure!(
        metrics.as_ref().is_none_or(|v| v.len() >= 32),
        "Metrics token too short"
    );
    let state = Arc::new(Runtime {
        slots: Arc::new(Semaphore::new(limit)),
        limit,
        rate,
        window: Mutex::new((Instant::now(), 0)),
        requests: AtomicU64::default(),
        rejected: AtomicU64::default(),
        errors: AtomicU64::default(),
        metrics,
        log: env::var("RS_ACCESS_LOG").as_deref() == Ok("true"),
    });
    Ok(router.layer(middleware::from_fn_with_state(state, admit)))
}
fn trace(incoming: &str) -> String {
    let fields: Vec<_> = incoming.split('-').collect();
    let valid = |id: &str, n| {
        id.len() == n
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && id.bytes().any(|b| b != b'0')
    };
    let mut bytes = [0; 24];
    getrandom::getrandom(&mut bytes).expect("system entropy");
    let id = u128::from_be_bytes(bytes[..16].try_into().unwrap());
    let span = u64::from_be_bytes(bytes[16..].try_into().unwrap());
    if fields.len() == 4
        && fields[0] == "00"
        && valid(fields[1], 32)
        && valid(fields[2], 16)
        && matches!(fields[3], "00" | "01")
    {
        format!("00-{}-{span:016x}-{}", fields[1], fields[3])
    } else {
        format!("00-{id:032x}-{span:016x}-00")
    }
}
async fn admit(State(rt): State<Arc<Runtime>>, mut req: Request<Body>, next: Next) -> Response {
    let start = Instant::now();
    if req.uri().path() == "/-/health" {
        return StatusCode::OK.into_response();
    }
    if req.uri().path() == "/-/metrics" {
        let Some(token) = &rt.metrics else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if !bool::from(
            format!("Bearer {token}")
                .as_bytes()
                .ct_eq(text(req.headers(), "authorization").as_bytes()),
        ) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        return (
            [(header::CACHE_CONTROL, "no-store")],
            format!(
                "rs_requests_total {}\nrs_rejected_total {}\nrs_errors_total {}\nrs_active {}\n",
                rt.requests.load(Relaxed),
                rt.rejected.load(Relaxed),
                rt.errors.load(Relaxed),
                rt.limit - rt.slots.available_permits()
            ),
        )
            .into_response();
    }
    rt.requests.fetch_add(1, Relaxed);
    if rt.rate > 0 {
        let mut window = rt.window.lock().unwrap();
        if window.0.elapsed() >= Duration::from_secs(1) {
            *window = (start, 0);
        }
        if window.1 >= rt.rate {
            rt.rejected.fetch_add(1, Relaxed);
            return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "1")]).into_response();
        }
        window.1 += 1;
    }
    let Ok(permit) = rt.slots.clone().try_acquire_owned() else {
        rt.rejected.fetch_add(1, Relaxed);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
        )
            .into_response();
    };
    let guard = Arc::new(permit);
    req.extensions_mut().insert(guard.clone());
    let parent = trace(text(req.headers(), "traceparent"));
    req.headers_mut()
        .insert("traceparent", parent.parse().unwrap());
    let method = req.method().clone();
    let mut response = next.run(req).await;
    let status = response.status();
    if status.is_server_error() {
        rt.errors.fetch_add(1, Relaxed);
    }
    if rt.log {
        let _ = writeln!(
            std::io::stdout().lock(),
            "{}",
            serde_json::json!({"event":"response","trace_id":&parent[3..35],"span_id":&parent[36..52],"method":method.as_str(),"status":status.as_u16(),"headers_us":start.elapsed().as_micros()})
        );
    }
    response
        .headers_mut()
        .insert("traceparent", parent.parse().unwrap());
    response.map(|body| {
        Body::new(body.map_frame(move |frame| {
            let _lease = &guard;
            frame
        }))
    })
}
