//! The daemon password, as Paseo 0.19.1 takes it: opt-in, then asked for in
//! the hello (the password or the local credential) or the upgrade (a bearer
//! token), refused with `hello.rejected` and 4401; and the origins an
//! upgrade may come from.

use std::time::Duration;

use burrow_daemon::auth::Password;
use burrow_daemon::client::{Client, Credential};
use burrow_daemon::{Config, Daemon, Running, seed, start};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Response};
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// An upgrade's outcome: the socket and the response, or why not.
type Upgrade = Result<(Ws, Response<Option<Vec<u8>>>), Error>;

const WAIT: Duration = Duration::from_secs(5);

async fn daemon(password: Option<&str>) -> Running {
    let mut config = Config::ephemeral();
    config.password = password.and_then(Password::new);
    let daemon = Daemon::new(config);
    seed::demo(&daemon);
    start(daemon).await.expect("start")
}

/// The upgrade to `running`, with these headers added.
async fn upgrade(running: &Running, headers: &[(&'static str, &str)]) -> Upgrade {
    let mut request = running.url().into_client_request().expect("request");
    for (name, value) in headers {
        (request.headers_mut()).insert(*name, HeaderValue::from_str(value).expect("header"));
    }
    connect_async(request).await
}

async fn connect(running: &Running, headers: &[(&'static str, &str)]) -> Ws {
    upgrade(running, headers).await.expect("upgraded").0
}

fn hello(auth: Option<Value>, rejection_frame: bool) -> Value {
    let mut hello = json!({
        "type": "hello", "clientId": "cid_password_test", "clientType": "cli",
        "protocolVersion": 1, "appVersion": "password-test",
        "capabilities": {"hello_rejection": rejection_frame},
    });
    if let Some(auth) = auth {
        hello["auth"] = auth;
    }
    hello
}

async fn send(ws: &mut Ws, frame: Value) {
    ws.send(Message::text(frame.to_string()))
        .await
        .expect("send");
}

/// What the daemon sends until it closes, and its close code and reason;
/// or `None` for the close when it answers the hello instead.
async fn answer(ws: &mut Ws) -> (Vec<Value>, Option<(u16, String)>) {
    let mut frames = Vec::new();
    loop {
        match timeout(WAIT, ws.next()).await.expect("an answer in time") {
            Some(Ok(Message::Text(text))) => {
                let frame: Value = serde_json::from_str(text.as_str()).expect("json");
                let info = frame["message"]["payload"]["status"] == "server_info";
                frames.push(frame);
                if info {
                    return (frames, None);
                }
            }
            Some(Ok(Message::Close(Some(close)))) => {
                return (frames, Some((close.code.into(), close.reason.to_string())));
            }
            Some(Ok(Message::Close(None))) | None | Some(Err(_)) => panic!("no close frame"),
            Some(Ok(_)) => {}
        }
    }
}

fn admitted(answer: &(Vec<Value>, Option<(u16, String)>)) -> bool {
    answer.1.is_none()
}

fn rejected(reason: &str) -> Value {
    json!({"type": "hello.rejected", "reason": reason, "accepts": ["password"]})
}

#[tokio::test]
async fn without_a_password_every_hello_is_let_in() {
    let running = daemon(None).await;
    for auth in [
        None,
        Some(json!({"kind": "password", "password": "anything"})),
        Some(json!({"kind": "localCredential", "token": "stale"})),
    ] {
        let mut ws = connect(&running, &[]).await;
        send(&mut ws, hello(auth.clone(), true)).await;
        assert!(admitted(&answer(&mut ws).await), "{auth:?}");
    }
    running.shutdown().await;
}

#[tokio::test]
async fn with_a_password_a_hello_without_it_is_refused() {
    let running = daemon(Some("hunter2")).await;
    // A client that reads the rejection gets it, then the close.
    let mut ws = connect(&running, &[]).await;
    send(&mut ws, hello(None, true)).await;
    let (frames, close) = answer(&mut ws).await;
    assert_eq!(frames, vec![rejected("password_required")]);
    assert_eq!(close, Some((4401, "Password required".into())));
    // One that does not, the close only.
    let mut ws = connect(&running, &[]).await;
    send(&mut ws, hello(None, false)).await;
    let (frames, close) = answer(&mut ws).await;
    assert!(frames.is_empty(), "{frames:?}");
    assert_eq!(close, Some((4401, "Password required".into())));
    running.shutdown().await;
}

#[tokio::test]
async fn the_hello_gives_the_password_or_this_runs_local_credential() {
    let running = daemon(Some("hunter2")).await;
    let local = running.daemon.local_credential.clone();
    let cases = [
        (json!({"kind": "password", "password": "hunter2"}), None),
        (
            json!({"kind": "password", "password": "hunter3"}),
            Some("incorrect_password"),
        ),
        (json!({"kind": "localCredential", "token": local}), None),
        (
            json!({"kind": "localCredential", "token": burrow_daemon::auth::new_credential()}),
            Some("incorrect_password"),
        ),
    ];
    for (auth, refusal) in cases {
        let mut ws = connect(&running, &[]).await;
        // A hello with auth gets the rejection frame whatever it says it reads.
        send(&mut ws, hello(Some(auth.clone()), false)).await;
        let got = answer(&mut ws).await;
        match refusal {
            None => assert!(admitted(&got), "{auth}: {got:?}"),
            Some(reason) => {
                assert_eq!(got.0, vec![rejected(reason)], "{auth}");
                assert_eq!(got.1, Some((4401, "Incorrect password".into())), "{auth}");
            }
        }
    }
    running.shutdown().await;
}

#[tokio::test]
async fn a_hello_whose_auth_is_not_paseos_shape_is_invalid() {
    let running = daemon(None).await;
    for bad in [json!("hunter2"), Value::Null] {
        let mut ws = connect(&running, &[]).await;
        send(&mut ws, hello(Some(bad.clone()), true)).await;
        let (frames, close) = answer(&mut ws).await;
        assert!(frames.is_empty(), "{bad}: {frames:?}");
        assert_eq!(close, Some((4002, "Invalid hello".into())), "{bad}");
    }
    running.shutdown().await;
}

#[tokio::test]
async fn a_bearer_token_on_the_upgrade_stands_for_the_hellos_password() {
    let running = daemon(Some("hunter2")).await;
    let mut ws = connect(&running, &[("authorization", "Bearer hunter2")]).await;
    send(&mut ws, hello(None, true)).await;
    assert!(admitted(&answer(&mut ws).await));

    // Paseo's subprotocol form, answered with that protocol.
    let (mut ws, response) = upgrade(
        &running,
        &[("sec-websocket-protocol", "paseo.bearer.hunter2")],
    )
    .await
    .expect("upgraded");
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "paseo.bearer.hunter2"
    );
    send(&mut ws, hello(None, true)).await;
    assert!(admitted(&answer(&mut ws).await));

    // A wrong one is closed before any hello.
    let mut ws = connect(&running, &[("authorization", "Bearer hunter3")]).await;
    let (frames, close) = answer(&mut ws).await;
    assert!(frames.is_empty(), "{frames:?}");
    assert_eq!(close, Some((4401, "Incorrect password".into())));
    running.shutdown().await;
}

#[tokio::test]
async fn without_a_password_the_first_subprotocol_offered_is_answered() {
    let running = daemon(None).await;
    let (mut ws, response) = upgrade(
        &running,
        &[("sec-websocket-protocol", "paseo.bearer.whatever, other")],
    )
    .await
    .expect("upgraded");
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "paseo.bearer.whatever"
    );
    send(&mut ws, hello(None, true)).await;
    assert!(admitted(&answer(&mut ws).await));
    running.shutdown().await;
}

fn status_of(result: Upgrade) -> u16 {
    match result {
        Ok(_) => 101,
        Err(Error::Http(response)) => response.status().as_u16(),
        Err(err) => panic!("{err}"),
    }
}

#[tokio::test]
async fn origins_are_paseos() {
    let running = daemon(None).await;
    let port = running.local_addr.port();
    let local = format!("http://localhost:{port}");
    let own = format!("http://{}", running.local_addr);
    let ok = [
        "paseo://app",
        "https://app.paseo.sh",
        local.as_str(),
        own.as_str(),
    ];
    for origin in ok {
        let got = status_of(upgrade(&running, &[("origin", origin)]).await);
        assert_eq!(got, 101, "{origin}");
    }
    for origin in [
        "*",
        "https://elsewhere.example",
        "http://localhost:1",
        "paseo://elsewhere",
    ] {
        let got = status_of(upgrade(&running, &[("origin", origin)]).await);
        assert_eq!(got, 403, "{origin}");
    }
    running.shutdown().await;

    // `*` among the allowed origins allows any non-`*` origin, as Paseo's
    // `daemon.cors.allowedOrigins: ["*"]`, while literal `Origin: *` stays refused.
    let mut config = Config::ephemeral();
    config.allowed_origins = vec!["*".into()];
    let running = start(Daemon::new(config)).await.expect("start");
    let got = status_of(upgrade(&running, &[("origin", "https://elsewhere.example")]).await);
    assert_eq!(got, 101);
    let got = status_of(upgrade(&running, &[("origin", "*")]).await);
    assert_eq!(got, 403);
    running.shutdown().await;

    // An explicit allow list replaces the default `https://app.paseo.sh`.
    let mut config = Config::ephemeral();
    config.allowed_origins = vec!["https://only-here.example".into()];
    let running = start(Daemon::new(config)).await.expect("start");
    assert_eq!(
        status_of(upgrade(&running, &[("origin", "https://only-here.example")]).await),
        101
    );
    assert_eq!(
        status_of(upgrade(&running, &[("origin", "https://app.paseo.sh")]).await),
        403
    );
    assert_eq!(
        status_of(upgrade(&running, &[("origin", "paseo://app")]).await),
        101
    );
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crusteos_client_gives_the_password_and_is_told_when_it_is_wrong() {
    use paseo_client::{ConnState, Event};
    let running = daemon(Some("hunter2")).await;
    let state = |password: Option<&str>| {
        let mut config = paseo_client::Config::new(
            running.local_addr.to_string(),
            paseo_client::generate_client_id(),
        );
        config.password = password.map(str::to_string);
        let client = paseo_client::Client::connect(config);
        async move {
            let events = client.events();
            timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await.expect("event stream") {
                        Event::State(ConnState::Connected(_)) => return Ok(()),
                        Event::State(ConnState::Disconnected { reason, auth }) => {
                            return Err((reason, auth));
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("an outcome in time")
        }
    };
    assert_eq!(state(Some("hunter2")).await, Ok(()));
    assert_eq!(
        state(Some("hunter3")).await,
        Err(("The daemon refused this host's password".into(), true))
    );
    assert_eq!(
        state(None).await,
        Err((
            "The daemon wants a password; this host has none saved".into(),
            true
        ))
    );
    running.shutdown().await;
}

#[tokio::test]
async fn burrows_own_client_gives_a_credential() {
    let running = daemon(Some("hunter2")).await;
    let endpoint = running.local_addr.to_string();
    let local = Credential::Local(running.daemon.local_credential.clone());
    for credential in [Credential::Password("hunter2".into()), local] {
        let client = Client::connect_with(&endpoint, Some(&credential))
            .await
            .expect("admitted");
        client.close().await;
    }
    let refused = |result: Result<Client, String>| result.err().expect("refused");
    let wrong = Credential::Password("hunter3".into());
    let said = refused(Client::connect_with(&endpoint, Some(&wrong)).await);
    assert!(said.contains("rejected the password"), "{said}");
    let said = refused(Client::connect(&endpoint).await);
    assert!(said.contains("requires a password"), "{said}");
    running.shutdown().await;
}
