use axum::{Json, Router, body::Body, response::IntoResponse};
use http::{Request, StatusCode};
use reqwest::{Client, redirect::Policy};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
};

struct Process(Child, String, PathBuf);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-INT", &self.0.id().to_string()])
            .status();
        let _ = self.0.wait();
        fs::remove_dir_all(&self.2).unwrap()
    }
}
fn start(label: &str, config: Value, settings: Vec<(&str, String)>) -> Process {
    let dir = std::env::temp_dir().join(format!("rs-test-{}-{label}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("xs-app.json"), config.to_string()).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rs-approuter"));
    cmd.env_clear()
        .env("BIND_ADDRESS", "127.0.0.1")
        .env("PORT", "0")
        .current_dir(&dir)
        .stderr(Stdio::piped());
    if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
        cmd.env(
            "LLVM_PROFILE_FILE",
            std::env::current_dir().unwrap().join(profile),
        );
    }
    for (name, value) in settings {
        if name == "RS_TENANTS" {
            fs::write(dir.join("tenants.json"), value).unwrap();
            cmd.env(name, "tenants.json");
        } else {
            cmd.env(name, value);
        }
    }
    let mut child = cmd.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with("Rust approuter listening"), "{line}");
    let base = format!("http://{}", line.split_whitespace().last().unwrap());
    Process(child, base, dir)
}
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    base
}
#[tokio::test]
async fn repository_and_credentials() {
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = count.clone();
    let base = serve(Router::new().fallback(move |req: Request<Body>| {
        let calls = calls.clone();
        async move {
            if req.uri().path() == "/oauth/token" {
                assert_eq!(req.headers()["authorization"], "Basic YTpi");
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Json(json!({"access_token":"service","expires_in":600})).into_response();
            }
            req.headers()
                .get("authorization")
                .map_or("anonymous", |h| h.to_str().unwrap())
                .to_string()
                .into_response()
        }
    }))
    .await;
    let config = json!({"authenticationMethod":"none","routes":[{"source":"^/ui/","service":"html5-apps-repo-rt"},{"source":"^/api","destination":"srv-api"}]});
    let vcap = json!({"repo":[{"plan":"app-runtime","tags":["html5-apps-repo-rt"],"credentials":{"uri":base,"uaa":{"url":base},"clientid":"a","clientsecret":"b"}}]});
    let app = start(
        "repo",
        config.clone(),
        vec![
            ("SRV_API_URL", base.clone()),
            ("VCAP_SERVICES", vcap.to_string()),
        ],
    );
    for path in ["/ui/test", "/ui/second", "/api"] {
        let res = reqwest::get(format!("{}{path}", app.1)).await.unwrap();
        assert_eq!(
            res.text().await.unwrap(),
            if path == "/api" {
                "anonymous"
            } else {
                "Bearer service"
            }
        );
    }
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    let app = start(
        "explicit",
        config.clone(),
        vec![
            ("XS_APP_CONFIG", "xs-app.json".into()),
            ("HTML5_REPO_URL", base.clone()),
            (
                "destinations",
                json!([{"name":"srv-api","url":base}]).to_string(),
            ),
        ],
    );
    assert_eq!(
        reqwest::get(format!("{}/ui/test", app.1))
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "anonymous"
    );
    let app = start(
        "local",
        config,
        vec![("UI_DIR", ".".into()), ("SRV_API_URL", base)],
    );
    assert_eq!(
        reqwest::get(format!("{}/ui/xs-app.json", app.1))
            .await
            .unwrap()
            .status(),
        200
    );
}
fn provider(origin: &str) -> Value {
    json!({"kind":"ias","origin":origin,"authorize":"https://id.example/authorize","token":"https://id.example/token","userinfo":"https://id.example/userinfo","logout":"https://id.example/logout","clientId":"a","clientSecret":"b","scope":"openid"})
}
#[tokio::test]
async fn tenant_boundaries() {
    let app = start(
        "tenants",
        json!({"authenticationMethod":"none","welcomeFile":"home","routes":[{"source":".","redirect":"/home"}]}),
        vec![("RS_TENANTS",json!({
 "a.example":{"config":"xs-app.json","identity":provider("https://a.example"),"destinations":[]},
 "b.example":{"config":"xs-app.json","destinations":[]}
 }).to_string())],
    );
    let client = Client::builder().redirect(Policy::none()).build().unwrap();
    for (host, status) in [
        ("a.example", 307),
        ("b.example", 307),
        ("other.example", 421),
    ] {
        assert_eq!(
            client
                .get(&app.1)
                .header("host", host)
                .send()
                .await
                .unwrap()
                .status(),
            status
        );
    }
}
#[tokio::test]
async fn live_websocket() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        accept_async, connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let msg = ws.next().await.unwrap().unwrap();
        ws.send(msg).await.unwrap();
    });
    let jwt = signed("https://id.example");
    let keys = jwt["jwks"].clone();
    let service = serve(Router::new().fallback(move || async move { Json(keys) })).await;
    let mut provider = provider("https://ws.example");
    provider["clientId"] = json!("client");
    provider["trust"] = json!({"issuer":"https://id.example","jwks":service});
    let app = start(
        "ws",
        json!({"websockets":{"enabled":true},"routes":[{"source":"^/ws","destination":"srv-api","authenticationType":"ias"}]}),
        vec![("SRV_API_URL", base), ("RS_IDENTITY", provider.to_string())],
    );
    let mut request = format!("{}/ws", app.1.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("host", "ws.example".parse().unwrap());
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", jwt["bearer"].as_str().unwrap())
            .parse()
            .unwrap(),
    );
    request
        .headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    let Err(tokio_tungstenite::tungstenite::Error::Http(res)) =
        connect_async(request.clone()).await
    else {
        panic!()
    };
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    request
        .headers_mut()
        .insert("origin", "https://ws.example".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let ping = Message::text("hello");
    socket.send(ping.clone()).await.unwrap();
    assert_eq!(socket.next().await.unwrap().unwrap(), ping);
    server.await.unwrap();
}
#[test]
fn startup_failures() {
    for file in ["missing.json", "examples/bookshop.json"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rs-approuter"))
            .env_remove("VCAP_SERVICES")
            .env_remove("UI_DIR")
            .env_remove("HTML5_REPO_URL")
            .env_remove("destinations")
            .env("XS_APP_CONFIG", file)
            .env("SRV_API_URL", "http://127.0.0.1")
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
}
#[tokio::test]
async fn authenticated_session() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let handler = move |req: Request<Body>| async move {
        let (parts, body) = req.into_parts();
        let path = parts.uri.path();
        let h = parts.headers;
        match path {
            "/token" => {
                let form =
                    String::from_utf8(axum::body::to_bytes(body, 2048).await.unwrap().to_vec())
                        .unwrap();
                assert!(
                    form.contains("code_verifier=")
                        && form.contains("grant_type=authorization_code")
                );
                if form.contains("code=denied") {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                if form.contains("code=expired") {
                    return Json(json!({"access_token":"expired","expires_in":30})).into_response();
                }
                if form.contains("code=empty") {
                    return Json(json!({"access_token":"","expires_in":0})).into_response();
                }
                Json(json!({"access_token":if form.contains("code=badprofile"){"bad"}else{"good"},"expires_in":600,"scope":"read"})).into_response()
            }
            "/userinfo" if h["authorization"] == "Bearer expired" => {
                StatusCode::UNAUTHORIZED.into_response()
            }
            "/userinfo" => Json(if h["authorization"] == "Bearer good" {
                json!({"sub":"sam"})
            } else {
                json!({})
            })
            .into_response(),
            "/oauth/token" => Json(json!({"access_token":"binding"})).into_response(),
            p if p.starts_with("/destination-configuration/") => {
                assert_eq!(h["authorization"], "Bearer binding");
                let name = p.rsplit('/').next().unwrap();
                let (proxy, auth) = match name {
                    "sap" => ("OnPremise", "PrincipalPropagation"),
                    "plain" => ("OnPremise", "NoAuthentication"),
                    "unsupported" => ("OnPremise", "BasicAuthentication"),
                    "none" => ("Internet", "NoAuthentication"),
                    "exchange" | "badheader" => ("Internet", "OAuth2UserTokenExchange"),
                    "badproxy" => ("Other", "NoAuthentication"),
                    _ => ("Internet", "Other"),
                };
                let url = if proxy == "OnPremise" {
                    "http://internal.example".to_string()
                } else {
                    format!("http://127.0.0.1:{port}")
                };
                if name == "exchange" && h.contains_key("x-user-token") {
                    assert_eq!(h["x-user-token"], "good")
                }
                Json(json!({"destinationConfiguration":{"URL":url,"ProxyType":proxy,"Authentication":auth,"CloudConnectorLocationId":if name=="plain"{None}else{Some("office")}},"authTokens":[{"http_header":{"key":if name=="badheader"{"Other"}else{"Authorization"},"value":"Bearer exchanged"}}]})).into_response()
            }
            "/backend" => {
                assert_eq!(h["authorization"], "Bearer good");
                let value = h
                    .get("cookie")
                    .map_or("new", |v| v.to_str().unwrap())
                    .to_owned();
                ([("set-cookie", "sid=ok; Path=/")], value).into_response()
            }
            "/exchange" => h["authorization"]
                .clone()
                .to_str()
                .unwrap()
                .to_string()
                .into_response(),
            "/sap" | "/plain" => {
                assert_eq!(h["proxy-authorization"], "Bearer binding");
                if path == "/sap" {
                    assert_eq!(h["sap-connectivity-scc-location_id"], "office");
                }
                if path == "/sap" {
                    assert_eq!(h["sap-connectivity-authentication"], "Bearer good")
                }
                "proxied".into_response()
            }
            _ => "ok".into_response(),
        }
    };
    let mock = Router::new().fallback(handler);
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut identity = provider("https://a.example");
    identity["token"] = json!(format!("{base}/token"));
    identity["userinfo"] = json!(format!("{base}/userinfo"));
    let services = json!({"destination":[{"credentials":{"uri":base,"url":base,"clientid":"a","clientsecret":"b"}}],"connectivity":[{"credentials":{"url":base,"clientid":"c","clientsecret":"d","onpremise_proxy_host":"127.0.0.1","onpremise_proxy_http_port":port}}]});
    let mut routes = vec![
        json!({"source":"^/user/(.*)$","target":"$1","service":"sap-approuter-userapi","authenticationType":"ias","scope":["read","write"]}),
        json!({"source":"^/admin","scope":"admin","destination":"direct","authenticationType":"ias"}),
        json!({"source":"^/backend","destination":"direct","authenticationType":"ias"}),
        json!({"source":"^/public","destination":"exchange","authenticationType":"none"}),
    ];
    for name in [
        "sap",
        "plain",
        "none",
        "unsupported",
        "badproxy",
        "badheader",
        "exchange",
        "other",
    ] {
        routes.push(
            json!({"source":format!("^/{name}$"),"authenticationType":"ias","destination":name}),
        );
    }
    let app = start(
        "login",
        json!({"routes":routes}),
        vec![
            ("RS_IDENTITY", identity.to_string()),
            ("VCAP_SERVICES", services.to_string()),
            (
                "destinations",
                json!([{"name":"direct","url":base,"forwardAuthToken":true}]).to_string(),
            ),
        ],
    );
    let client = Client::builder().redirect(Policy::none()).build().unwrap();
    let get = |path: &str| {
        client
            .get(format!("{}{path}", app.1))
            .header("host", "a.example")
    };
    assert_eq!(client.get(&app.1).send().await.unwrap().status(), 421);
    assert_eq!(get("/user/currentUser").send().await.unwrap().status(), 401);
    assert_eq!(get("/public").send().await.unwrap().status(), 502);
    assert_eq!(get("/login/callback").send().await.unwrap().status(), 400);
    assert_eq!(
        client
            .post(format!("{}/logout", app.1))
            .header("host", "a.example")
            .header("origin", "https://a.example")
            .send()
            .await
            .unwrap()
            .status(),
        303
    );
    let mut sessions = vec![];
    for code in ["denied", "expired", "empty", "badprofile", "ok", "second"] {
        let res = get("/user/currentUser?x=1")
            .header("accept", "text/html")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 303);
        let loc = url::Url::parse(res.headers()["location"].to_str().unwrap()).unwrap();
        let state = loc
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let callback = || {
            get(&format!("/login/callback?code={code}&state={state}"))
                .header("cookie", format!("__Host-rs-login={state}"))
        };
        let res = callback().send().await.unwrap();
        assert_eq!(callback().send().await.unwrap().status(), 400);
        if matches!(code, "denied" | "expired" | "empty" | "badprofile") {
            assert_eq!(res.status(), 502);
            continue;
        }
        assert_eq!(res.headers()["location"], "/user/currentUser?x=1");
        let cookie = res.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        sessions.push(cookie);
    }
    client
        .post(format!("{}/logout", app.1))
        .header("host", "a.example")
        .header("origin", "https://a.example")
        .header("cookie", "__Host-rs-session=unknown")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let authed = |path: &str| get(path).header("cookie", &sessions[0]);
    for (path, status) in [
        ("/user/currentUser", 200),
        ("/user/attributes", 200),
        ("/user/other", 404),
        ("/admin", 403),
        ("/badheader", 502),
        ("/badproxy", 502),
        ("/other", 502),
        ("/unsupported", 502),
        ("/logout", 403),
    ] {
        let res = authed(path).send().await.unwrap();
        assert_eq!(res.status(), status, "{path}");
        assert_eq!(res.headers()["cache-control"], "no-store");
    }
    for (path, expected) in [
        ("/backend", "new"),
        ("/backend", "sid=ok"),
        ("/exchange", "Bearer exchanged"),
        ("/sap", "proxied"),
        ("/plain", "proxied"),
        ("/none", "ok"),
    ] {
        let res = authed(path).send().await.unwrap();
        assert!(!res.headers().contains_key("set-cookie"));
        assert_eq!(res.text().await.unwrap(), expected, "{path}");
    }
    assert_eq!(
        get("/backend")
            .header("cookie", &sessions[1])
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "new"
    );
    let fetch = authed("/backend")
        .header("x-csrf-token", "fetch")
        .send()
        .await
        .unwrap();
    let csrf = fetch.headers()["x-csrf-token"].clone();
    let cookie = fetch.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    for (session, status) in [(&sessions[0], 200), (&sessions[1], 403)] {
        let res = client
            .post(format!("{}/backend", app.1))
            .header("host", "a.example")
            .header("cookie", format!("{session}; {cookie}"))
            .header("x-csrf-token", csrf.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), status);
    }
    let res = client
        .post(format!("{}/logout", app.1))
        .header("host", "a.example")
        .header("origin", "https://a.example")
        .header("cookie", &sessions[0])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()["location"], "https://id.example/logout");
    assert_eq!(authed("/backend").send().await.unwrap().status(), 401);
}

#[test]
fn invalid_environment() {
    let base = json!({"name":"srv-api","url":"http://127.0.0.1"});
    for (key,value) in [
 ("RS_IDENTITY","{".to_owned()),
 ("destinations","[]".to_owned()),
 ("VCAP_SERVICES",json!({"repo":[{"label":"html5-apps-repo","credentials":{"uri":"https://repo.example"}}]}).to_string()),
 ]{
 let mut cmd=Command::new(env!("CARGO_BIN_EXE_rs-approuter"));
 cmd.env_clear().env("XS_APP_CONFIG","examples/bookshop.json").env("destinations",json!([base]).to_string()).env(key,value);
 if let Ok(profile)=std::env::var("LLVM_PROFILE_FILE"){cmd.env("LLVM_PROFILE_FILE",profile);}
 assert!(!cmd.output().unwrap().status.success());
 }
    let output = Command::new(env!("CARGO_BIN_EXE_rs-approuter"))
        .env_remove("destinations")
        .env_remove("SRV_API_URL")
        .env("XS_APP_CONFIG", "examples/public.json")
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[tokio::test]
async fn service_failures() {
    let base=serve(Router::new().fallback(|req:Request<Body>|async move{
 if req.uri().path()=="/oauth/token"{
 if req.headers()["authorization"]=="Basic YTpi"{return StatusCode::UNAUTHORIZED.into_response()}
 return Json(json!({"access_token":"ok"})).into_response()
 }
 Json(json!({"destinationConfiguration":{"URL":"http://internal.example","Authentication":"NoAuthentication","ProxyType":"OnPremise"}})).into_response()
 })).await;
    let config = json!({"authenticationMethod":"none","routes":[{"source":"/html","service":"html5-apps-repo-rt"},{"source":"/remote","destination":"remote"}]});
    for id in ["a", "other"] {
        let vcap = json!({"repo":[{"label":"html5-apps-repo","credentials":{"uri":base,"uaa":{"url":base,"clientid":"a","clientsecret":"b"}}}],"destination":[{"credentials":{"uri":base,"url":base,"clientid":id,"clientsecret":"b"}}],"connectivity":[{"credentials":{"url":base,"clientid":"id","clientsecret":"b","onpremise_proxy_host":"127.0.0.1","onpremise_proxy_http_port":"invalid"}}]});
        let app = start(
            &format!("fail-{id}"),
            config.clone(),
            vec![("VCAP_SERVICES", vcap.to_string())],
        );
        for path in ["/html", "/remote"] {
            assert_eq!(
                reqwest::get(format!("{}{path}", app.1))
                    .await
                    .unwrap()
                    .status(),
                502
            );
        }
    }
}
#[test]
fn invalid_tenant() {
    let dir = std::env::temp_dir().join(format!("invalid-tenant-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("app.json"), "{}").unwrap();
    fs::write(
        dir.join("tenants.json"),
        r#"{"a.example":{"config":"app.json","destinations":[]}}"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rs-approuter"))
        .env("RS_TENANTS", dir.join("tenants.json"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    fs::remove_dir_all(dir).unwrap();
}
#[tokio::test]
async fn tenant_repo() {
    let base = serve(Router::new().fallback(|req: Request<Body>| async move {
        if req.uri().path() == "/oauth/token" {
            return Json(json!({"access_token":"tenant"})).into_response();
        }
        assert_eq!(req.headers()["authorization"], "Bearer tenant");
        "tenant file".into_response()
    }))
    .await;
    let services = json!({"repo":[{"label":"html5-apps-repo","credentials":{"uri":base,"uaa":{"url":base,"clientid":"a","clientsecret":"b"}}}]});
    let app = start(
        "tenant-repo",
        json!({"authenticationMethod":"none","routes":[{"source":".","service":"html5-apps-repo-rt"}]}),
        vec![(
            "RS_TENANTS",
            json!({"a.example":{"config":"xs-app.json","destinations":[],"services":services}})
                .to_string(),
        )],
    );
    assert_eq!(
        Client::new()
            .get(&app.1)
            .header("host", "a.example")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "tenant file"
    );
}

#[tokio::test]
async fn admission_and_streams() {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let base = serve(Router::new().fallback(move |req: Request<Body>| {
        let gate = gate.clone();
        async move {
            if req.uri().path() == "/slow" {
                let (mut writer, reader) = tokio::io::duplex(128);
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    writer.write_all(b"first").await.unwrap();
                    gate.notified().await;
                    writer.write_all(b"second").await.unwrap();
                });
                return Body::from_stream(tokio_util::io::ReaderStream::new(reader))
                    .into_response();
            }
            if req.uri().path() == "/error" {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            if req.uri().path() == "/post" {
                return req.into_body().into_response();
            }
            req.headers()["traceparent"]
                .to_str()
                .unwrap()
                .to_string()
                .into_response()
        }
    }))
    .await;
    let config = json!({"authenticationMethod":"none","routes":[{"source":".","destination":"srv-api","csrfProtection":false}]});
    let key = "test-only-".repeat(4);
    let app = start(
        "admit",
        config.clone(),
        vec![
            ("SRV_API_URL", base.clone()),
            ("RS_METRICS_TOKEN", key.clone()),
            ("RS_MAX_INFLIGHT", "1".into()),
            ("RS_ACCESS_LOG", "true".into()),
        ],
    );
    let client = Client::new();
    let get = |p: &str| client.get(format!("{}{p}", app.1));
    let mut res = get("/slow").send().await.unwrap();
    assert_eq!(res.chunk().await.unwrap().unwrap(), "first");
    assert_eq!(get("/").send().await.unwrap().status(), 503);
    assert_eq!(get("/-/health").send().await.unwrap().status(), 200);
    assert_eq!(get("/-/metrics").send().await.unwrap().status(), 401);
    let metrics = get("/-/metrics")
        .bearer_auth(key)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics.contains("rs_active 1") && metrics.contains("rs_rejected_total 1"));
    release.notify_one();
    assert_eq!(res.text().await.unwrap(), "second");
    let trace = "00-11111111111111111111111111111111-2222222222222222-01";
    let res = get("/").header("traceparent", trace).send().await.unwrap();
    let received = res.headers()["traceparent"].clone();
    assert!(received.to_str().unwrap().starts_with(&trace[..36]));
    assert_ne!(received, trace);
    assert_eq!(res.text().await.unwrap(), received);
    assert_eq!(get("/error").send().await.unwrap().status(), 502);
    let data = futures_util::stream::iter([Ok::<_, std::io::Error>("abc"), Ok("def")]);
    assert_eq!(
        client
            .post(format!("{}/post", app.1))
            .body(reqwest::Body::wrap_stream(data))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "abcdef"
    );
    let limited = start(
        "limited",
        config,
        vec![("SRV_API_URL", base), ("RS_RATE_PER_SECOND", "1".into())],
    );
    let url = limited.1.clone();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
    assert_eq!(client.get(&url).send().await.unwrap().status(), 429);
    assert_eq!(
        client
            .get(format!("{url}/-/metrics"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
    assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
    Command::new("kill")
        .args(["-TERM", &limited.0.id().to_string()])
        .status()
        .unwrap();
}
#[test]
fn short_metrics_secrets_fail_startup() {
    let result = Command::new(env!("CARGO_BIN_EXE_rs-approuter"))
        .env("XS_APP_CONFIG", "examples/public.json")
        .env(
            "destinations",
            r#"[{"name":"catalog","url":"https://example.org"}]"#,
        )
        .env("RS_METRICS_TOKEN", "bad")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&result.stderr).contains("Metrics token too short"));
}

#[tokio::test]
async fn caches_only_public_targets_and_service_credentials() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let grants = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let g = grants.clone();
    let c = calls.clone();
    let base=serve(Router::new().fallback(move |req:Request<Body>|{
 let grants=g.clone();let calls=c.clone();
 async move{
 if req.uri().path()=="/oauth/token"{
 grants.fetch_add(1,Ordering::Relaxed);
 return Json(json!({"access_token":"binding","expires_in":120})).into_response()
 }
 if req.uri().path().starts_with("/destination-configuration/"){
 calls.fetch_add(1,Ordering::Relaxed);
 return Json(json!({"destinationConfiguration":{"URL":format!("http://{}",req.headers()["host"].to_str().unwrap()),"Authentication":"NoAuthentication","ProxyType":"Internet"}})).into_response()
 }
 "ok".into_response()
 }
 })).await;
    let services = json!({"destination":[{"credentials":{"uri":base,"url":base,"clientid":"a","clientsecret":"b"}}]});
    let app = start(
        "cache",
        json!({"authenticationMethod":"none","routes":[{"source":"^/one","destination":"one"},{"source":"^/two","destination":"two"}]}),
        vec![("VCAP_SERVICES", services.to_string())],
    );
    for endpoint in ["one", "two", "one", "two"] {
        assert_eq!(
            reqwest::get(format!("{}/{endpoint}", app.1))
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ok"
        );
    }
    assert_eq!(grants.load(Ordering::Relaxed), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

fn signed(issuer: &str) -> Value {
    let output = Command::new("node")
        .args(["tests/tokens.mjs", issuer])
        .output()
        .unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn bound_identity_lifecycle() {
    for kind in ["xsuaa", "ias"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let issuer = if kind == "ias" {
            base.clone()
        } else {
            format!("{base}/oauth/token")
        };
        let signed = signed(&issuer);
        let keys = signed["jwks"].clone();
        let refresh = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = refresh.clone();
        let handler = move |req: Request<Body>| {
            let keys = keys.clone();
            let calls = calls.clone();
            async move {
                match req.uri().path() {
                    "/oauth/token" | "/oauth2/token" => {
                        let form = String::from_utf8(
                            axum::body::to_bytes(req.into_body(), 1024)
                                .await
                                .unwrap()
                                .to_vec(),
                        )
                        .unwrap();
                        if form.contains("grant_type=refresh_token") {
                            if form.contains("refresh_token=denied") {
                                return StatusCode::UNAUTHORIZED.into_response();
                            }
                            if form.contains("refresh_token=empty") {
                                return Json(json!({"access_token":"","expires_in":0}))
                                    .into_response();
                            }
                            if form.contains("refresh_token=retain") {
                                return Json(json!({"access_token":"updated","expires_in":200}))
                                    .into_response();
                            }
                            assert!(form.contains("refresh_token=first"));
                            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Json(json!({"access_token":"updated","refresh_token":"rotated","scope":"demo.Read","expires_in":600})).into_response()
                        } else {
                            let key = if form.contains("code=empty") {
                                "empty"
                            } else if form.contains("code=denied") {
                                "denied"
                            } else if form.contains("code=retain") {
                                "retain"
                            } else {
                                "first"
                            };
                            Json(json!({"access_token":"original","refresh_token":key,"expires_in":10,"scope":"demo.Read"})).into_response()
                        }
                    }
                    "/oauth2/userinfo" | "/userinfo" => Json(json!({"sub":"sam"})).into_response(),
                    "/oauth2/revoke" => StatusCode::OK.into_response(),
                    "/token_keys" | "/oauth2/certs" => Json(keys).into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        };
        tokio::spawn(async move {
            axum::serve(listener, Router::new().fallback(handler))
                .await
                .unwrap()
        });
        let label = if kind == "ias" { "identity" } else { "xsuaa" };
        let services = json!({(label):[{"credentials":{"url":base,"clientid":"client","clientsecret":"secret","xsappname":"demo"}}]});
        let app = start(
            kind,
            json!({"routes":[{"source":".","target":"/currentUser","authenticationType":kind,"service":"sap-approuter-userapi","scope":"$XSAPPNAME.Read"}]}),
            vec![
                ("RS_PROVIDER", kind.into()),
                ("RS_ORIGIN", "https://app.example".into()),
                ("VCAP_SERVICES", services.to_string()),
            ],
        );
        let client = Client::builder().redirect(Policy::none()).build().unwrap();
        let get = |p: &str| {
            client
                .get(format!("{}{p}", app.1))
                .header("host", "app.example")
        };
        for (name, status) in [
            ("bearer", 200),
            ("limited", 403),
            ("wrong", 401),
            ("future", 401),
            ("badkey", 401),
            ("other", 401),
            ("logout", 401),
        ] {
            assert_eq!(
                get("/user")
                    .bearer_auth(signed[name].as_str().unwrap())
                    .send()
                    .await
                    .unwrap()
                    .status(),
                status,
                "{kind} {name}"
            );
        }
        let post = |path: &str| {
            client
                .post(format!("{}{path}", app.1))
                .header("host", "app.example")
        };
        for code in ["empty", "denied", "retain", "logout", "back"] {
            let login = get("/user")
                .header("accept", "text/html")
                .send()
                .await
                .unwrap();
            let loc = url::Url::parse(login.headers()["location"].to_str().unwrap()).unwrap();
            let state = loc
                .query_pairs()
                .find(|(k, _)| k == "state")
                .unwrap()
                .1
                .into_owned();
            let login = get(&format!("/login/callback?code={code}&state={state}"))
                .header("cookie", format!("__Host-rs-login={state}"))
                .send()
                .await
                .unwrap();
            let session = login.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            let check = || get("/user").header("cookie", session).send();
            if matches!(code, "empty" | "denied") {
                assert_eq!(check().await.unwrap().status(), 502);
                continue;
            }
            let (a, b) = tokio::join!(check(), check());
            assert_eq!(a.unwrap().status(), 200);
            assert_eq!(b.unwrap().status(), 200);
            if code == "back" {
                for (name, status) in [
                    ("limited", 400),
                    ("different", 200),
                    ("logout", 200),
                    ("logout", 400),
                ] {
                    let res = post("/logout/backchannel")
                        .form(&[("logout_token", signed[name].as_str().unwrap())])
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(res.status(), status)
                }
            } else {
                assert_eq!(
                    post("/logout")
                        .header("origin", "https://app.example")
                        .header("cookie", session)
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    303
                );
            }
            assert_eq!(check().await.unwrap().status(), 401);
        }
        assert_eq!(refresh.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
#[tokio::test]
async fn subscriptions_are_authenticated_isolated_and_durable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let tokens = signed(&format!("{base}/oauth/token"));
    let keys = tokens["jwks"].clone();
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler = move || {
        let keys = keys.clone();
        let counter = counter.clone();
        async move {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Json(keys).into_response()
        }
    };
    tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(handler))
            .await
            .unwrap()
    });
    let service = json!({"xsuaa":[{"credentials":{"url":base,"clientid":"client","clientsecret":"secret","xsappname":"demo"}}]});
    let spec = json!({"authenticationMethod":"none","routes":[{"source":".","redirect":"/home"}]});
    let directory = std::env::temp_dir().join(format!("rs-subscriptions-{}", std::process::id()));
    let mut tenant = provider("https://sub.example");
    tenant["kind"] = json!("xsuaa");
    let config = json!({"directory":directory,"tenants":{"public.example":{"subscription_id":"def","config":"xs-app.json","destinations":[]},"sub.example":{"subscription_id":"abc","config":"xs-app.json","identity":tenant,"destinations":[]}}});
    let launch = || {
        start(
            "sub",
            spec.clone(),
            vec![
                ("RS_SUBSCRIPTIONS", config.to_string()),
                ("RS_ORIGIN", "https://app.example".into()),
                ("VCAP_SERVICES", service.to_string()),
            ],
        )
    };
    let client = Client::builder().redirect(Policy::none()).build().unwrap();
    let app = launch();
    let base = &app.1;
    let call = |method: &str, path: &str, name: &str| {
        client
            .request(
                method.parse().unwrap(),
                format!("{base}/callback/v1.0/{path}"),
            )
            .header("host", "app.example")
            .bearer_auth(tokens[name].as_str().unwrap())
            .send()
    };
    let visit = |base: &str, host: &str| client.get(base).header("host", host).send();
    assert_eq!(visit(base, "app.example").await.unwrap().status(), 307);
    assert_eq!(visit(base, "sub.example").await.unwrap().status(), 421);
    for (method, path, name, status) in [
        ("GET", "dependencies", "callback", 401),
        ("GET", "dependencies", "limited", 403),
        ("GET", "dependencies", "callback", 200),
        ("PUT", "tenants/def", "callback", 200),
        ("PUT", "tenants/missing", "callback", 404),
        ("GET", "tenants/abc", "callback", 405),
        ("PUT", "tenants/abc", "callback", 200),
        ("PUT", "tenants/abc", "callback", 200),
    ] {
        assert_eq!(call(method, path, name).await.unwrap().status(), status)
    }
    for _ in 0..2 {
        assert_eq!(visit(base, "sub.example").await.unwrap().status(), 307);
    }
    assert_eq!(visit(base, "public.example").await.unwrap().status(), 307);
    drop(app);
    let app = launch();
    assert_eq!(visit(&app.1, "sub.example").await.unwrap().status(), 307);
    for _ in 0..2 {
        assert_eq!(
            client
                .delete(format!("{}/callback/v1.0/tenants/abc", app.1))
                .header("host", "app.example")
                .bearer_auth(tokens["callback"].as_str().unwrap())
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    assert_eq!(visit(&app.1, "sub.example").await.unwrap().status(), 421);
    fs::create_dir(directory.join("abc")).unwrap();
    assert_eq!(visit(&app.1, "sub.example").await.unwrap().status(), 503);
    fs::remove_dir_all(directory).unwrap();
}
#[test]
fn rejects_broken_binding() {
    let r = Command::new(env!("CARGO_BIN_EXE_rs-approuter"))
        .env("XS_APP_CONFIG", "examples/public.json")
        .env("RS_PROVIDER", "ias")
        .env("VCAP_SERVICES", "{}")
        .env("RS_ORIGIN", "https://test.example")
        .output()
        .unwrap();
    assert!(!r.status.success());
}
#[test]
fn invalid_subscription_descriptors() {
    let dir = std::env::temp_dir().join(format!("rs-bad-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let tenant = json!({"config":"examples/public.json","destinations":[],"subscription_id":"abc"});
    let static_path = dir.join("tenants.json");
    fs::write(&static_path, json!({"tenant.example":tenant}).to_string()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_rs-approuter"))
        .env("RS_TENANTS", &static_path)
        .output()
        .unwrap();
    assert!(!result.status.success());
    for (host, id, bound) in [
        ("app.example", "abc", true),
        ("test.example", "..", true),
        ("test.example", "abc", false),
    ] {
        let mut entry = tenant.clone();
        entry["subscription_id"] = json!(id);
        let settings = json!({"directory":dir,"tenants":{(host):entry}});
        let services = if bound {
            json!({"xsuaa":[{"credentials":{"url":"https://id.example","clientid":"a","clientsecret":"b","xsappname":"app"}}]})
        } else {
            json!({})
        };
        let result = Command::new(env!("CARGO_BIN_EXE_rs-approuter"))
            .env("XS_APP_CONFIG", "examples/public.json")
            .env(
                "destinations",
                r#"[{"name":"catalog","url":"https://example.org"}]"#,
            )
            .env("RS_ORIGIN", "https://app.example")
            .env("VCAP_SERVICES", services.to_string())
            .env("RS_SUBSCRIPTIONS", settings.to_string())
            .output()
            .unwrap();
        assert!(!result.status.success());
    }
    fs::remove_dir_all(dir).unwrap();
}
