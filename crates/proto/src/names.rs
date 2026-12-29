//! The names machines have in the coordinator.

/// The name of this machine, which its helper has by default.
pub fn machine_name() -> String {
    first_line("/proc/sys/kernel/hostname").or_else(|| env("COMPUTERNAME")).unwrap_or_else(host_name)
}

/// How this initiator shows up in the coordinator: `user@host`.
pub fn initiator_name() -> String {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "user".into());
    format!("{user}@{}", host_name())
}

/// The name of this machine. `HOSTNAME` can change it.
pub fn host_name() -> String {
    env("HOSTNAME")
        .or_else(|| first_line("/proc/sys/kernel/hostname"))
        .or_else(|| first_line("/etc/hostname"))
        .or_else(|| env("COMPUTERNAME"))
        .unwrap_or_else(|| "localhost".into())
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// First line of a file that is neither empty nor a `#` comment.
fn first_line(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_owned)
}
