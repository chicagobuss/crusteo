//! One Burrow per state directory.
//!
//! A second one restores the same queues, runs agents' waiting messages
//! again beside the first, and appends to the same timelines. `burrow.pid`
//! ([`crate::paseo_lock`]) cannot keep it out: it is written once Burrow
//! listens, long after the queues are restored, and a pid left by a crash
//! can be another program's by now. So this is the system's own lock on a
//! file, which goes with the process however that ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::paseo_lock;

/// Never removed: a Burrow that made the file again would hold another lock
/// than the one still open on the old file.
const FILE: &str = "burrow.lock";
/// How long a Burrow that no longer answers has to finish stopping, so a
/// service restarted at once is not refused.
const STOPPING: Duration = Duration::from_secs(20);

/// The state directory is this process's while it lives.
#[derive(Debug)]
pub struct HomeLock(#[allow(dead_code)] File);

/// Takes `home` for this process. The error says which Burrow has it. `None`
/// where the file system has no locks (some network mounts): Burrow ran
/// there before it took one.
pub fn take(home: &Path) -> io::Result<Option<HomeLock>> {
    take_within(home, STOPPING)
}

fn take_within(home: &Path, stopping: Duration) -> io::Result<Option<HomeLock>> {
    paseo_lock::private_dir(home)?;
    let path = home.join(FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    let until = Instant::now() + stopping;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(HomeLock(file))),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(err)) => {
                tracing::warn!(path = %path.display(), %err, "cannot lock the state directory");
                return Ok(None);
            }
        }
        let running = paseo_lock::running_in(home);
        let answers = (running.as_ref()).is_some_and(|(_, address)| answers(address));
        if answers || Instant::now() >= until {
            let who = running.map_or_else(
                || "another Burrow".to_string(),
                |(pid, address)| format!("another Burrow (pid {pid}, on {address})"),
            );
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!(
                    "{who} already runs on {}. `burrow status` asks it how it is, and \
                     `burrow --help` lists the commands; a second Burrow needs its own --home",
                    home.display()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn answers(address: &str) -> bool {
    address.parse::<SocketAddr>().is_ok_and(|address| {
        TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("burrow-home-lock-{}", crate::ids::agent_id()))
    }

    #[test]
    fn a_home_is_one_burrows_until_it_goes() {
        let home = scratch();
        let first = take(&home).unwrap().expect("a lock");
        let refused = take_within(&home, Duration::ZERO).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy);
        assert!(refused.to_string().contains("already runs on"), "{refused}");
        drop(first);
        // Not at once: a child another test is starting holds a copy of the
        // lock's file until it execs, and the lock goes with the last copy.
        assert!(take_within(&home, STOPPING).unwrap().is_some());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_burrow_that_is_stopping_is_waited_for() {
        let home = scratch();
        let first = take(&home).unwrap().expect("a lock");
        let stopping = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(first);
        });
        assert!(take_within(&home, STOPPING).unwrap().is_some());
        stopping.join().unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }
}
