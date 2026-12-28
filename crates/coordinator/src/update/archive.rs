//! Release archives (`corefarm-<version>-<target>.tar.gz` / `.zip`, as built
//! by CI): their names, their checksums in `SHA256SUMS`, and the programs in
//! them.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use corefarm_proto::update::{PROGRAMS, Version};

/// Name of the checksum file published with each release.
pub const SUMS: &str = "SHA256SUMS";

/// Architectures a target triple can start with; tells the version and the
/// target apart in archive names (`corefarm-0.2.0-rc.1-x86_64-unknown-linux-musl`).
const ARCHES: &[&str] =
    &["x86_64", "aarch64", "arm", "i686", "i586", "riscv64", "powerpc64le", "s390x", "loongarch64", "armv7"];

pub fn is_archive(name: &str) -> bool {
    [".tar.gz", ".tgz", ".zip"].iter().any(|ext| name.ends_with(ext))
}

/// `corefarm-v0.2.0-x86_64-unknown-linux-musl.tar.gz` -> (0.2.0, x86_64-unknown-linux-musl).
pub fn parse_name(name: &str) -> Option<(Version, String)> {
    let rest = name.strip_prefix("corefarm-")?;
    let rest = [".tar.gz", ".tgz", ".zip"].iter().find_map(|ext| rest.strip_suffix(ext))?;
    rest.match_indices('-').find_map(|(i, _)| {
        let (version, target) = (&rest[..i], &rest[i + 1..]);
        let arch = target.split('-').next().unwrap_or("");
        let known = ARCHES.iter().any(|a| arch.starts_with(a)) && target.matches('-').count() >= 2;
        Some((Version::parse(version).filter(|_| known)?, target.to_owned()))
    })
}

/// The checksum `SHA256SUMS` in `dir` lists for `file`, if any.
pub fn listed_sum(dir: &Path, file: &str) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(SUMS)).ok()?;
    text.lines().find_map(|l| {
        let (sum, name) = l.split_once(char::is_whitespace)?;
        let name = name.trim_start().trim_start_matches('*').trim_start_matches("./");
        (name == file).then(|| sum.to_ascii_lowercase())
    })
}

/// The program a path inside an archive is, by its file name.
pub fn program_of(path: &str) -> Option<&'static str> {
    let name = path.rsplit(['/', '\\']).next()?;
    let name = name.strip_suffix(".exe").unwrap_or(name);
    PROGRAMS.iter().copied().find(|p| *p == name)
}

/// The corefarm programs in an archive: (file name, content).
pub fn programs(name: &str, data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let files = if name.ends_with(".zip") { unzip(data)? } else { untar(data)? };
    if files.is_empty() {
        bail!("{name} contains no corefarm programs");
    }
    Ok(files)
}

fn file_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned()
}

fn untar(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data));
    let mut out = Vec::new();
    for entry in archive.entries().context("read tar archive")? {
        let mut entry = entry.context("read tar entry")?;
        let path = entry.path().context("tar entry path")?.to_string_lossy().into_owned();
        if !entry.header().entry_type().is_file() || program_of(&path).is_none() {
            continue;
        }
        let mut content = Vec::new();
        entry.read_to_end(&mut content).with_context(|| format!("read {path}"))?;
        out.push((file_name(&path), content));
    }
    Ok(out)
}

fn u16_at(b: &[u8], at: usize) -> Result<usize> {
    let s = b.get(at..at + 2).context("truncated zip archive")?;
    Ok(usize::from(u16::from_le_bytes([s[0], s[1]])))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    let s = b.get(at..at + 4).context("truncated zip archive")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// One file in a zip archive's central directory.
struct ZipEntry {
    name: String,
    method: usize,
    crc: u32,
    compressed: usize,
    size: usize,
    local: usize,
}

/// Reads the central directory (no zip64: release archives are small).
fn zip_entries(data: &[u8]) -> Result<Vec<ZipEntry>> {
    const END: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    let from = data.len().saturating_sub(22 + 65535);
    let end = (from..data.len().saturating_sub(21))
        .rev()
        .find(|&i| data[i..i + 4] == END)
        .context("not a zip archive (no end of central directory)")?;
    let count = u16_at(data, end + 10)?;
    let mut at = u32_at(data, end + 16)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if u32_at(data, at)? != 0x0201_4b50 {
            bail!("bad zip central directory");
        }
        let name_len = u16_at(data, at + 28)?;
        let name = data.get(at + 46..at + 46 + name_len).context("truncated zip archive")?;
        out.push(ZipEntry {
            name: String::from_utf8_lossy(name).into_owned(),
            method: u16_at(data, at + 10)?,
            crc: u32_at(data, at + 16)?,
            compressed: u32_at(data, at + 20)? as usize,
            size: u32_at(data, at + 24)? as usize,
            local: u32_at(data, at + 42)? as usize,
        });
        at += 46 + name_len + u16_at(data, at + 30)? + u16_at(data, at + 32)?;
    }
    Ok(out)
}

fn unzip(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    for e in zip_entries(data)? {
        if program_of(&e.name).is_none() {
            continue;
        }
        out.push((file_name(&e.name), unzip_entry(data, &e)?));
    }
    Ok(out)
}

fn unzip_entry(data: &[u8], e: &ZipEntry) -> Result<Vec<u8>> {
    if u32_at(data, e.local)? != 0x0403_4b50 {
        bail!("{}: bad zip local header", e.name);
    }
    let start = e.local + 30 + u16_at(data, e.local + 26)? + u16_at(data, e.local + 28)?;
    let raw = data.get(start..start + e.compressed).with_context(|| format!("{}: truncated", e.name))?;
    let content = match e.method {
        0 => raw.to_vec(),
        8 => {
            let mut out = Vec::with_capacity(e.size);
            flate2::read::DeflateDecoder::new(raw)
                .read_to_end(&mut out)
                .with_context(|| format!("inflate {}", e.name))?;
            out
        }
        m => bail!("{}: unsupported zip compression method {m}", e.name),
    };
    let mut crc = flate2::Crc::new();
    crc.update(&content);
    if content.len() != e.size || crc.sum() != e.crc {
        bail!("{}: corrupt (size or CRC mismatch)", e.name);
    }
    Ok(content)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    /// A `.tar.gz` like CI builds: one top-level directory.
    pub fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, path, *data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    /// A zip archive; deflated when `deflate`, else stored.
    pub fn zip(files: &[(&str, &[u8])], deflate: bool) -> Vec<u8> {
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for (name, data) in files {
            let packed = if deflate {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            } else {
                data.to_vec()
            };
            let mut crc = flate2::Crc::new();
            crc.update(data);
            let method: u16 = if deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            let sizes = [crc.sum(), packed.len() as u32, data.len() as u32];
            out.extend(0x0403_4b50u32.to_le_bytes());
            out.extend([20, 0, 0, 0]);
            out.extend(method.to_le_bytes());
            out.extend([0; 4]);
            sizes.iter().for_each(|v| out.extend(v.to_le_bytes()));
            out.extend((name.len() as u16).to_le_bytes());
            out.extend([0, 0]);
            out.extend(name.as_bytes());
            out.extend(&packed);
            central.extend(0x0201_4b50u32.to_le_bytes());
            central.extend([20, 0, 20, 0, 0, 0]);
            central.extend(method.to_le_bytes());
            central.extend([0; 4]);
            sizes.iter().for_each(|v| central.extend(v.to_le_bytes()));
            central.extend((name.len() as u16).to_le_bytes());
            central.extend([0; 12]);
            central.extend(offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let at = out.len() as u32;
        out.extend(&central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0; 4]);
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((central.len() as u32).to_le_bytes());
        out.extend(at.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    #[test]
    fn archive_names() {
        let (v, t) = parse_name("corefarm-v0.2.0-x86_64-unknown-linux-musl.tar.gz").unwrap();
        assert_eq!((v.to_string(), t.as_str()), ("0.2.0".into(), "x86_64-unknown-linux-musl"));
        let (v, t) = parse_name("corefarm-1.0.0-rc.1-aarch64-unknown-linux-musl.tgz").unwrap();
        assert_eq!((v.to_string(), t.as_str()), ("1.0.0-rc.1".into(), "aarch64-unknown-linux-musl"));
        let (v, t) = parse_name("corefarm-0.3.0-x86_64-pc-windows-msvc.zip").unwrap();
        assert_eq!((v.to_string(), t.as_str()), ("0.3.0".into(), "x86_64-pc-windows-msvc"));
        for bad in [
            "corefarm-x86_64-unknown-linux-musl.tar.gz",
            "other-0.2.0-x86_64-unknown-linux-musl.tar.gz",
            "corefarm-0.2.0-x86_64.tar.gz",
            "corefarm-0.2.0-x86_64-unknown-linux-musl.deb",
        ] {
            assert!(parse_name(bad).is_none(), "{bad}");
        }
        assert!(is_archive("a.zip") && is_archive("a.tgz") && !is_archive("corefarm-helper"));
    }

    #[test]
    fn programs_by_name() {
        assert_eq!(program_of("corefarm-v1-x/corefarm-helper"), Some("corefarm-helper"));
        assert_eq!(program_of(r"dir\corefarmd.exe"), Some("corefarmd"));
        assert_eq!(program_of("corefarm-v1-x/README.md"), None);
        assert_eq!(program_of("corefarm-v1-x/"), None);
    }

    #[test]
    fn extracts_tar_gz() {
        let data = tar_gz(&[
            ("corefarm-v9.9.9-x86_64-unknown-linux-musl/corefarm-helper", b"helper"),
            ("corefarm-v9.9.9-x86_64-unknown-linux-musl/corefarmd", b"daemon"),
            ("corefarm-v9.9.9-x86_64-unknown-linux-musl/README.md", b"readme"),
        ]);
        let files = programs("corefarm-v9.9.9-x86_64-unknown-linux-musl.tar.gz", &data).unwrap();
        assert_eq!(files, [("corefarm-helper".into(), b"helper".to_vec()), ("corefarmd".into(), b"daemon".to_vec())]);
        let empty = tar_gz(&[("x/README.md", b"readme")]);
        assert!(programs("x.tar.gz", &empty).unwrap_err().to_string().contains("no corefarm programs"));
        assert!(programs("x.tar.gz", b"not gzip").is_err());
    }

    #[test]
    fn extracts_zip() {
        let big = vec![b'x'; 50_000];
        for deflate in [false, true] {
            let data = zip(
                &[("d/corefarm-helper.exe", &big), ("d/install-service.ps1", b"ps"), ("d/corefarmd.exe", b"d")],
                deflate,
            );
            let files = programs("a.zip", &data).unwrap();
            assert_eq!(files.len(), 2);
            assert_eq!(files[0], ("corefarm-helper.exe".into(), big.clone()));
            assert_eq!(files[1], ("corefarmd.exe".into(), b"d".to_vec()));
        }
        let mut corrupt = zip(&[("d/corefarmd.exe", b"daemon")], false);
        let i = corrupt.windows(6).position(|w| w == b"daemon").unwrap();
        corrupt[i] = b'X';
        assert!(programs("a.zip", &corrupt).unwrap_err().to_string().contains("corrupt"));
        assert!(programs("a.zip", b"PK nothing").is_err());
    }

    #[test]
    fn reads_checksum_lists() {
        let dir = std::env::temp_dir().join(format!("corefarm-sums-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SUMS), "AB12  ./corefarm-a.tar.gz\ncd34 *corefarm-b.zip\nef56  install.sh\n").unwrap();
        assert_eq!(listed_sum(&dir, "corefarm-a.tar.gz").as_deref(), Some("ab12"));
        assert_eq!(listed_sum(&dir, "corefarm-b.zip").as_deref(), Some("cd34"));
        assert_eq!(listed_sum(&dir, "install.sh").as_deref(), Some("ef56"));
        assert_eq!(listed_sum(&dir, "missing"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
