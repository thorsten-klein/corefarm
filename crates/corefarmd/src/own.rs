//! Finds the helper that runs on this machine.
//!
//! Local slots already use the cores of this machine. Jobs for its own helper
//! would use them a second time.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs, UdpSocket};

use corefarm_proto::HelperEntry;

pub struct OwnHelper {
    host: String,
    /// Whether [`is_own_address`] works here.
    check_addresses: bool,
    /// Answers for (name, address), to log each helper and look it up only once.
    known: HashMap<(String, String), bool>,
}

impl OwnHelper {
    pub fn new(host: String) -> OwnHelper {
        // With `net.ipv4.ip_nonlocal_bind`, every address looks like an own
        // one. 192.0.2.1 is for documentation; no machine has it.
        let check_addresses = !is_own_address(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        OwnHelper { host, check_addresses, known: HashMap::new() }
    }

    /// Removes the helpers of this machine. Returns a log line for each new one.
    pub fn remove(&mut self, helpers: &mut Vec<HelperEntry>) -> Vec<String> {
        let mut log = Vec::new();
        helpers.retain(|h| {
            let key = (h.name.clone(), h.addr.clone());
            if let Some(own) = self.known.get(&key) {
                return !own;
            }
            let own = self.is_own(&h.name, &h.addr);
            if own {
                log.push(format!(
                    "helper {} ({}) runs on this machine: not used, the local slots already use its cores",
                    h.name, h.addr
                ));
            }
            self.known.insert(key, own);
            !own
        });
        log
    }

    /// The name also finds it from a container or WSL, which have other addresses.
    fn is_own(&self, name: &str, addr: &str) -> bool {
        if name.eq_ignore_ascii_case(&self.host) && !name.eq_ignore_ascii_case("localhost") {
            return true;
        }
        self.check_addresses && addr.to_socket_addrs().is_ok_and(|mut a| a.any(|a| is_own_address(a.ip())))
    }
}

/// Only addresses of this machine can be bound. Nothing is sent.
fn is_own_address(ip: IpAddr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use corefarm_proto::{HelperInfo, PROTOCOL_VERSION, Platform};

    fn entry(name: &str, addr: &str) -> HelperEntry {
        let info = HelperInfo {
            version: PROTOCOL_VERSION,
            platform: Platform::current(),
            sandbox: true,
            slots: 4,
            toolchains: Vec::new(),
            gcc_toolchains: Vec::new(),
        };
        HelperEntry { name: name.into(), addr: addr.into(), slots: 4, info }
    }

    #[test]
    fn finds_the_own_helper_by_name_and_address() {
        let mut own = OwnHelper { host: "pc-1".into(), check_addresses: true, known: HashMap::new() };
        let all = [
            entry("PC-1", "192.0.2.7:7700"),
            entry("other-name", "127.0.0.1:7700"),
            entry("build1", "192.0.2.8:7700"),
            entry("pc-10", "192.0.2.9:7700"),
        ];
        let mut helpers = all.to_vec();
        assert_eq!(own.remove(&mut helpers).len(), 2);
        let left: Vec<_> = helpers.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(left, ["build1", "pc-10"]);
        // Later lists give the same answer, without another log line.
        let mut helpers = all.to_vec();
        assert!(own.remove(&mut helpers).is_empty());
        assert_eq!(helpers.len(), 2);
    }

    #[test]
    fn localhost_is_not_a_name() {
        let mut own = OwnHelper { host: "localhost".into(), check_addresses: true, known: HashMap::new() };
        let mut helpers = vec![entry("localhost", "192.0.2.7:7700")];
        assert!(own.remove(&mut helpers).is_empty());
        assert_eq!(helpers.len(), 1);
    }
}
