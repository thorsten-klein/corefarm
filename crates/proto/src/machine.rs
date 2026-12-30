//! What a helper or initiator tells the coordinator about its machine.
//!
//! It is only shown to people. Sent as extra data behind the registration (see
//! [`crate::write_frame_with`]), so it needs no new protocol version. As names
//! and values, later versions can add more. What a machine doesn't tell is
//! missing.

use std::collections::BTreeMap;

/// `processor`, `cores`, `threads`, `mhz` or `max_mhz`, `cache`,
/// `memory_mb`, `system`, `kernel`, `model` and `virtual`.
pub type MachineInfo = BTreeMap<String, String>;

/// Sent with an update check: `off` if the machine doesn't want updates.
pub const AUTO_UPDATE: &str = "auto_update";

const MAX_ENTRIES: usize = 32;
const MAX_LEN: usize = 200;

/// Limits what a peer can make the coordinator keep.
pub fn limited(info: MachineInfo) -> MachineInfo {
    let short = |s: String| s.chars().take(MAX_LEN).collect::<String>();
    info.into_iter().take(MAX_ENTRIES).map(|(k, v)| (short(k), short(v))).collect()
}

/// Collects names with their values. Skips empty values.
#[derive(Default)]
struct Facts(MachineInfo);

impl Facts {
    fn add(&mut self, name: &str, value: Option<impl ToString>) {
        if let Some(v) = value.map(|v| v.to_string().trim().to_owned()).filter(|v| !v.is_empty()) {
            self.0.insert(name.to_owned(), v);
        }
    }
}

/// This machine.
pub fn info() -> MachineInfo {
    let mut f = Facts::default();
    f.add("threads", std::thread::available_parallelism().ok());
    platform(&mut f);
    f.0
}

#[cfg(target_os = "linux")]
fn platform(f: &mut Facts) {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    // Values of all CPUs, e.g. `topology/thread_siblings_list`.
    let cpus = |file: &str| -> Vec<String> {
        let dirs = std::fs::read_dir("/sys/devices/system/cpu").into_iter().flatten().flatten();
        let is_cpu = |name: &str| name.strip_prefix("cpu").is_some_and(|n| n.parse::<u32>().is_ok());
        dirs.filter(|d| d.file_name().to_str().is_some_and(is_cpu))
            .filter_map(|d| std::fs::read_to_string(d.path().join(file)).ok())
            .map(|s| s.trim().to_owned())
            .collect()
    };
    cpuinfo(f, &read("/proc/cpuinfo"));
    // The threads of one core have the same list.
    let cores: std::collections::BTreeSet<String> = cpus("topology/thread_siblings_list").into_iter().collect();
    f.add("cores", Some(cores.len()).filter(|n| *n > 0));
    // The fastest core counts, as they can differ.
    let khz = cpus("cpufreq/cpuinfo_max_freq").iter().filter_map(|s| s.parse::<u64>().ok()).max();
    if khz.is_some() {
        f.0.remove("mhz");
        f.add("max_mhz", khz.map(|k| k / 1000));
    }
    // The last level, which the cores share. `/proc/cpuinfo` has another one on some CPUs.
    let caches = (0..8).map(|i| format!("/sys/devices/system/cpu/cpu0/cache/index{i}"));
    let last = caches.map(|dir| (read(&format!("{dir}/level")), read(&format!("{dir}/size")))).max();
    f.add("cache", last.and_then(|(level, size)| cache(level.trim(), size.trim())));
    let kb = field(&read("/proc/meminfo"), "MemTotal").and_then(|v| v.split(' ').next()?.parse::<u64>().ok());
    f.add("memory_mb", kb.map(|kb| kb / 1024));
    f.add("system", os_name(&read("/etc/os-release")));
    f.add("kernel", Some(read("/proc/sys/kernel/osrelease")));
    let dmi =
        format!("{} {}", read("/sys/class/dmi/id/sys_vendor").trim(), read("/sys/class/dmi/id/product_name").trim());
    f.add("model", Some(dmi));
    if !f.0.contains_key("model") {
        // Boards such as a Raspberry Pi.
        f.add("model", Some(read("/proc/device-tree/model").trim_end_matches('\0')));
    }
}

/// The first `name : value` line.
#[cfg(any(target_os = "linux", test))]
fn field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim() == name).map(|(_, v)| v.trim())
}

#[cfg(any(target_os = "linux", test))]
fn cpuinfo(f: &mut Facts, text: &str) {
    let threads = text.lines().filter(|l| l.split(':').next().is_some_and(|k| k.trim() == "processor")).count();
    // Not `available_parallelism`, which is less in a limited container.
    f.add("threads", Some(threads).filter(|n| *n > 0));
    f.add("processor", field(text, "model name"));
    f.add("mhz", field(text, "cpu MHz").and_then(|v| v.parse::<f64>().ok()).map(f64::round));
    let is_virtual = field(text, "flags").is_some_and(|v| v.split(' ').any(|flag| flag == "hypervisor"));
    f.add("virtual", is_virtual.then_some("yes"));
}

/// `L3 16 MiB` for level `3` and size `16384K`.
#[cfg(any(target_os = "linux", test))]
fn cache(level: &str, size: &str) -> Option<String> {
    let kb: u32 = size.strip_suffix('K')?.parse().ok()?;
    Some(if kb >= 1024 { format!("L{level} {} MiB", kb / 1024) } else { format!("L{level} {kb} KiB") })
}

#[cfg(any(target_os = "linux", test))]
fn os_name(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| v.trim_matches(['"', '\'']).to_owned())
}

#[cfg(windows)]
fn platform(f: &mut Facts) {
    const CPU: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
    const WINDOWS: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    const BIOS: &str = r"HARDWARE\DESCRIPTION\System\BIOS";
    f.add("processor", query(CPU, "ProcessorNameString"));
    f.add("mhz", query(CPU, "~MHz"));
    f.add("system", query(WINDOWS, "ProductName"));
    f.add("kernel", query(WINDOWS, "CurrentBuild"));
    f.add("model", query(BIOS, "SystemProductName"));
}

/// A text or number in the registry, below `HKEY_LOCAL_MACHINE`. Not with
/// `reg.exe`: starting programs would delay the registration.
#[cfg(windows)]
fn query(key: &str, name: &str) -> Option<String> {
    use std::ffi::c_void;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            root: *mut c_void,
            key: *const u16,
            name: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const TEXT_OR_NUMBER: u32 = 0x02 | 0x10; // RRF_RT_REG_SZ | RRF_RT_REG_DWORD
    const REG_DWORD: u32 = 4;

    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, name) = (wide(key), wide(name));
    let mut data = [0u16; 256];
    let (mut kind, mut size) = (0, size_of_val(&data) as u32);
    // SAFETY: both names end with 0, and `size` is the size of `data` in bytes.
    let error = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE as *mut c_void,
            key.as_ptr(),
            name.as_ptr(),
            TEXT_OR_NUMBER,
            &mut kind,
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if error != 0 {
        return None;
    }
    if kind == REG_DWORD {
        return Some((u32::from(data[0]) | u32::from(data[1]) << 16).to_string());
    }
    let end = data.iter().position(|c| *c == 0).unwrap_or(data.len());
    Some(String::from_utf16_lossy(&data[..end]))
}

#[cfg(target_os = "macos")]
fn platform(f: &mut Facts) {
    let run = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program).args(args).output().ok().filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let sysctl = |name: &str| run("/usr/sbin/sysctl", &["-n", name]);
    let number = |name: &str| sysctl(name)?.parse::<u64>().ok();
    f.add("processor", sysctl("machdep.cpu.brand_string"));
    f.add("cores", number("hw.physicalcpu"));
    f.add("threads", number("hw.logicalcpu"));
    f.add("max_mhz", number("hw.cpufrequency_max").map(|hz| hz / 1_000_000));
    f.add("memory_mb", number("hw.memsize").map(|b| b / 1_048_576));
    f.add("system", run("/usr/bin/sw_vers", &["-productVersion"]).map(|v| format!("macOS {v}")));
    f.add("kernel", sysctl("kern.osrelease"));
    f.add("model", sysctl("hw.model"));
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform(_: &mut Facts) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_cpu() {
        let cpu = |n: u32| {
            format!(
                "processor\t: {n}\nmodel name\t: Some CPU 9 @ 2.50GHz\ncpu MHz\t\t: 2495.{n}\nflags\t\t: fpu hypervisor sse\n\n"
            )
        };
        let mut f = Facts::default();
        cpuinfo(&mut f, &(cpu(0) + &cpu(1)));
        let expected = [("mhz", "2495"), ("processor", "Some CPU 9 @ 2.50GHz"), ("threads", "2"), ("virtual", "yes")];
        assert_eq!(f.0, expected.map(|(k, v)| (k.to_owned(), v.to_owned())).into());
        // Arm has fewer lines.
        let mut f = Facts::default();
        cpuinfo(&mut f, "processor\t: 0\nBogoMIPS\t: 108.00\n");
        assert_eq!(f.0, [("threads".to_owned(), "1".to_owned())].into());
    }

    #[test]
    fn texts() {
        assert_eq!(cache("3", "16384K").as_deref(), Some("L3 16 MiB"));
        assert_eq!(cache("2", "512K").as_deref(), Some("L2 512 KiB"));
        assert_eq!(cache("", ""), None);
        assert_eq!(os_name("NAME=x\nPRETTY_NAME=\"Some Linux 1.2\"\n").as_deref(), Some("Some Linux 1.2"));
    }

    #[cfg(windows)]
    #[test]
    fn registry() {
        const WINDOWS: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        assert!(query(WINDOWS, "ProductName").unwrap().contains("Windows"));
        assert_eq!(query(WINDOWS, "CurrentMajorVersionNumber").as_deref(), Some("10"), "a number");
        assert_eq!(query(WINDOWS, "NoSuchValue"), None);
    }

    #[test]
    fn limits() {
        let many: MachineInfo = (0..99).map(|i| (format!("{i}"), "ä".repeat(999))).collect();
        let few = limited(many);
        assert_eq!(few.len(), MAX_ENTRIES);
        assert!(few.values().all(|v| v.chars().count() == MAX_LEN));
    }
}
