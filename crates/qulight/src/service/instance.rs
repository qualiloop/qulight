//! How `install` and `status` tell the login service from any other server.
//!
//! Once it listens, `qulight service run` locks `service.lock` in the service folder and
//! writes its addresses to `service.addr`. The system drops the lock when the process ends,
//! however it ends, so a held lock means the service runs and `service.addr` is true. Two
//! files, because Windows does not let others read a locked one.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOCK: &str = "service.lock";
const ADDRESSES: &str = "service.addr";

/// A running login service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Instance {
    /// Different for every start, to tell a new service from the one it replaces.
    id: String,
    listens: Vec<SocketAddr>,
}

impl Instance {
    /// Whether this service is the one listening on `addr`.
    pub(super) fn holds(&self, addr: SocketAddr) -> bool {
        self.listens.iter().any(|a| reach(*a) == reach(addr))
    }

    pub(super) fn is_same_start(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

/// Where to connect for a server that listens on `addr`: a wildcard address becomes
/// loopback.
pub(super) fn reach(mut addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    addr
}

/// A service owns the lock until it finishes serving.
pub(super) struct ServiceLock(File);

impl Drop for ServiceLock {
    fn drop(&mut self) {
        // On Unix a child between fork and exec can still have a copy of
        // this descriptor. Closing our copy alone can leave the lock held.
        let _ = self.0.unlock();
    }
}

/// Announce this service until the returned guard is dropped.
pub(super) fn announce(home: &Path, listens: &[SocketAddr]) -> io::Result<ServiceLock> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join(LOCK))?;
    // Someone who looks (see `running`) holds the lock for a moment: try again then.
    let mut tries = 0;
    while let Err(e) = lock.try_lock() {
        match e {
            TryLockError::WouldBlock if tries < 25 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            e => return Err(e.into()),
        }
    }
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut text = format!("{}-{id}\n", std::process::id());
    for a in listens {
        let _ = writeln!(text, "{a}");
    }
    std::fs::write(home.join(ADDRESSES), text)?;
    Ok(ServiceLock(lock))
}

/// The login service of `home`, if it is running and listening.
pub(super) fn running(home: &Path) -> Option<Instance> {
    let lock = File::open(home.join(LOCK)).ok()?;
    if !matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)) {
        return None;
    }
    let text = std::fs::read_to_string(home.join(ADDRESSES)).ok()?;
    let mut lines = text.lines();
    Some(Instance {
        id: lines.next()?.to_owned(),
        listens: lines.filter_map(|l| l.parse().ok()).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_is_running_while_its_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(running(dir.path()), None);
        let addr: SocketAddr = "0.0.0.0:4001".parse().unwrap();
        let held = announce(dir.path(), &[addr]).unwrap();
        let first = running(dir.path()).unwrap();
        assert!(first.holds("127.0.0.1:4001".parse().unwrap()));
        assert!(!first.holds("127.0.0.1:4002".parse().unwrap()));
        // Keep a duplicate alive as a child process can during startup.
        #[cfg(unix)]
        let _inherited = held.0.try_clone().unwrap();
        drop(held);
        // The files are still there; the lock is what counts.
        assert!(dir.path().join(ADDRESSES).exists());
        assert_eq!(running(dir.path()), None);

        let _held = announce(dir.path(), &[addr]).unwrap();
        assert!(!running(dir.path()).unwrap().is_same_start(&first));
    }

    #[test]
    fn wildcard_addresses_are_reached_on_loopback() {
        for (listen, want) in [
            ("0.0.0.0:1", "127.0.0.1:1"),
            ("[::]:1", "[::1]:1"),
            ("192.0.2.7:1", "192.0.2.7:1"),
        ] {
            assert_eq!(reach(listen.parse().unwrap()).to_string(), want);
        }
    }
}
