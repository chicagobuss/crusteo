//! Named pause points, for tests that must stop a daemon at an exact place:
//! between two statements that no provider event can come between, such as
//! a turn's end being cleared and that end being counted.
//!
//! Inert unless a test arms a point: a [`Barriers::hit`] is then one atomic
//! load. An armed point catches the next hit of its name, which waits until
//! the test lets it go.
//!
//! ```ignore
//! let gate = config.barriers.arm("turn-end");
//! // ... make the daemon end a turn ...
//! gate.reached().await;   // the daemon is waiting at the point
//! // ... do what has to happen in between ...
//! gate.release();         // it goes on
//! ```
//!
//! A hit waits on the thread it runs on, so a test that arms a point in
//! code an async task runs needs a multi-threaded runtime.

use std::collections::HashMap;
use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Poll, Waker};
use std::time::Duration;

/// How long a hit waits for its release before going on anyway, so a test
/// that never lets go fails on its own assertion instead of hanging.
pub const HOLD_AT_MOST: Duration = Duration::from_secs(30);

/// The pause points of one daemon. Cloning shares them.
#[derive(Clone, Default)]
pub struct Barriers(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// Whether any point is armed: the only thing an unarmed hit reads.
    any: AtomicBool,
    armed: Mutex<HashMap<String, Arc<Point>>>,
}

#[derive(Default)]
struct Point {
    state: Mutex<State>,
    released: Condvar,
}

#[derive(Default)]
struct State {
    reached: bool,
    released: bool,
    waker: Option<Waker>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl std::fmt::Debug for Barriers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Barriers")
    }
}

impl Barriers {
    /// Arms `name`: its next hit waits until the returned gate is released
    /// or dropped. Arming a name again replaces the earlier gate's point.
    pub fn arm(&self, name: &str) -> Gate {
        let point = Arc::new(Point::default());
        let mut armed = lock(&self.0.armed);
        armed.insert(name.to_string(), point.clone());
        self.0.any.store(true, Ordering::SeqCst);
        Gate { point }
    }

    /// Whether `name` is armed: a hit of it now would wait. For a caller
    /// that must prepare its thread before waiting (an async runtime's).
    pub fn armed(&self, name: &str) -> bool {
        self.0.any.load(Ordering::SeqCst) && lock(&self.0.armed).contains_key(name)
    }

    /// A pause point. Returns at once unless `name` is armed; then it says
    /// it is there and waits for the release (at most [`HOLD_AT_MOST`]).
    pub fn hit(&self, name: &str) {
        if !self.0.any.load(Ordering::SeqCst) {
            return;
        }
        let point = {
            let mut armed = lock(&self.0.armed);
            let point = armed.remove(name);
            if armed.is_empty() {
                self.0.any.store(false, Ordering::SeqCst);
            }
            point
        };
        let Some(point) = point else { return };
        let mut state = lock(&point.state);
        state.reached = true;
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
        let _held = point
            .released
            .wait_timeout_while(state, HOLD_AT_MOST, |state| !state.released)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

/// One armed point, as the test holds it. Dropping it releases the point.
pub struct Gate {
    point: Arc<Point>,
}

impl Gate {
    /// Resolves once the daemon is waiting at the point.
    pub async fn reached(&self) {
        poll_fn(|cx| {
            let mut state = lock(&self.point.state);
            if state.reached {
                Poll::Ready(())
            } else {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    /// Whether the daemon has got to the point.
    pub fn is_reached(&self) -> bool {
        lock(&self.point.state).reached
    }

    /// Lets the daemon go on from the point.
    pub fn release(self) {}
}

impl Drop for Gate {
    fn drop(&mut self) {
        let mut state = lock(&self.point.state);
        state.released = true;
        self.point.released.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::thread;
    use std::time::Instant;

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}: not within 5 s");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn an_unarmed_point_does_not_wait() {
        let barriers = Barriers::default();
        barriers.hit("anywhere");
        let _other = barriers.arm("elsewhere");
        barriers.hit("anywhere");
    }

    #[test]
    fn an_armed_point_holds_one_hit_until_released() {
        let barriers = Barriers::default();
        let gate = barriers.arm("p");
        let passed = Arc::new(AtomicU32::new(0));
        let worker = {
            let (barriers, passed) = (barriers.clone(), passed.clone());
            thread::spawn(move || {
                barriers.hit("p");
                passed.fetch_add(1, Ordering::SeqCst);
                // The second hit is not held: one arming, one hit.
                barriers.hit("p");
                passed.fetch_add(1, Ordering::SeqCst);
            })
        };
        until("reached", || gate.is_reached());
        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            passed.load(Ordering::SeqCst),
            0,
            "went on before the release"
        );
        gate.release();
        worker.join().unwrap();
        assert_eq!(passed.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_the_gate_releases_the_point() {
        let barriers = Barriers::default();
        let gate = barriers.arm("p");
        let worker = {
            let barriers = barriers.clone();
            thread::spawn(move || barriers.hit("p"))
        };
        until("reached", || gate.is_reached());
        drop(gate);
        worker.join().unwrap();
    }
}
