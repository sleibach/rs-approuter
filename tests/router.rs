use axum::{
    Router,
    body::{Body, to_bytes},
    response::{IntoResponse, Response},
};
use http::{HeaderMap, Method, Request, StatusCode, Uri};
use rs_approuter::{App, Config, Extension};
use serde_json::json;
use std::path::Path;
use tower::ServiceExt;

async fn backend(id: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/base", listener.local_addr().unwrap());
    let router = Router::new().fallback(move |r: Request<Body>| async move {
        for h in ["cookie", "authorization", "x-csrf-token"] {
            assert!(!r.headers().contains_key(h))
        }
        let (parts, body) = r.into_parts();
        format!(
            "{} {} {} {}",
            id,
            parts.method,
            parts.uri,
            String::from_utf8_lossy(&to_bytes(body, 100).await.unwrap())
        )
    });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}
async fn send(r: &Router, method: &str, path: &str, headers: &[(&str, &str)]) -> Response {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v)
    }
    r.clone()
        .oneshot(req.body(Body::from("ok")).unwrap())
        .await
        .unwrap()
}
async fn read(r: Response) -> String {
    String::from_utf8(to_bytes(r.into_body(), 10000).await.unwrap().to_vec()).unwrap()
}
fn config(data: serde_json::Value, dest: &str) -> Config {
    Config::parse(&data.to_string(), dest, Path::new(".")).unwrap()
}
#[tokio::test]
async fn ordered_destinations() {
    let dest =
        json!([{"name":"a","url":backend("one").await},{"name":"b","url":backend("two").await}]);
    let r=App::new(config(json!({"authenticationMethod":"none","routes":[
 {"source":"^/api/(.*)$","target":"/read/$1","destination":"a","httpMethods":["GET"]},
 {"source":"^/api/(.*)$","target":"/write/$1","destination":"b","httpMethods":["POST","PUT","PATCH","DELETE"],"csrfProtection":false}
 ]}),&dest.to_string())).unwrap().router();
    for m in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
        let res = send(
            &r,
            m,
            "/api/books?q=a%26b",
            &[("authorization", "Bearer user"), ("cookie", "private=1")],
        )
        .await;
        let expected = if m == "GET" {
            "one GET /base/read".to_owned()
        } else {
            format!("two {m} /base/write")
        };
        assert_eq!(read(res).await, format!("{expected}/books?q=a%26b ok"))
    }
    for path in [
        "/api/%2e%2e/a",
        "/api/%252e%252e/a",
        "/api/a%2Fb",
        "/api//x",
    ] {
        assert_eq!(send(&r, "GET", path, &[]).await.status(), 400)
    }
}
#[tokio::test]
async fn policies() {
    let r=App::new(config(json!({"authenticationMethod":"none","routes":[{"source":"^/api$","destination":"a"}],
 "cors":[{"uriPattern":"^/api$","allowedOrigin":[{"host":"app.example","protocol":"https"}],"allowedMethods":["GET","POST"],"allowedHeaders":["x-csrf-token"],"allowedCredentials":true}]
 }),&json!([{"name":"a","url":backend("one").await}]).to_string())).unwrap().router();
    for (origin, h, status) in [
        ("https://app.example", "X-CSRF-Token", 204),
        ("https://other.example", "x-csrf-token", 403),
        ("https://app.example", "private", 403),
    ] {
        let res = send(
            &r,
            "OPTIONS",
            "/api",
            &[
                ("origin", origin),
                ("access-control-request-method", "POST"),
                ("access-control-request-headers", h),
            ],
        )
        .await;
        assert_eq!(res.status(), status);
        assert_eq!(
            res.headers().contains_key("access-control-allow-origin"),
            status == 204
        );
    }
    let res = send(
        &r,
        "GET",
        "/api",
        &[("origin", "https://app.example"), ("x-csrf-token", "fetch")],
    )
    .await;
    assert_eq!(
        res.headers()["access-control-allow-origin"],
        "https://app.example"
    );
    assert_eq!(res.headers()["cache-control"], "no-store");
    let cookie = res.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let token = res.headers()["x-csrf-token"].to_str().unwrap();
    for (c, t, status) in [
        (cookie, token, 200),
        ("", token, 403),
        (cookie, "wrong", 403),
    ] {
        assert_eq!(
            send(&r, "POST", "/api", &[("cookie", c), ("x-csrf-token", t)])
                .await
                .status(),
            status
        )
    }
}
struct Hook;
impl Extension for Hook {
    fn before(&self, _: &Method, u: &Uri, _: &mut HeaderMap) -> Option<Response> {
        (u.path() == "/health").then(|| StatusCode::NO_CONTENT.into_response())
    }
    fn after(&self, _: &Method, _: &Uri, r: &mut Response) {
        r.headers_mut().insert("x-hook", "yes".parse().unwrap());
    }
}
#[tokio::test]
async fn local_and_hooks() {
    let r=App::new(config(json!({"authenticationMethod":"none","routes":[{"source":"^/ui/(.*)$","target":"/$1","localDir":"examples"}]}),"[]")).unwrap().with_extension(Hook).router();
    let res = send(&r, "GET", "/health", &[]).await;
    assert_eq!(res.status(), 204);
    assert_eq!(res.headers()["x-hook"], "yes");
    assert_eq!(
        read(send(&r, "GET", "/ui/bookshop.json", &[]).await).await,
        include_str!("../examples/bookshop.json")
    );
    assert_eq!(send(&r, "GET", "/unknown", &[]).await.status(), 404);
}
#[tokio::test]
async fn bookshop() {
    let cfg = Config::parse(
        include_str!("../examples/bookshop.json"),
        r#"[{"name":"srv-api","url":"https://example.org"}]"#,
        Path::new("."),
    )
    .unwrap();
    let r = App::new(cfg).unwrap().router();
    for path in ["/", "/books/"] {
        let res = send(&r, "GET", path, &[]).await;
        assert_eq!(res.headers()["location"], "/caprsbooks/index.html");
        assert_eq!(res.headers()["x-content-type-options"], "nosniff");
    }
    assert_eq!(
        send(&r, "POST", "/odata/v4/browse/Books", &[])
            .await
            .status(),
        405
    );
}
#[test]
fn rejects_unsupported_settings() {
    for rule in [
        json!({"source":".","destination":"missing"}),
        json!({"source":".","redirect":"/test","authenticationType":"xsuaa"}),
        json!({"source":".","redirect":"//evil"}),
        json!({"source":".","redirect":"/test","scope":"read"}),
    ] {
        assert!(
            Config::parse(
                &json!({"authenticationMethod":"none","routes":[rule]}).to_string(),
                "[]",
                Path::new(".")
            )
            .is_err()
        );
    }
}

struct DefaultHook;
impl Extension for DefaultHook {}
#[test]
fn config_boundaries() {
    for (spec, dest) in [
        (json!({"authenticationMethod":"invalid","routes":[]}), "[]"),
        (
            json!({"routes":[]}),
            r#"[{"name":"","url":"https://test.example"}]"#,
        ),
        (
            json!({"routes":[]}),
            r#"[{"name":"a","url":"http://test.example","forwardAuthToken":true}]"#,
        ),
        (
            json!({"routes":[]}),
            r#"[{"name":"a","url":"file:///tmp"}]"#,
        ),
        (
            json!({"routes":[]}),
            r#"[{"name":"a","url":"mailto:test"}]"#,
        ),
        (
            json!({"routes":[]}),
            r#"[{"name":"a","url":"https://user:test@host"}]"#,
        ),
    ] {
        assert!(Config::parse(&spec.to_string(), dest, Path::new(".")).is_err());
    }
    for rule in [
        json!({"source":".","destination":".."}),
        json!({"source":"."}),
        json!({"source":".","localDir":"examples","httpMethods":["POST"]}),
        json!({"source":".","localDir":"examples","target":"//bad"}),
    ] {
        assert!(
            Config::parse(
                &json!({"authenticationMethod":"none","routes":[rule]}).to_string(),
                "[]",
                Path::new(".")
            )
            .is_err()
        );
    }
}
#[tokio::test]
async fn local_boundaries() {
    let r=App::new(config(json!({"authenticationMethod":"none","routes":[{"source":"^/unsafe","target":"/../private","localDir":"examples"},{"source":"^/(.*)$","target":"/$1","localDir":".","cacheControl":"private"}]}),"[]")).unwrap().with_extension(DefaultHook).router();
    for (path, status) in [
        ("/unsafe", 400),
        ("/examples", 404),
        ("/missing", 404),
        ("/", 404),
        ("/README.md", 200),
    ] {
        let res = send(&r, "GET", path, &[]).await;
        assert_eq!(res.status(), status);
        if status == 200 {
            assert_eq!(res.headers()["cache-control"], "private");
        }
    }
    assert_eq!(read(send(&r, "HEAD", "/README.md", &[]).await).await, "");
}
#[tokio::test]
async fn proxy_limits() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let backend = Router::new().fallback(|req: Request<Body>| async move {
        if req.uri().path() == "/switch" {
            return (
                StatusCode::SWITCHING_PROTOCOLS,
                [("upgrade", "unknown"), ("connection", "upgrade")],
            )
                .into_response();
        }
        vec![0u8; 16 * 1024 * 1024 + 1].into_response()
    });
    tokio::spawn(async move { axum::serve(listener, backend).await.unwrap() });
    let r=App::new(config(json!({"authenticationMethod":"none","routes":[{"source":".","destination":"limited","csrfProtection":false}]}),&json!([{"name":"limited","url":base}]).to_string())).unwrap().router();
    assert_eq!(send(&r, "GET", "/switch", &[]).await.status(), 502);
    assert_eq!(send(&r, "GET", "/large", &[]).await.status(), 502);
    assert_eq!(
        send(&r, "GET", "/ws", &[("upgrade", "websocket")])
            .await
            .status(),
        400
    );
    let req = Request::post("/large")
        .body(Body::from(vec![0u8; 16 * 1024 * 1024 + 1]))
        .unwrap();
    assert_eq!(r.oneshot(req).await.unwrap().status(), 413);
}
#[tokio::test]
async fn subscriptions() {
    let tenants = rs_approuter::Tenants::default();
    let router = tenants.router();
    let cfg = || {
        config(
            json!({"authenticationMethod":"none","routes":[{"source":".","redirect":"/home"}]}),
            "[]",
        )
    };
    let h = [("host", "app.example")];
    assert_eq!(send(&router, "GET", "/", &h).await.status(), 421);
    tenants.subscribe("app.example".into(), cfg()).unwrap();
    assert!(tenants.subscribe("app.example".into(), cfg()).is_err());
    assert_eq!(send(&router, "GET", "/", &h).await.status(), 307);
    assert!(tenants.unsubscribe("app.example"));
    assert_eq!(send(&router, "GET", "/", &h).await.status(), 421);
}
