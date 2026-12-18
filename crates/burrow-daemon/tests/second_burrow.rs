//! A second `burrow` on a state directory in use, as from someone typing
//! `burrow` to see its help, stops before it touches anything there.

use std::io::Read;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the daemon however the test ends.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .expect("a free port")
}

fn burrow(home: &Path, port: u16) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_burrow"));
    command
        .arg("--home")
        .arg(home)
        .args(["--listen", &format!("127.0.0.1:{port}")])
        .args(["--no-claude", "--no-codex", "--no-agy", "--no-pi"])
        .args(["--no-cursor", "--no-opencode", "--no-gemini"])
        .args(["--no-paseo-lock", "--no-push"])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_second_burrow_on_the_same_state_is_refused() {
    let home = std::env::temp_dir().join(format!("burrow-second-{}", uuid::Uuid::new_v4()));
    let (first_port, second_port) = (free_port(), free_port());
    let mut first = Daemon(
        burrow(&home, first_port)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let lock = home.join("burrow.pid");
    wait_for("the first listens", || lock.exists());
    let held = std::fs::read_to_string(&lock).unwrap();

    // A Burrow that answers is not waited for, as one that is stopping is.
    let mut second = Daemon(
        burrow(&home, second_port)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut status = None;
    wait_for("the second is refused", || {
        status = second.0.try_wait().unwrap();
        status.is_some()
    });
    assert!(!status.unwrap().success());
    let mut said = String::new();
    let mut stderr = second.0.stderr.take().unwrap();
    stderr.read_to_string(&mut said).unwrap();
    assert!(said.contains(&format!("pid {}", first.0.id())), "{said}");
    assert!(said.contains(&first_port.to_string()), "{said}");
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), held);
    assert!(first.0.try_wait().unwrap().is_none(), "the first runs on");

    // Killed, it leaves its pid file; the next one starts all the same.
    drop(first);
    assert!(lock.exists());
    let _third = Daemon(
        burrow(&home, second_port)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("the third listens", || {
        std::net::TcpStream::connect(("127.0.0.1", second_port)).is_ok()
    });
    drop(_third);
    let _ = std::fs::remove_dir_all(&home);
}
