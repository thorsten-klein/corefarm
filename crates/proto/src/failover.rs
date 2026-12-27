//! Several coordinators for one farm: helpers and initiators try them in the
//! order given and use the first that answers.
//!
//! Coordinators don't share state. A standby only takes over discovery and
//! settings that were made on it; see the coordinator documentation.

use std::time::Duration;

use anyhow::{Result, anyhow};

/// While connected to a standby, go back to the list's first coordinator
/// this often, so the farm doesn't stay split after the primary returns.
pub const RECHECK_PRIMARY: Duration = Duration::from_secs(60);

/// Splits `a:7690,b:7690` (and repeated values) into a list without
/// duplicates, keeping the order.
pub fn parse_list<S: AsRef<str>>(values: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        for a in v.as_ref().split(',').map(str::trim).filter(|a| !a.is_empty()) {
            if !out.iter().any(|o| o == a) {
                out.push(a.to_owned());
            }
        }
    }
    out
}

/// Calls `connect` for each address in order and returns the index and
/// result of the first success. The error lists every failure.
pub fn first_reachable<T>(addrs: &[String], mut connect: impl FnMut(&str) -> Result<T>) -> Result<(usize, T)> {
    let mut errors = Vec::new();
    for (i, a) in addrs.iter().enumerate() {
        match connect(a) {
            Ok(t) => return Ok((i, t)),
            Err(e) => errors.push(format!("{a}: {e:#}")),
        }
    }
    if errors.is_empty() {
        return Err(anyhow!("no coordinator configured"));
    }
    Err(anyhow!("{}", errors.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists() {
        assert_eq!(parse_list(&["a:1,b:2", "c:3", "a:1", " d:4 ,"]), ["a:1", "b:2", "c:3", "d:4"]);
        assert!(parse_list::<&str>(&[]).is_empty());
    }

    #[test]
    fn tries_in_order() {
        let addrs = parse_list(&["a:1,b:2,c:3"]);
        let mut tried = Vec::new();
        let r = first_reachable(&addrs, |a| {
            tried.push(a.to_owned());
            if a == "a:1" { Err(anyhow!("refused")) } else { Ok(a.len()) }
        });
        assert_eq!(r.unwrap(), (1, 3));
        assert_eq!(tried, ["a:1", "b:2"], "stops at the first that answers");

        let err = first_reachable(&addrs, |_| -> Result<()> { Err(anyhow!("down")) }).unwrap_err().to_string();
        assert!(err.contains("a:1: down") && err.contains("c:3: down"), "{err}");
        assert!(first_reachable(&[], |_| Ok(())).is_err());
    }
}
