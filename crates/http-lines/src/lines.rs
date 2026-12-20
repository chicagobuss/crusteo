//! A request on this crate's own runtime, for a caller that has none: its
//! answers come back over a channel any executor can wait on, and dropping
//! the [`Lines`] drops the request and closes its connection.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::time::Instant;

use super::{Url, response, send};

/// The most one answer, or one line of a streamed one, may be.
const ANSWER_MAX: usize = 8 * 1024 * 1024;

/// What a slow reader has not taken yet. A newer data frame replaces the
/// one still waiting, so the queue never grows. An error that ends the
/// stream does not: the reader takes the frame first, then the error.
struct Waiting {
    frame: Option<Vec<u8>>,
    error: Option<String>,
}

type Latest = Arc<Mutex<Waiting>>;

/// One request: where, what, and how long each part of the answer may take.
#[derive(Debug, Clone)]
pub struct Call {
    pub url: Url,
    pub method: String,
    /// The request target: the path after the base, and any query.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Until the answer's first line (or whole body).
    pub first: Duration,
    /// Between one line and the next.
    pub between: Duration,
    /// For all of it.
    pub total: Duration,
}

/// The answers to a [`Call`]: one for an answer sent whole, a line each for
/// one streamed as JSON lines (`application/x-ndjson`), then the end. An
/// error ends it. Dropped, the request is dropped too.
pub struct Lines {
    slot: Latest,
    wake: async_channel::Receiver<()>,
    task: tokio::task::AbortHandle,
}

impl Lines {
    /// The next answer; none at the end.
    pub async fn next(&self) -> Option<Result<Vec<u8>, String>> {
        loop {
            // The slot first: an error can sit behind a frame, with only
            // the one wake the frame already sent.
            if let Some(frame) = self.take() {
                return Some(frame);
            }
            self.wake.recv().await.ok()?;
        }
    }

    /// The next answer, waiting on this thread.
    pub fn next_blocking(&self) -> Option<Result<Vec<u8>, String>> {
        loop {
            if let Some(frame) = self.take() {
                return Some(frame);
            }
            self.wake.recv_blocking().ok()?;
        }
    }

    /// An answer already waiting, if the reader has fallen behind.
    pub fn try_next(&self) -> Option<Result<Vec<u8>, String>> {
        if let Some(frame) = self.take() {
            return Some(frame);
        }
        self.wake.try_recv().ok()?;
        self.take()
    }

    fn take(&self) -> Option<Result<Vec<u8>, String>> {
        let mut slot = match self.slot.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(frame) = slot.frame.take() {
            return Some(Ok(frame));
        }
        slot.error.take().map(Err)
    }
}

struct Held {
    slot: Latest,
    wake: async_channel::Sender<()>,
}

/// Puts `frame` in the one slot. A newer data frame replaces one still
/// waiting. An error does not replace a data frame: it waits until the
/// reader has taken that frame. A wake already waiting is left.
fn send_latest(held: &Held, frame: Result<Vec<u8>, String>) -> bool {
    let mut slot = match held.slot.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    match frame {
        Ok(bytes) => slot.frame = Some(bytes),
        Err(why) => slot.error = Some(why),
    }
    drop(slot);
    match held.wake.try_send(()) {
        Ok(()) => true,
        Err(async_channel::TrySendError::Full(())) => true,
        Err(async_channel::TrySendError::Closed(())) => false,
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("http-lines")
            .enable_all()
            .build()
            .expect("the http-lines runtime")
    })
}

/// Makes `call` on this crate's runtime.
pub fn lines(call: Call) -> Lines {
    // One slot. A data frame the reader has not taken yet is replaced: each
    // frame stands in for the last, so a slow reader never works through
    // ones that are already out of date, and the queue cannot grow. An
    // error waits behind that frame instead of taking its place.
    let slot = Arc::new(Mutex::new(Waiting {
        frame: None,
        error: None,
    }));
    let (wake_tx, wake_rx) = async_channel::bounded(1);
    let held = Held {
        slot: Arc::clone(&slot),
        wake: wake_tx,
    };
    let task = runtime().spawn(async move {
        if let Err(why) = run(&call, &held).await {
            let _ = send_latest(&held, Err(why));
        }
    });
    Lines {
        slot,
        wake: wake_rx,
        task: task.abort_handle(),
    }
}

async fn run(call: &Call, held: &Held) -> Result<(), String> {
    // Connecting and writing are not the answer. They give up on their own
    // after a few seconds, and the answer's deadlines start once the request
    // has been sent, so a slow connect cannot eat the time the answer, and
    // a fallback after it, are allowed.
    let sent = send(
        &call.url,
        &call.method,
        &call.target,
        &call.headers,
        &call.body,
    )
    .await
    .map_err(|err| err.to_string())?;
    let started = Instant::now();
    let end = started + call.total;
    let first = (started + call.first).min(end);
    let head = response(&call.method, sent);
    let mut response = match tokio::time::timeout_at(first, head).await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => return Err(err.to_string()),
        Err(_) => return Err("no answer in time".into()),
    };
    if !(200..300).contains(&response.status) {
        return Err(format!("answered {}", response.status));
    }
    let streams = (response.header("content-type").unwrap_or_default())
        .split(';')
        .next()
        .is_some_and(|kind| {
            matches!(
                kind.trim().to_ascii_lowercase().as_str(),
                "application/x-ndjson" | "application/ndjson" | "application/jsonl"
            )
        });
    if !streams {
        return match tokio::time::timeout_at(first, response.all(ANSWER_MAX)).await {
            Ok(Ok(body)) => {
                let _ = send_latest(held, Ok(body));
                Ok(())
            }
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err("no answer in time".into()),
        };
    }
    let mut by = first;
    loop {
        match tokio::time::timeout_at(by, response.line(ANSWER_MAX)).await {
            Ok(Ok(Some(line))) if line.iter().all(u8::is_ascii_whitespace) => {}
            Ok(Ok(Some(line))) => {
                if !send_latest(held, Ok(line)) {
                    return Ok(());
                }
                by = (Instant::now() + call.between).min(end);
            }
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(err)) => return Err(err.to_string()),
            Err(_) => return Err("no more in time".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn call(url: Url) -> Call {
        Call {
            url,
            method: "POST".into(),
            target: "/api/search".into(),
            headers: Vec::new(),
            body: b"{}".to_vec(),
            first: Duration::from_secs(5),
            between: Duration::from_secs(5),
            total: Duration::from_secs(10),
        }
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let end = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]);
        let len: usize = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse().ok())
            })
            .unwrap_or(0);
        while buf.len() < end + len {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    #[test]
    fn lines_arrive_one_by_one_and_dropping_hangs_up() {
        let (url, closed) = runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let (closed_tx, closed_rx) = async_channel::bounded(1);
            tokio::spawn(async move {
                for round in 0..2 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    read_request(&mut stream).await;
                    let answer = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n\
                                  {\"n\":1}\n";
                    stream.write_all(answer.as_bytes()).await.unwrap();
                    if round == 0 {
                        // After the reader has taken the first line. Written
                        // together, the second would replace it.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        stream.write_all(b"\n{\"n\":2}\n").await.unwrap();
                        let _ = stream.shutdown().await;
                        continue;
                    }
                    // The second waits, until the caller hangs up (after the
                    // rest of its request, if that came late).
                    let mut rest = [0u8; 16];
                    while stream.read(&mut rest).await.unwrap_or(0) > 0 {}
                    let _ = closed_tx.send(0usize).await;
                }
            });
            (url, closed_rx)
        });
        let answers = lines(call(url.clone()));
        assert_eq!(answers.next_blocking().unwrap().unwrap(), br#"{"n":1}"#);
        assert_eq!(answers.next_blocking().unwrap().unwrap(), br#"{"n":2}"#);
        assert!(answers.next_blocking().is_none());

        let held = lines(call(url));
        assert_eq!(held.next_blocking().unwrap().unwrap(), br#"{"n":1}"#);
        drop(held);
        assert_eq!(closed.recv_blocking().unwrap(), 0, "the connection closed");
    }

    #[test]
    fn a_slow_reader_keeps_only_the_latest_frame() {
        let (url, ready) = runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let (ready_tx, ready_rx) = async_channel::bounded(1);
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head).await;
                let answer = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n\
                              {\"n\":1}\n{\"n\":2}\n{\"n\":3}\n";
                stream.write_all(answer.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = ready_tx.send(()).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            });
            (url, ready_rx)
        });
        let answers = lines(call(url));
        ready.recv_blocking().unwrap();
        assert_eq!(answers.next_blocking().unwrap().unwrap(), br#"{"n":3}"#);
    }

    #[test]
    fn a_refusal_or_silence_is_an_error() {
        let url = runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head).await;
                let answer = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
                stream.write_all(answer.as_bytes()).await.unwrap();
                // Then one that says nothing.
                let (_quiet, _) = listener.accept().await.unwrap();
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            url
        });
        let refused = lines(call(url.clone()));
        assert_eq!(
            refused.next_blocking().unwrap().unwrap_err(),
            "answered 401"
        );
        let quiet = lines(Call {
            first: Duration::from_millis(200),
            ..call(url)
        });
        assert_eq!(
            quiet.next_blocking().unwrap().unwrap_err(),
            "no answer in time"
        );
    }

    #[test]
    // Windows loopback grows its send buffer to take the whole body, so the
    // send never blocks and there is no wait to leave out of the deadline.
    #[cfg_attr(windows, ignore = "loopback sends do not block on Windows")]
    fn the_first_answer_is_timed_from_when_the_request_is_sent() {
        // The body is larger than a window, and the server does not read it
        // for a while, so sending blocks. The answer is written as soon as
        // the request has been read, inside a deadline shorter than that
        // wait: the wait must not count against the answer.
        let url = runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::time::sleep(Duration::from_millis(400)).await;
                let mut buf = vec![0u8; 64 * 1024];
                let mut got = 0usize;
                // Past the largest receive window, so the send blocks until
                // this read, which is the wait the answer's deadline must
                // not include.
                while got < 7 * 1024 * 1024 {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                let answer = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                stream.write_all(answer.as_bytes()).await.unwrap();
            });
            url
        });
        let answered = lines(Call {
            first: Duration::from_millis(300),
            total: Duration::from_secs(2),
            body: vec![b'x'; 7 * 1024 * 1024],
            ..call(url)
        });
        assert_eq!(answered.next_blocking().unwrap().unwrap(), b"ok");
    }

    #[test]
    // As above: the write never blocks on Windows loopback.
    #[cfg_attr(windows, ignore = "loopback sends do not block on Windows")]
    fn a_peer_that_never_reads_fails_while_sending() {
        // Accepted, then never read. A body larger than the socket buffers
        // blocks in the write, so the send gives up on its own deadline
        // instead of waiting out the answer's. Nothing here leaves the machine.
        let url = runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                std::future::pending::<()>().await;
                drop(stream);
            });
            url
        });
        let started = std::time::Instant::now();
        let answers = lines(Call {
            first: Duration::from_secs(30),
            between: Duration::from_secs(30),
            total: Duration::from_secs(30),
            // Past both the send buffer and the receive buffer, so the
            // write cannot finish while the peer reads nothing.
            body: vec![b'x'; 16 * 1024 * 1024],
            ..call(url)
        });
        assert_gave_up_while_sending(started, answers.next_blocking().unwrap().unwrap_err());
    }

    #[test]
    #[cfg(not(windows))]
    fn a_full_accept_queue_fails_while_connecting() {
        // A listener that accepts nothing. Once its queue is full the kernel
        // drops new handshakes, so the connect waits instead of being refused.
        // Windows refuses a full queue, so this is the other platforms only.
        // The probe is a second: a short one times out on a busy machine
        // while the queue still has room, and the connect then succeeds.
        // Nothing here leaves the machine.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut held = Vec::new();
        for _ in 0..4096 {
            match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
                Ok(stream) => held.push(stream),
                Err(_) => break,
            }
        }
        assert!(!held.is_empty(), "the queue took a connection");
        assert!(
            held.len() < 4096,
            "the queue never filled, so a connect would still succeed"
        );
        let url = Url::parse(&format!("http://{addr}")).unwrap();
        let started = std::time::Instant::now();
        let answers = lines(Call {
            first: Duration::from_secs(30),
            between: Duration::from_secs(30),
            total: Duration::from_secs(30),
            ..call(url)
        });
        let err = answers.next_blocking().unwrap().unwrap_err();
        // macOS gives up on the handshake itself after about 7.5 seconds,
        // before the send's limit, and says so in its own words.
        if cfg!(target_os = "macos") && !err.contains("could not send in time") {
            let took = started.elapsed();
            assert!(
                took < crate::SEND_LIMIT + Duration::from_secs(5),
                "{err} after {took:?}"
            );
            assert!(err.contains("timed out"), "{err} after {took:?}");
            return;
        }
        assert_gave_up_while_sending(started, err);
    }

    /// The send's own deadline, not the answer's.
    fn assert_gave_up_while_sending(started: std::time::Instant, err: String) {
        let took = started.elapsed();
        assert!(
            took < crate::SEND_LIMIT + Duration::from_secs(5),
            "sending gives up on its own, not after the answer's deadline ({took:?}): {err}"
        );
        assert!(
            err.contains("could not send in time"),
            "{err} after {took:?}"
        );
    }

    #[test]
    fn an_error_does_not_replace_a_frame_still_waiting() {
        let slot = Arc::new(Mutex::new(Waiting {
            frame: None,
            error: None,
        }));
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let held = Held {
            slot: Arc::clone(&slot),
            wake: wake_tx,
        };
        assert!(send_latest(&held, Ok(br#"{"n":1}"#.to_vec())));
        assert!(send_latest(&held, Err("no more in time".into())));
        drop(held);
        let answers = Lines {
            slot,
            wake: wake_rx,
            task: runtime().spawn(std::future::ready(())).abort_handle(),
        };
        assert_eq!(answers.next_blocking().unwrap().unwrap(), br#"{"n":1}"#);
        assert_eq!(
            answers.next_blocking().unwrap().unwrap_err(),
            "no more in time"
        );
        assert!(answers.next_blocking().is_none());
    }
}
