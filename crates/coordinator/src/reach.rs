//! Checks whether helpers can be reached.
//!
//! A helper registers with an outgoing connection. Initiators connect to the
//! helper's own port, and a firewall or WSL can block that. So the coordinator
//! tries the port too, and the web UI shows a warning with the fix.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::Coordinator;

const TICK: Duration = Duration::from_secs(1);
const TIMEOUT: Duration = Duration::from_secs(4);
/// Checks at the same time.
const PARALLEL: usize = 32;

/// Only opens a connection and closes it again.
fn check(addr: &str) -> Option<String> {
    let connect = || {
        let mut last = std::io::Error::other("unknown address");
        for a in addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&a, TIMEOUT) {
                Ok(_) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(last)
    };
    connect().err().map(|e| e.to_string())
}

impl Coordinator {
    pub fn check_helpers(self: &Arc<Self>) {
        loop {
            thread::sleep(TICK);
            let due = self.state.lock().unwrap().reach_due();
            for some in due.chunks(PARALLEL) {
                thread::scope(|s| {
                    for (name, conn, addr) in some {
                        s.spawn(move || {
                            let error = check(addr);
                            let new = self.state.lock().unwrap().reach_checked(name, *conn, error);
                            if let Some(e) = new {
                                eprintln!("[coordinator] helper {name} is not reachable at {addr}: {e}");
                            }
                        });
                    }
                });
            }
        }
    }
}
