//! Logika murni untuk pembaruan paket: perbandingan versi yang toleran dan
//! pemilihan aset rilis yang cocok dengan sistem ini.

use semver::Version;
use serde::Deserialize;

/// Aset yang dilampirkan pada rilis GitHub.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

/// Menguraikan versi dengan toleran. Versi paket nyata jarang semver murni:
/// `1.2`, `2024.05`, `1:2.0.1-3`, `v1.0.1`.
///
/// Epoch (`1:`) dan revisi Debian (`-3`) dibuang, sisa komponen numerik
/// dipadatkan menjadi tiga bagian. Akhiran non-numerik pada bagian
/// (`1.0.0rc1`) memotong bagian itu.
pub fn parse_loose_version(raw: &str) -> Option<Version> {
    let mut s = raw.trim().trim_start_matches(['v', 'V']);
    if let Some((epoch, rest)) = s.split_once(':') {
        if epoch.chars().all(|c| c.is_ascii_digit()) {
            s = rest;
        }
    }
    // Versi pra-rilis semver sungguhan (`1.0.0-beta.1`) dipertahankan; revisi
    // Debian (`-1`, `-1ubuntu2`) tidak.
    if let Ok(version) = Version::parse(s) {
        let debian_revision = !version.pre.is_empty()
            && version
                .pre
                .as_str()
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit());
        if !debian_revision {
            return Some(version);
        }
    }
    let core = s.split(['-', '+', '~']).next()?;
    let mut parts = [0u64; 3];
    let mut seen = 0;
    for (i, piece) in core.split('.').enumerate() {
        let digits: String = piece.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        if i < 3 {
            parts[i] = digits.parse().ok()?;
            seen += 1;
        }
        if digits.len() != piece.len() {
            break;
        }
    }
    (seen > 0).then(|| Version::new(parts[0], parts[1], parts[2]))
}

/// `latest` lebih baru dari `current`. Versi yang tak bisa diuraikan
/// dianggap tidak ada update, bukan error.
pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_loose_version(current), parse_loose_version(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// Jenis sumber yang dipakai paket terpasang saat ini.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Deb,
    Archive,
}

impl SourceKind {
    pub fn from_path(path: &str) -> Self {
        if path.to_lowercase().ends_with(".deb") {
            Self::Deb
        } else {
            Self::Archive
        }
    }
}

const FOREIGN_OS: &[&str] = &[
    "windows", "win32", "win64", "macos", "darwin", "osx", "android", "freebsd",
];

const FOREIGN_FORMAT: &[&str] = &[".rpm", ".apk", ".msi", ".exe", ".dmg", ".appimage", ".zip"];

/// Penanda arsitektur yang muncul di nama aset → arsitektur Rust.
const ARCH_TAGS: &[(&str, &str)] = &[
    ("x64", "x86_64"),
    ("amd64", "x86_64"),
    ("aarch64", "aarch64"),
    ("arm64", "aarch64"),
    ("armv7", "arm"),
    ("armhf", "arm"),
    ("i386", "x86"),
    ("i686", "x86"),
    ("riscv64", "riscv64"),
];

fn tokens(name: &str) -> Vec<String> {
    // `x86_64` dan `x86-64` jangan terpecah menjadi `x86` + `64`.
    name.to_lowercase()
        .replace("x86_64", "x64")
        .replace("x86-64", "x64")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// Skor kecocokan aset; `None` bila tidak layak dipasang di sistem ini.
fn score(name: &str, previous: SourceKind, host_arch: &str, installable: bool) -> Option<i32> {
    let lower = name.to_lowercase();
    if !installable
        || FOREIGN_FORMAT.iter().any(|ext| lower.ends_with(ext))
        || lower.ends_with(".sha256")
        || lower.ends_with(".sig")
    {
        return None;
    }
    let toks = tokens(name);
    if toks.iter().any(|t| FOREIGN_OS.contains(&t.as_str())) {
        return None;
    }

    let mut score = 0;
    for token in &toks {
        if let Some((_, arch)) = ARCH_TAGS.iter().find(|(tag, _)| tag == token) {
            if *arch != host_arch {
                return None;
            }
            score += 20;
        }
    }
    if toks.iter().any(|t| t == "linux") {
        score += 5;
    }
    let kind = SourceKind::from_path(name);
    if kind == previous {
        score += 10;
    }
    if kind == SourceKind::Deb {
        score += 2;
    }
    Some(score)
}

/// Memilih aset terbaik dari rilis untuk menggantikan paket terpasang.
/// `is_installable` memutuskan apakah ekstensi aset bisa dibuka aplikasi.
pub fn pick_asset<'a>(
    assets: &'a [ReleaseAsset],
    previous: SourceKind,
    host_arch: &str,
    is_installable: impl Fn(&str) -> bool,
) -> Option<&'a ReleaseAsset> {
    assets
        .iter()
        .filter_map(|asset| {
            score(&asset.name, previous, host_arch, is_installable(&asset.name))
                .map(|s| (s, asset))
        })
        .max_by_key(|(s, _)| *s)
        .map(|(_, asset)| asset)
}

/// Hanya unduh dari GitHub lewat HTTPS. `browser_download_url` selalu di
/// `github.com`; pengalihan ke CDN ditangani klien HTTP.
pub fn is_trusted_download_url(url: &str) -> bool {
    url.starts_with("https://github.com/")
}

/// Nama berkas aman dari nama aset: tanpa direktori dan tanpa awalan titik.
pub fn safe_file_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next()?.trim_start_matches('.');
    (!base.is_empty()).then(|| base.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> ReleaseAsset {
        ReleaseAsset {
            name: name.to_string(),
            browser_download_url: format!("https://github.com/o/r/releases/download/v1/{name}"),
            size: 1,
        }
    }

    fn installable(name: &str) -> bool {
        let l = name.to_lowercase();
        l.ends_with(".deb") || l.ends_with(".tar.gz") || l.ends_with(".tar.xz") || l.ends_with(".tar.zst")
    }

    #[test]
    fn loose_version_accepts_short_and_debian_forms() {
        assert_eq!(parse_loose_version("1.2"), Some(Version::new(1, 2, 0)));
        assert_eq!(parse_loose_version("v1.0.1"), Some(Version::new(1, 0, 1)));
        assert_eq!(parse_loose_version("1:2.0.1-3"), Some(Version::new(2, 0, 1)));
        assert_eq!(parse_loose_version("1.0.1-1ubuntu2"), Some(Version::new(1, 0, 1)));
        assert_eq!(parse_loose_version("2024.05"), Some(Version::new(2024, 5, 0)));
        assert_eq!(parse_loose_version("1.0.0rc1"), Some(Version::new(1, 0, 0)));
        assert_eq!(parse_loose_version("nightly"), None);
    }

    #[test]
    fn debian_revision_is_not_a_prerelease() {
        // `1.0.1-1` (versi .deb) tidak boleh lebih kecil dari rilis `1.0.1`.
        assert!(!is_newer("1.0.1-1", "v1.0.1"));
        assert!(is_newer("1.0.1-1", "v1.0.2"));
    }

    #[test]
    fn real_semver_prerelease_stays_older() {
        assert!(is_newer("1.0.0-beta.1", "1.0.0"));
    }

    #[test]
    fn unparsable_versions_never_report_update() {
        assert!(!is_newer("nightly", "1.0.0"));
        assert!(!is_newer("1.0.0", "latest"));
    }

    #[test]
    fn picks_matching_arch_and_rejects_foreign() {
        let assets = vec![
            asset("app_1.2.0_arm64.deb"),
            asset("app_1.2.0_amd64.deb"),
            asset("app-1.2.0-windows-x64.zip"),
            asset("app-1.2.0.sha256"),
        ];
        let picked = pick_asset(&assets, SourceKind::Deb, "x86_64", installable).unwrap();
        assert_eq!(picked.name, "app_1.2.0_amd64.deb");
    }

    #[test]
    fn prefers_previous_source_kind() {
        let assets = vec![
            asset("app_1.2.0_amd64.deb"),
            asset("app-1.2.0-linux-x64.tar.gz"),
        ];
        let from_archive = pick_asset(&assets, SourceKind::Archive, "x86_64", installable).unwrap();
        assert_eq!(from_archive.name, "app-1.2.0-linux-x64.tar.gz");
        let from_deb = pick_asset(&assets, SourceKind::Deb, "x86_64", installable).unwrap();
        assert_eq!(from_deb.name, "app_1.2.0_amd64.deb");
    }

    #[test]
    fn no_installable_asset_returns_none() {
        let assets = vec![asset("app-1.2.0.AppImage"), asset("app-1.2.0.rpm")];
        assert!(pick_asset(&assets, SourceKind::Deb, "x86_64", installable).is_none());
    }

    #[test]
    fn x86_64_spelled_with_underscore_is_recognised() {
        let assets = vec![asset("app-1.0-linux-x86_64.tar.gz"), asset("app-1.0-linux-aarch64.tar.gz")];
        let picked = pick_asset(&assets, SourceKind::Archive, "x86_64", installable).unwrap();
        assert_eq!(picked.name, "app-1.0-linux-x86_64.tar.gz");
    }

    #[test]
    fn picks_deb_from_a_realistic_multi_platform_release() {
        let assets: Vec<_> = [
            "bat-musl_0.24.0_amd64.deb",
            "bat-musl_0.24.0_arm64.deb",
            "bat-musl_0.24.0_i686.deb",
            "bat-v0.24.0-x86_64-unknown-linux-gnu.tar.gz",
            "bat-v0.24.0-aarch64-apple-darwin.tar.gz",
            "bat-v0.24.0-x86_64-pc-windows-msvc.zip",
            "bat-v0.24.0-arm-unknown-linux-gnueabihf.tar.gz",
        ]
        .iter()
        .map(|n| asset(n))
        .collect();
        let picked = pick_asset(&assets, SourceKind::Deb, "x86_64", installable).unwrap();
        assert_eq!(picked.name, "bat-musl_0.24.0_amd64.deb");
        let aarch = pick_asset(&assets, SourceKind::Deb, "aarch64", installable).unwrap();
        assert_eq!(aarch.name, "bat-musl_0.24.0_arm64.deb");
    }

    #[test]
    fn download_url_must_be_github_https() {
        assert!(is_trusted_download_url("https://github.com/o/r/releases/download/v1/a.deb"));
        assert!(!is_trusted_download_url("http://github.com/o/r/a.deb"));
        assert!(!is_trusted_download_url("https://evil.example/a.deb"));
        assert!(!is_trusted_download_url("https://github.com.evil.example/a.deb"));
    }

    #[test]
    fn safe_file_name_strips_directories() {
        assert_eq!(safe_file_name("../../etc/x.deb").as_deref(), Some("x.deb"));
        assert_eq!(safe_file_name(".hidden.deb").as_deref(), Some("hidden.deb"));
        assert_eq!(safe_file_name("..").as_deref(), None);
    }
}
