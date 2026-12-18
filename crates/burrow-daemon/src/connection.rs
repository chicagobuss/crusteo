//! One client socket: hello, dispatch, subscriptions, lease, backpressure.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use burrow_protocol::codes::{OUTBOUND_HIGH_WATER_BYTES, close};
use burrow_protocol::envelope::{
    Inbound, InboundError, RejectReason, hello_rejected, parse_inbound, pong, status_error,
};
use burrow_protocol::hello::{Hello, capability};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, sleep_until, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tracing::{debug, info, warn};

use crate::agent_requests::ClientShape;
use crate::daemon::Daemon;
use crate::handlers;
use crate::server::HeaderAuth;
use crate::subscriptions::Subscriptions;

type Socket = WebSocketStream<TcpStream>;

enum Out {
    Text(String),
    Binary(Vec<u8>),
    Close(u16, &'static str),
}

/// Another way onto a connection's outbound queue, in order with its
/// replies: for terminal streams, which send their own frames, binary ones
/// too, from their tasks. Bytes count toward the queue as the session's own
/// do, and [`Frames::queued`] says how many wait, so a stream can fall
/// back to a snapshot rather than overflow the socket.
#[derive(Clone)]
pub struct Frames {
    tx: mpsc::UnboundedSender<Out>,
    queued: Arc<AtomicUsize>,
}

impl std::fmt::Debug for Frames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frames")
            .field("queued", &self.queued())
            .finish()
    }
}

impl Frames {
    pub fn text(&self, frame: &Value) {
        let text = frame.to_string();
        self.queued.fetch_add(text.len(), Ordering::AcqRel);
        let _ = self.tx.send(Out::Text(text));
    }

    pub fn binary(&self, bytes: Vec<u8>) {
        self.queued.fetch_add(bytes.len(), Ordering::AcqRel);
        let _ = self.tx.send(Out::Binary(bytes));
    }

    /// Bytes queued and not yet written.
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::Acquire)
    }

    /// Whether the socket is gone.
    pub fn closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// The socket's outbound queue. Bytes count from enqueue until the frame is
/// written, which stands in for Node's `bufferedAmount`.
struct Outbox {
    tx: mpsc::UnboundedSender<Out>,
    queued: Arc<AtomicUsize>,
    overflowed: bool,
    /// The client knows the workspace status `waiting`.
    waiting_status: bool,
}

/// `frame` for a client that does not know the workspace status `waiting`,
/// when it has one: Paseo's clients before 0.21 drop a workspace with a
/// status they do not know, and showed this state as `running`
/// (`workspace-waiting-status-compat.ts`).
fn waiting_as_running(frame: &Value) -> Option<Value> {
    let message = &frame["message"];
    let kind = message["type"].as_str()?;
    if !kind.contains("workspace") && kind != "open_project_response" {
        return None;
    }
    let waits = |workspace: &Value| workspace["status"] == "waiting";
    let payload = &message["payload"];
    let entries = payload["entries"].as_array().map_or(&[][..], Vec::as_slice);
    if !waits(&payload["workspace"]) && !entries.iter().any(waits) {
        return None;
    }
    let mut frame = frame.clone();
    let payload = &mut frame["message"]["payload"];
    if waits(&payload["workspace"]) {
        payload["workspace"]["status"] = "running".into();
    }
    if let Some(entries) = payload["entries"].as_array_mut() {
        for workspace in entries.iter_mut().filter(|w| waits(w)) {
            workspace["status"] = "running".into();
        }
    }
    Some(frame)
}

impl Outbox {
    fn send(&mut self, frame: &Value) {
        let older = (!self.waiting_status)
            .then(|| waiting_as_running(frame))
            .flatten();
        let text = older.as_ref().unwrap_or(frame).to_string();
        let len = text.len();
        if self.queued.load(Ordering::Acquire) + len > OUTBOUND_HIGH_WATER_BYTES {
            self.overflowed = true;
            return;
        }
        self.queued.fetch_add(len, Ordering::AcqRel);
        let _ = self.tx.send(Out::Text(text));
    }
}

fn spawn_writer(
    mut sink: SplitSink<Socket, Message>,
    mut rx: mpsc::UnboundedReceiver<Out>,
    queued: Arc<AtomicUsize>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            match out {
                Out::Text(text) => {
                    let len = text.len();
                    let sent = sink.send(Message::text(text)).await;
                    queued.fetch_sub(len, Ordering::AcqRel);
                    if sent.is_err() {
                        return;
                    }
                }
                Out::Binary(bytes) => {
                    let len = bytes.len();
                    let sent = sink.send(Message::binary(bytes)).await;
                    queued.fetch_sub(len, Ordering::AcqRel);
                    if sent.is_err() {
                        return;
                    }
                }
                Out::Close(code, reason) => {
                    let frame = CloseFrame {
                        code: code.into(),
                        reason: reason.into(),
                    };
                    let _ = sink.send(Message::Close(Some(frame))).await;
                    let _ = sink.close().await;
                    return;
                }
            }
        }
    })
}

/// How a connection ends.
enum End {
    /// Send a close frame with this code and reason.
    Close((u16, &'static str)),
    /// Drop the TCP connection without a close frame; the client sees 1006.
    Terminate(&'static str),
    /// The client closed or the transport failed.
    Gone,
}

pub async fn run(
    daemon: Arc<Daemon>,
    socket: Socket,
    peer: SocketAddr,
    shutdown: watch::Receiver<bool>,
    header: HeaderAuth,
) {
    let (sink, mut stream) = socket.split();
    let queued = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::unbounded_channel();
    let writer = spawn_writer(sink, rx, queued.clone());
    let mut out = Outbox {
        tx,
        queued,
        overflowed: false,
        waiting_status: false,
    };

    let timing = daemon.config.timing;
    // A wrong bearer token is closed before any hello (Paseo's
    // `attachAuthenticatedSocket`); a right one stands for the hello's
    // password.
    let admission = match header {
        HeaderAuth::Refused => Err(End::Close(close::INCORRECT_PASSWORD)),
        HeaderAuth::Admitted => Ok(Admission::Admitted),
        HeaderAuth::None => Ok(Admission::Ask {
            password: daemon.config.password.as_ref(),
            local: &daemon.local_credential,
        }),
    };
    let hello = match admission {
        Ok(admission) => await_hello(&mut stream, &mut out, timing.hello_timeout, admission).await,
        Err(end) => {
            warn!(%peer, "refused a connection with a wrong password in its headers");
            Err(end)
        }
    };
    let end = match hello {
        Ok(hello) => {
            info!(%peer, client_id = hello.client_id(), "client connected");
            let shape = ClientShape {
                compact_provider_snapshots: hello.has(capability::COMPACT_PROVIDER_SNAPSHOTS),
                chunked_terminal_replay: hello.has(capability::TERMINAL_CHUNKED_REPLAY),
                owned_subscriptions: hello.has(capability::OWNED_SUBSCRIPTIONS),
                active_turn_behaviors: hello.has(capability::AGENT_ACTIVE_TURN_BEHAVIORS),
                provider_switches: hello.has(capability::TIMELINE_PROVIDER_SWITCHES),
                waiting_status: hello.has(capability::WORKSPACE_WAITING_STATUS),
            };
            out.waiting_status = shape.waiting_status;
            session(&daemon, &mut stream, &mut out, shape, shutdown).await
        }
        Err(end) => end,
    };
    match end {
        End::Close((code, reason)) => {
            debug!(%peer, code, reason, "closing");
            let _ = out.tx.send(Out::Close(code, reason));
            drop(out);
            let _ = timeout(std::time::Duration::from_secs(2), writer).await;
        }
        End::Terminate(why) => {
            warn!(%peer, why, "terminating socket");
            writer.abort();
        }
        End::Gone => {
            debug!(%peer, "client gone");
            drop(out);
            let _ = timeout(std::time::Duration::from_secs(2), writer).await;
        }
    }
}

/// How a hello is admitted.
enum Admission<'a> {
    /// The upgrade carried the password.
    Admitted,
    /// By its `auth`: the daemon's password, when it has one, or its local
    /// credential ([`crate::auth::admit`]).
    Ask {
        password: Option<&'a crate::auth::Password>,
        local: &'a str,
    },
}

/// Waits for the first frame, which must be a valid hello, and admits it.
async fn await_hello(
    stream: &mut SplitStream<Socket>,
    out: &mut Outbox,
    hello_timeout: std::time::Duration,
    admission: Admission<'_>,
) -> Result<Hello, End> {
    let deadline = Instant::now() + hello_timeout;
    let hello = loop {
        let frame = tokio::select! {
            frame = stream.next() => frame,
            _ = sleep_until(deadline) => return Err(End::Close(close::HELLO_TIMEOUT)),
        };
        match frame {
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return Err(End::Gone),
            Some(Ok(Message::Text(text))) => match parse_inbound(text.as_str()) {
                Ok(Inbound::Hello(hello)) => break *hello,
                Ok(_) | Err(InboundError::UnknownFrame(_)) => {
                    return Err(End::Close(close::MESSAGE_BEFORE_HELLO));
                }
                Err(_) => return Err(End::Close(close::INVALID_HELLO)),
            },
            Some(Ok(Message::Binary(_))) => return Err(End::Close(close::MESSAGE_BEFORE_HELLO)),
            Some(Ok(_)) => continue, // control frames
        }
    };
    // An `auth` of another shape fails Paseo's hello schema.
    if !crate::auth::auth_well_formed(hello.auth.as_ref()) {
        return Err(End::Close(close::INVALID_HELLO));
    }
    // Paseo's order: protocol version, then auth, then the clientId.
    if hello.protocol_version < 1 {
        if hello.wants_rejection_frame() {
            out.send(&hello_rejected(RejectReason::IncompatibleProtocol));
        }
        return Err(End::Close(close::INCOMPATIBLE_PROTOCOL));
    }
    if let Admission::Ask { password, local } = admission
        && let Err(reason) = crate::auth::admit(password, local, hello.auth.as_ref())
    {
        // `rejectHello`: the frame to a client that reads it, then the close.
        if hello.wants_rejection_frame() {
            out.send(&hello_rejected(reason));
        }
        return Err(End::Close(match reason {
            RejectReason::PasswordRequired => close::PASSWORD_REQUIRED,
            _ => close::INCORRECT_PASSWORD,
        }));
    }
    if hello.client_id().is_empty() {
        return Err(End::Close(close::INVALID_HELLO));
    }
    if hello.has_reserved_client_id() {
        return Err(End::Close(close::INVALID_PLUGIN_CLIENT_ID));
    }
    Ok(hello)
}

/// Forgets a connection's client ([`crate::push::Clients`]), and the Reef
/// routing over it, when dropped.
struct Gone<'a>(&'a Daemon, u64);

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        self.0.clients.gone(self.1);
        self.0.router.gone(self.1);
        self.0.terminals.gone(self.1);
        self.0.diffs.gone(self.1);
    }
}

async fn session(
    daemon: &Arc<Daemon>,
    stream: &mut SplitStream<Socket>,
    out: &mut Outbox,
    shape: ClientShape,
    mut shutdown: watch::Receiver<bool>,
) -> End {
    // Replies to requests that finish later (agent operations).
    let (late, mut late_replies) = mpsc::unbounded_channel();
    // Subscribe to changes before anything reads the store.
    let mut changes = daemon.changes();
    let generation = daemon.read(|store| store.generation.clone());
    let mut subs = Subscriptions::for_client(shape.compact_provider_snapshots);
    subs.provider_switches = shape.provider_switches;
    subs.frames = Some(Frames {
        tx: out.tx.clone(),
        queued: out.queued.clone(),
    });
    // However the session ends, notifications forget this client.
    let _gone = Gone(daemon, subs.connection());
    out.send(&daemon.server_info().frame());

    // Claimed by the first bare ping; renewed by every inbound frame after.
    let mut lease: Option<Instant> = None;
    let timing = daemon.config.timing;
    let mut lease_check = tokio::time::interval(timing.lease_check);
    lease_check.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        if out.overflowed {
            return End::Terminate("outbound buffer over the high-water mark");
        }
        // Biased: store events published before a late reply was queued are
        // forwarded first, so a reply never overtakes the events it caused.
        tokio::select! {
            biased;
            frame = stream.next() => {
                let frame = match frame {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return End::Gone,
                    Some(Ok(frame)) => frame,
                };
                let data_frame = matches!(frame, Message::Text(_) | Message::Binary(_));
                if data_frame && let Some(last) = lease.as_mut() {
                    *last = Instant::now();
                }
                match frame {
                    Message::Text(text) => match parse_inbound(text.as_str()) {
                        Ok(Inbound::Session(message)) => {
                            for frame in handlers::handle(daemon, &mut subs, shape, &late, message) {
                                out.send(&frame);
                            }
                        }
                        Ok(Inbound::Ping) => {
                            lease.get_or_insert_with(Instant::now);
                            out.send(&pong());
                        }
                        Ok(Inbound::Hello(_)) => return End::Close(close::UNEXPECTED_HELLO),
                        Ok(Inbound::RecordingState(_)) => {}
                        Err(err) => out.send(&status_error(&format!("Invalid message: {err}"))),
                    },
                    // Terminal input (0x02) and resize (0x03), on a slot this
                    // socket holds. Anything else is an error.
                    Message::Binary(bytes) if matches!(bytes.first(), Some(0x02 | 0x03)) => {
                        daemon.terminals.binary(subs.connection(), &bytes);
                    }
                    Message::Binary(_) => {
                        out.send(&status_error("Invalid message: unknown binary frame"));
                    }
                    // tungstenite answers protocol pings itself. They do not
                    // renew the lease, as in Paseo.
                    _ => {}
                }
            }
            change = changes.recv() => match change {
                Ok(event) => {
                    for frame in subs.route(&event, &generation) {
                        out.send(&frame);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // The client resynchronizes from its cursors on reconnect.
                    return End::Terminate("fell behind the change feed");
                }
                Err(broadcast::error::RecvError::Closed) => return End::Close(close::SHUTTING_DOWN),
            },
            Some(reply) = late_replies.recv() => out.send(&reply),
            _ = lease_check.tick() => {
                if lease.is_some_and(|last| last.elapsed() > timing.lease) {
                    return End::Terminate("socket lease expired");
                }
            }
            _ = shutdown.changed() => return End::Close(close::SHUTTING_DOWN),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::waiting_as_running;
    use serde_json::json;

    #[test]
    fn a_waiting_workspace_is_running_to_a_client_that_does_not_know_waiting() {
        let frame = |payload| json!({"type": "session", "message": {"type": "fetch_workspaces_response", "payload": payload}});
        let list = waiting_as_running(&frame(json!({"entries": [
            {"id": "w1", "status": "waiting"}, {"id": "w2", "status": "done"}]})))
        .expect("changed");
        let entries = &list["message"]["payload"]["entries"];
        assert_eq!(entries[0]["status"], "running");
        assert_eq!(entries[1]["status"], "done");
        let push = json!({"type": "session", "message": {"type": "workspace_update",
            "payload": {"kind": "upsert", "workspace": {"id": "w1", "status": "waiting"}}}});
        let push = waiting_as_running(&push).expect("changed");
        assert_eq!(push["message"]["payload"]["workspace"]["status"], "running");
        assert!(waiting_as_running(&frame(json!({"entries": [{"status": "done"}]}))).is_none());
        let opened = json!({"type": "session", "message": {"type": "open_project_response",
            "payload": {"workspace": {"id": "w1", "status": "waiting"}, "error": null}}});
        let opened = waiting_as_running(&opened).expect("changed");
        assert_eq!(
            opened["message"]["payload"]["workspace"]["status"],
            "running"
        );
    }
}
