//! Dukungan arsip tar sebagai fitur tambahan: `.tar.gz`, `.tgz`, `.tar.xz`,
//! `.tar.zst`.
//!
//! Arsip tidak punya metadata seperti `.deb`, jadi DebInstaller menebak nama
//! dan versi dari nama berkas, lalu memilih salah satu dari dua tata letak:
//!
//! * **Sistem** — arsip sudah berisi `usr/`, `opt/`, `etc/`, atau `var/` di
//!   akar; isinya dipakai apa adanya setelah normalisasi path.
//! * **Portable** — arsip berisi satu direktori akar atau berkas lepas; isinya
//!   dipasang ke `/opt/<paket>/`, binari di `bin/` (dan di akar) ditautkan ke
//!   `/usr/bin`, dan berkas `.desktop` dipindahkan ke
//!   `/usr/share/applications`.
//!
//! Kedua jalur berakhir sebagai paket pacman, sehingga instalasi, pelacakan,
//! dan penghapusan memakai mekanisme yang sama dengan konversi `.deb`.

use crate::deb::{self, Compression};
use crate::error::{Error, Result};
use crate::mtree::{self, MtreeEntry, MtreeKind};
use crate::pkgbuild::{
    self, arch_package_name, extract_tar, pack_staging, render_pkginfo, BuildOptions, BuildResult,
    BuildStage, PathPlan, PkgInfoMeta,
};
use crate::security::SensitivePath;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Tata letak yang terdeteksi di dalam arsip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ArchiveLayout {
    /// Arsip sudah memakai tata letak sistem.
    System,
    /// Arsip portable; `root` adalah direktori akar yang dibuang.
    Portable { root: Option<String> },
}

impl ArchiveLayout {
    pub fn label(&self) -> &'static str {
        match self {
            ArchiveLayout::System => "sistem",
            ArchiveLayout::Portable { .. } => "portable",
        }
    }
}

/// Satu entri arsip, untuk ditampilkan di UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveEntry {
    pub path: String,
    pub kind: &'static str,
    pub size: u64,
    pub executable: bool,
}

/// Arsip tar yang sudah dianalisis.
#[derive(Debug, Clone)]
pub struct ArchivePackage {
    pub path: PathBuf,
    pub file_size: u64,
    pub sha256: String,
    /// Nama paket yang ditebak dari nama berkas (tanpa akhiran `-deb`).
    pub name: String,
    /// Versi yang ditebak; `1.0.0` bila tidak ada pola versi.
    pub version: String,
    pub layout: ArchiveLayout,
    pub entries: Vec<ArchiveEntry>,
    /// Deskripsi dari berkas `.desktop`, bila ada.
    pub description: Option<String>,
    /// Nama binari yang akan ditautkan ke `/usr/bin` (hanya portable).
    pub executables: Vec<String>,
    /// Berkas ikon (`.svg`/`.png`) di dalam arsip beserta ukurannya.
    icons: Vec<(String, u64)>,
    /// Nilai `Icon=` dari berkas `.desktop` di arsip, untuk memilih ikon.
    desktop_icon: Option<String>,
    compression: Compression,
}

impl ArchivePackage {
    /// Membuka arsip dan membaca seluruh daftar isinya. Arsip tar harus
    /// dibaca dua kali (deteksi lalu ekstraksi), jadi pembacaan di sini hanya
    /// untuk metadata dan validasi.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(Error::Other(format!("{} bukan file biasa", path.display())));
        }
        let compression = compression_for(&path)?;
        let sha256 = deb::hash_file(&path)?;

        let mut reader = decoder(&path, compression)?;
        let mut archive = tar::Archive::new(&mut reader);
        let mut paths: Vec<(String, &'static str, u64, bool)> = Vec::new();
        let mut desktop_candidates: Vec<(String, Vec<u8>)> = Vec::new();
        let mut icons: Vec<(String, u64)> = Vec::new();

        for entry in archive.entries()? {
            let mut entry = entry?;
            let header = entry.header();
            let kind = header.entry_type();
            let raw = entry.path()?.to_string_lossy().to_string();
            let trimmed = raw
                .trim_start_matches("./")
                .trim_start_matches('/')
                .to_string();
            if trimmed.is_empty() {
                continue;
            }
            let size = header.size().unwrap_or(0);
            let mode = header.mode().unwrap_or(0o644);
            let label = if kind.is_dir() {
                "dir"
            } else if kind.is_symlink() {
                "symlink"
            } else if kind.is_hard_link() {
                "hardlink"
            } else {
                "file"
            };
            let executable = kind.is_file() && mode & 0o111 != 0;
            if label == "file" && trimmed.ends_with(".desktop") && size < 64 * 1024 {
                let mut buf = Vec::new();
                let _ = entry.read_to_end(&mut buf);
                desktop_candidates.push((trimmed.clone(), buf));
            }
            let lower = trimmed.to_ascii_lowercase();
            if label == "file"
                && size > 0
                && size <= 2 * 1024 * 1024
                && (lower.ends_with(".png") || lower.ends_with(".svg"))
            {
                icons.push((trimmed.clone(), size));
            }
            paths.push((trimmed, label, size, executable));
        }

        if paths.is_empty() {
            return Err(Error::UnsupportedArchive(
                "arsip tidak berisi berkas".into(),
            ));
        }

        let layout = detect_layout(&paths);
        let executables = match &layout {
            ArchiveLayout::System => Vec::new(),
            ArchiveLayout::Portable { root } => detect_executables(&paths, root.as_deref()),
        };
        let description = desktop_candidates
            .iter()
            .find_map(|(_, bytes)| desktop_field(bytes, "Comment"));
        let desktop_icon = desktop_candidates
            .iter()
            .find_map(|(_, bytes)| desktop_field(bytes, "Icon"));

        let name = package_name_from_path(&path);
        let version = version_from_path(&path).unwrap_or_else(|| "1.0.0".to_string());

        Ok(Self {
            path,
            file_size: meta.len(),
            sha256,
            name,
            version,
            layout,
            entries: paths
                .into_iter()
                .map(|(path, kind, size, executable)| ArchiveEntry {
                    path,
                    kind,
                    size,
                    executable,
                })
                .collect(),
            description,
            executables,
            icons,
            desktop_icon,
            compression,
        })
    }

    /// Nama paket pacman yang disarankan.
    pub fn suggested_pkgname(&self) -> String {
        arch_package_name(&self.name)
    }

    /// Membangun paket pacman dari arsip.
    pub fn build(&self, options: &BuildOptions) -> Result<BuildResult> {
        self.build_with_progress(options, &mut |_| {})
    }

    pub fn build_with_progress(
        &self,
        options: &BuildOptions,
        progress: &mut dyn FnMut(BuildStage),
    ) -> Result<BuildResult> {
        let pkgname = options
            .package_name
            .clone()
            .unwrap_or_else(|| self.suggested_pkgname());
        let version = pkgbuild::convert_version(&self.version);
        let arch = pkgbuild::convert_arch("amd64");

        fs::create_dir_all(&options.staging_dir)?;
        fs::create_dir_all(&options.output_dir)?;

        let mut notes = Vec::new();
        let plan = match &self.layout {
            ArchiveLayout::System => {
                notes.push(
                    "arsip sudah memakai tata letak sistem; isi dipakai apa adanya".to_string(),
                );
                PathPlan::System
            }
            ArchiveLayout::Portable { root } => {
                notes.push(format!(
                    "arsip portable dipasang ke /opt/{pkgname} dengan tautan binari di /usr/bin"
                ));
                PathPlan::Portable {
                    root: root.clone(),
                    prefix: format!("opt/{pkgname}"),
                }
            }
        };

        let reader = decoder(&self.path, self.compression)?;
        let mut extraction = extract_tar(reader, &options.staging_dir, plan, &mut notes, progress)?;

        if !extraction.forbidden.is_empty() {
            let list = extraction
                .forbidden
                .iter()
                .map(|p| format!("{} ({})", p.path, p.reason))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(Error::Build(format!(
                "arsip menyentuh berkas sistem yang dilindungi: {list}"
            )));
        }

        if self.executables.is_empty() && matches!(self.layout, ArchiveLayout::Portable { .. }) {
            notes.push(
                "tidak ada binari yang bisa ditautkan ke /usr/bin; jalankan dari /opt secara manual"
                    .to_string(),
            );
        }

        let installed_size: u64 = extraction.entries.iter().map(|e| e.size).sum();
        let full_version = version.full();
        let archive_name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let xdata = vec![
            ("archive-name".to_string(), archive_name),
            ("archive-sha256".to_string(), self.sha256.clone()),
            (
                "archive-layout".to_string(),
                self.layout.label().to_string(),
            ),
        ];
        let dependencies: Vec<String> = Vec::new();
        let pkginfo = render_pkginfo(&PkgInfoMeta {
            pkgname: &pkgname,
            pkgver: &full_version,
            desc: self.description.as_deref().unwrap_or(""),
            url: "",
            arch: &arch,
            packager: &options.packager,
            dependencies: &dependencies,
            installed_size,
            xdata: &xdata,
        });

        let staging = &options.staging_dir;
        write_metadata(
            staging,
            ".PKGINFO",
            pkginfo.as_bytes(),
            &mut extraction.entries,
        )?;

        // Arsip portable sering membawa ikon di dalam direktorinya, tetapi
        // tidak memasangnya ke direktori tema ikon. Salin kandidat terbaik ke
        // hicolor dan arahkan entri .desktop ke ikon itu.
        let mut installed_icon: Option<String> = None;
        if matches!(self.layout, ArchiveLayout::Portable { .. }) {
            if let Some((icon_path, ext)) =
                pick_icon(&self.icons, self.desktop_icon.as_deref(), &pkgname)
            {
                if let Some(bytes) =
                    read_archive_member(&self.path, self.compression, &icon_path)?
                {
                    let (dir, extension) = if ext == "svg" {
                        ("scalable", "svg")
                    } else {
                        ("256x256", "png")
                    };
                    let rel = format!("usr/share/icons/hicolor/{dir}/apps/{pkgname}.{extension}");
                    if !extraction.entries.iter().any(|e| e.path == rel) {
                        ensure_parent_dir(staging, &rel)?;
                        write_metadata(staging, &rel, &bytes, &mut extraction.entries)?;
                        notes.push(format!("ikon aplikasi diambil dari `{icon_path}`"));
                    }
                    installed_icon = Some(pkgname.clone());

                    let desktops: Vec<String> = extraction
                        .entries
                        .iter()
                        .filter(|e| {
                            e.kind == MtreeKind::File
                                && e.path.starts_with("usr/share/applications/")
                                && e.path.ends_with(".desktop")
                        })
                        .map(|e| e.path.clone())
                        .collect();
                    for path in desktops {
                        let full = staging.join(&path);
                        if let Ok(content) = fs::read_to_string(&full) {
                            if let Some(updated) = set_desktop_icon(&content, &pkgname) {
                                rewrite_metadata(staging, &path, updated.as_bytes(), &mut extraction.entries)?;
                            }
                        }
                    }
                }
            }
        }

        // Arsip jarang menyertakan berkas .desktop, sehingga paketnya tidak
        // muncul di menu aplikasi. Bila tidak ada, buat satu entri untuk
        // binari GUI yang paling mungkin.
        if matches!(self.layout, ArchiveLayout::Portable { .. })
            && !extraction.entries.iter().any(|e| {
                e.path.starts_with("usr/share/applications/") && e.path.ends_with(".desktop")
            })
        {
            match desktop_executable(&self.executables) {
                Some(exec) => {
                    let workdir = format!("/opt/{pkgname}");
                    let desktop = render_desktop_entry(
                        &pkgname,
                        &exec,
                        self.description.as_deref(),
                        Some(&workdir),
                        installed_icon.as_deref(),
                    );
                    let path = format!("usr/share/applications/{pkgname}.desktop");
                    ensure_parent_dir(staging, &path)?;
                    write_metadata(staging, &path, desktop.as_bytes(), &mut extraction.entries)?;
                    notes.push(format!(
                        "berkas .desktop dibuat otomatis untuk `{exec}` agar muncul di menu aplikasi"
                    ));
                }
                None => notes.push(
                    "tidak ada binari GUI yang bisa dijadikan entri menu; jalankan dari terminal"
                        .to_string(),
                ),
            }
        }

        let mut mtree_buf = Vec::new();
        mtree::write_gzip(&extraction.entries, &mut mtree_buf)
            .map_err(|e| Error::Build(format!(".MTREE: {e}")))?;
        fs::write(staging.join(".MTREE"), &mtree_buf)?;

        // Berkas metadata pacman (`.PKGINFO`, `.INSTALL`) tidak dihitung
        // sebagai berkas paket agar angka sama dengan daftar isi.
        let file_count = extraction
            .entries
            .iter()
            .filter(|e| e.kind == MtreeKind::File && !e.path.starts_with('.'))
            .count();

        let file_name = format!("{pkgname}-{}-{arch}.pkg.tar.zst", version.full());
        let package_path = options.output_dir.join(&file_name);
        pack_staging(
            staging,
            &package_path,
            &extraction.entries,
            options.compression_level,
            options.compression_threads,
            progress,
        )?;

        Ok(BuildResult {
            package_path,
            pkgname,
            pkgver: version.pkgver,
            pkgrel: version.pkgrel,
            arch,
            installed_size,
            file_count,
            warnings: extraction.warnings,
            notes,
            install_script: None,
            dependencies,
        })
    }
}

fn write_metadata(
    staging: &Path,
    name: &str,
    content: &[u8],
    entries: &mut Vec<MtreeEntry>,
) -> Result<()> {
    use md5::Md5;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    let path = staging.join(name);
    fs::write(&path, content)?;
    let mode = 0o644;
    fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
    entries.push(MtreeEntry {
        path: name.to_string(),
        kind: MtreeKind::File,
        mode,
        size: content.len() as u64,
        time: crate::state::now_secs(),
        md5: Some(format!("{:x}", Md5::digest(content))),
        sha256: Some(format!("{:x}", Sha256::digest(content))),
        link: None,
    });
    Ok(())
}

/// Membaca isi satu anggota arsip berdasarkan path relatifnya.
fn read_archive_member(
    path: &Path,
    compression: Compression,
    wanted: &str,
) -> Result<Option<Vec<u8>>> {
    let reader = decoder(path, compression)?;
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw = entry.path()?.to_string_lossy().to_string();
        let trimmed = raw.trim_start_matches("./").trim_start_matches('/');
        if trimmed == wanted && entry.header().entry_type().is_file() {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(Some(buf));
        }
    }
    Ok(None)
}

/// Memilih ikon terbaik dari kandidat di arsip: utamakan yang namanya cocok
/// dengan aplikasi atau `Icon=` pada `.desktop`, berformat SVG/PNG.
fn pick_icon(
    icons: &[(String, u64)],
    desktop_icon: Option<&str>,
    pkgname: &str,
) -> Option<(String, &'static str)> {
    let base = pkgname.trim_end_matches("-deb").to_ascii_lowercase();
    let desktop_icon = desktop_icon
        .map(|s| s.trim().trim_matches('"').to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut best: Option<(i32, &str, &'static str)> = None;

    for (path, size) in icons {
        let lower = path.to_ascii_lowercase();
        let ext = if lower.ends_with(".svg") {
            "svg"
        } else if lower.ends_with(".png") {
            "png"
        } else {
            continue;
        };
        let file = lower.rsplit('/').next().unwrap_or(&lower);
        let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
        let mut score = if ext == "svg" { 40 } else { 35 };

        if !base.is_empty() && stem == base {
            score += 100;
        } else if !base.is_empty() && stem.contains(&base) {
            score += 60;
        }
        if desktop_icon.as_deref() == Some(stem) {
            score += 100;
        }
        if stem.contains("icon") || stem.contains("logo") {
            score += 35;
        }
        if lower.contains("/icons/") || lower.contains("/icon/") {
            score += 15;
        }
        if lower.contains("usage")
            || lower.contains("screenshot")
            || lower.contains("/theme/")
            || lower.contains("favicon")
        {
            score -= 40;
        }
        if lower.contains("/webui/") {
            score -= 10;
        }
        if ext == "png" {
            if (16..=1024 * 1024).contains(size) {
                score += 20;
            }
            if *size < 16 {
                score -= 30;
            }
        }
        if best.as_ref().is_none_or(|(current, ..)| score > *current) {
            best = Some((score, path.as_str(), ext));
        }
    }

    best.map(|(_, path, ext)| (path.to_string(), ext))
}

/// Mengganti atau menambahkan baris `Icon=` pada satu berkas `.desktop`.
fn set_desktop_icon(content: &str, icon: &str) -> Option<String> {
    let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
    let entry_start = lines.iter().position(|l| l.trim() == "[Desktop Entry]")?;
    let entry_end = lines
        .iter()
        .enumerate()
        .skip(entry_start + 1)
        .find(|(_, l)| l.trim_start().starts_with('['))
        .map(|(i, _)| i)
        .unwrap_or(lines.len());
    let mut replaced = false;
    for line in lines.iter_mut().take(entry_end).skip(entry_start + 1) {
        if line.trim_start().starts_with("Icon=") {
            *line = format!("Icon={icon}");
            replaced = true;
        }
    }
    if !replaced {
        let insert_at = lines
            .iter()
            .enumerate()
            .take(entry_end)
            .find(|(_, l)| l.trim_start().starts_with("Exec="))
            .map(|(i, _)| i + 1)
            .unwrap_or(entry_start + 1);
        lines.insert(insert_at, format!("Icon={icon}"));
    }
    let mut out = lines.join("\n");
    if content.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

/// Menimpa berkas yang sudah ada di staging dan memperbarui entri `.MTREE`.
fn rewrite_metadata(
    staging: &Path,
    name: &str,
    content: &[u8],
    entries: &mut [MtreeEntry],
) -> Result<()> {
    use md5::Md5;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    fs::write(staging.join(name), content)?;
    let mode = 0o644;
    fs::set_permissions(staging.join(name), fs::Permissions::from_mode(mode))?;
    if let Some(entry) = entries.iter_mut().find(|e| e.path == name) {
        entry.size = content.len() as u64;
        entry.mode = mode;
        entry.md5 = Some(format!("{:x}", Md5::digest(content)));
        entry.sha256 = Some(format!("{:x}", Sha256::digest(content)));
    }
    Ok(())
}

/// Kompresi berdasarkan nama berkas arsip.
pub fn compression_for(path: &Path) -> Result<Compression> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let compression = if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Compression::Gzip
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        Compression::Xz
    } else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
        Compression::Zstd
    } else if name.ends_with(".tar") {
        Compression::None
    } else {
        return Err(Error::UnsupportedArchive(format!(
            "`{}` bukan arsip tar yang didukung (gunakan .tar.gz, .tgz, .tar.xz, atau .tar.zst)",
            path.display()
        )));
    };
    Ok(compression)
}

fn decoder(path: &Path, compression: Compression) -> Result<Box<dyn Read>> {
    let file = fs::File::open(path)?;
    let reader = std::io::BufReader::new(file);
    Ok(match compression {
        Compression::None => Box::new(reader),
        Compression::Gzip => Box::new(flate2::read::GzDecoder::new(reader)),
        Compression::Xz => Box::new(xz2::read::XzDecoder::new(reader)),
        Compression::Zstd => Box::new(
            zstd::stream::read::Decoder::new(reader)
                .map_err(|e| Error::UnsupportedArchive(format!("zstd: {e}")))?,
        ),
    })
}

/// Apakah path terlihat seperti bagian dari tata letak sistem.
fn is_system_root(component: &str) -> bool {
    matches!(
        component,
        "usr" | "opt" | "etc" | "var" | "lib" | "bin" | "sbin"
    )
}

fn detect_layout(paths: &[(String, &'static str, u64, bool)]) -> ArchiveLayout {
    let roots: BTreeSet<&str> = paths
        .iter()
        .filter_map(|(path, ..)| path.split('/').next())
        .collect();

    if roots.iter().any(|root| is_system_root(root)) {
        return ArchiveLayout::System;
    }

    // Satu direktori akar membungkus seluruh arsip → portable dengan root.
    if roots.len() == 1 {
        let root = *roots.iter().next().expect("satu elemen");
        let all_inside = paths
            .iter()
            .all(|(path, ..)| path == root || path.starts_with(&format!("{root}/")));
        let root_is_dir = paths
            .iter()
            .any(|(path, kind, ..)| path == root && *kind == "dir");
        if all_inside && (root_is_dir || paths.iter().all(|(p, ..)| p.contains('/'))) {
            return ArchiveLayout::Portable {
                root: Some(root.to_string()),
            };
        }
    }

    ArchiveLayout::Portable { root: None }
}

/// Akhiran arsitektur yang lazim dipakai pada nama berkas binari.
const ARCH_SUFFIXES: &[(&str, &str)] = &[
    ("x86_64", "x86_64"),
    ("amd64", "x86_64"),
    ("aarch64", "aarch64"),
    ("arm64", "aarch64"),
    ("i386", "x86"),
    ("i686", "x86"),
    ("armhf", "arm"),
    ("armv7l", "arm"),
    ("riscv64", "riscv64"),
    ("mips64el", "mips64"),
    ("ppc64le", "powerpc64"),
];

/// Arsitektur binari yang tertulis pada nama berkas, mis.
/// `VentoyGUI.x86_64` → `x86_64`.
fn binary_arch(name: &str) -> Option<&'static str> {
    let (_, suffix) = name.rsplit_once('.')?;
    ARCH_SUFFIXES
        .iter()
        .find(|(tag, _)| tag.eq_ignore_ascii_case(suffix))
        .map(|(_, arch)| *arch)
}

/// Apakah binari ini ditujukan untuk arsitektur lain, sehingga tidak layak
/// ditautkan. Arsip sering membawa beberapa varian arsitektur sekaligus.
pub(crate) fn is_foreign_arch(name: &str) -> bool {
    match binary_arch(name) {
        Some(arch) => arch != std::env::consts::ARCH,
        None => false,
    }
}

/// Binari yang layak ditautkan ke `/usr/bin`: berkas executable di `bin/`
/// atau di akar arsip (setelah root dibuang).
fn detect_executables(
    paths: &[(String, &'static str, u64, bool)],
    root: Option<&str>,
) -> Vec<String> {
    let mut names: Vec<String> = paths
        .iter()
        .filter(|(_, kind, _, executable)| *kind == "file" && *executable)
        .filter_map(|(path, ..)| {
            let stripped = match root {
                Some(root) => path.strip_prefix(&format!("{root}/"))?,
                None => path.as_str(),
            };
            let in_bin = stripped.starts_with("bin/");
            let at_root = !stripped.contains('/');
            if !(in_bin || at_root) {
                return None;
            }
            let name = stripped.rsplit('/').next()?.to_string();
            // Varian untuk arsitektur lain dilewati agar /usr/bin tidak
            // dipenuhi tautan yang tidak bisa dijalankan.
            if is_foreign_arch(&name) {
                return None;
            }
            Some(name)
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Nama paket dari nama berkas: `myapp-1.2.3-linux-x64.tar.gz` → `myapp`.
pub fn package_name_from_path(path: &Path) -> String {
    let stem = strip_archive_suffix(
        &path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    let mut parts = stem.split(['-', '_']);
    let head = parts.next().unwrap_or(&stem).to_string();
    // Buang bagian setelah segmen pertama yang mengandung angka, karena
    // biasanya itu versi atau arsitektur.
    let mut name = head;
    for part in parts {
        if part.chars().any(|c| c.is_ascii_digit()) {
            break;
        }
        name.push('-');
        name.push_str(part);
    }
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('-').to_string();
    if sanitized.is_empty() {
        "archive".to_string()
    } else {
        sanitized
    }
}

/// Versi dari nama berkas: `myapp-1.2.3-linux-x64.tar.gz` → `1.2.3`,
/// `rustyard-v0.38.5-x86_64.tar.gz` → `0.38.5`.
pub fn version_from_path(path: &Path) -> Option<String> {
    let stem = strip_archive_suffix(
        &path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    let candidate = stem.split(['-', '_']).find_map(|part| {
        let trimmed = part.strip_prefix(['v', 'V']).unwrap_or(part);
        let mut chars = trimmed.chars();
        let starts_with_digit =
            matches!(chars.next(), Some(c) if c.is_ascii_digit()) && trimmed.contains('.');
        starts_with_digit.then_some(trimmed)
    })?;
    let cleaned: String = candidate
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '_' | '+'))
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn strip_archive_suffix(name: &str) -> String {
    let lower = name.to_lowercase();
    for suffix in [
        ".tar.gz", ".tar.xz", ".tar.zst", ".tgz", ".txz", ".tzst", ".tar",
    ] {
        if lower.ends_with(suffix) {
            return name[..name.len() - suffix.len()].to_string();
        }
    }
    name.to_string()
}

/// Membaca satu field dari berkas `.desktop`.
fn desktop_field(content: &[u8], key: &str) -> Option<String> {
    let text = String::from_utf8_lossy(content);
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            if name.trim() == key {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

/// Ringkasan peringatan untuk UI.
pub fn warning_count(warnings: &[SensitivePath]) -> usize {
    warnings.len()
}

/// Membuat direktori induk untuk path relatif di dalam staging.
fn ensure_parent_dir(staging: &Path, rel: &str) -> Result<()> {
    if let Some((parent, _)) = rel.rsplit_once('/') {
        fs::create_dir_all(staging.join(parent))?;
    }
    Ok(())
}

/// Memilih binari untuk entri menu: utamakan nama yang mengandung `gui`,
/// hindari skrip shell bila ada binari asli.
pub fn desktop_executable(executables: &[String]) -> Option<String> {
    let is_script = |name: &str| name.ends_with(".sh") || name.ends_with(".py");
    executables
        .iter()
        .find(|name| name.to_lowercase().contains("gui") && !is_script(name))
        .or_else(|| executables.iter().find(|name| !is_script(name)))
        .or_else(|| executables.first())
        .cloned()
}

/// Merender isi berkas `.desktop` minimal untuk arsip tanpa entri menu.
///
/// `workdir` diisi karena banyak aplikasi portable memuat berkas pendukung
/// lewat path relatif (`./tool/...`), sehingga peluncur harus dijalankan dari
/// direktorinya.
fn render_desktop_entry(
    pkgname: &str,
    exec: &str,
    comment: Option<&str>,
    workdir: Option<&str>,
    icon: Option<&str>,
) -> String {
    let mut display = pkgname.trim_end_matches("-deb").replace(['-', '_'], " ");
    if let Some(first) = display.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    let terminal = exec.ends_with(".sh") || exec.ends_with(".py");
    let comment = comment.unwrap_or("Installed from a tar archive by DebInstaller");
    let path_line = workdir
        .map(|dir| format!("Path={dir}\n"))
        .unwrap_or_default();
    let icon = icon.unwrap_or("application-x-executable");
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name={display}\n\
Comment={comment}\n\
Exec={exec}\n\
{path_line}\
Icon={icon}\n\
Terminal={terminal}\n\
Categories=Utility;\n\
X-DebInstaller-Generated=true\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_name_and_version_from_filename() {
        let p = Path::new("omniget-1.0.1-linux-x64.tar.gz");
        assert_eq!(package_name_from_path(p), "omniget");
        assert_eq!(version_from_path(p).as_deref(), Some("1.0.1"));

        let p = Path::new("MyApp_2.3.0_amd64.tar.xz");
        assert_eq!(package_name_from_path(p), "myapp");
        assert_eq!(version_from_path(p).as_deref(), Some("2.3.0"));
    }

    #[test]
    fn parses_v_prefixed_version_from_filename() {
        let p = Path::new("rustyard-v0.38.5-x86_64-unknown-linux-gnu.tar.gz");
        assert_eq!(package_name_from_path(p), "rustyard");
        assert_eq!(version_from_path(p).as_deref(), Some("0.38.5"));

        let p = Path::new("Ghost-Downloader-v4.6.1-Linux-x86_64.tar.xz");
        assert_eq!(package_name_from_path(p), "ghost-downloader");
        assert_eq!(version_from_path(p).as_deref(), Some("4.6.1"));
    }

    #[test]
    fn handles_archive_without_version() {
        let p = Path::new("tool.tar.zst");
        assert_eq!(package_name_from_path(p), "tool");
        assert_eq!(version_from_path(p), None);
    }

    #[test]
    fn detects_system_layout() {
        let entries = vec![
            ("usr/bin/app".to_string(), "file", 10, true),
            ("usr/share/doc/app/README".to_string(), "file", 10, false),
        ];
        assert_eq!(detect_layout(&entries), ArchiveLayout::System);
    }

    #[test]
    fn detects_portable_layout_with_root() {
        let entries = vec![
            ("myapp".to_string(), "dir", 0, false),
            ("myapp/bin/myapp".to_string(), "file", 10, true),
            ("myapp/README.md".to_string(), "file", 10, false),
        ];
        assert_eq!(
            detect_layout(&entries),
            ArchiveLayout::Portable {
                root: Some("myapp".to_string())
            }
        );
    }

    #[test]
    fn detects_flat_portable_layout() {
        let entries = vec![
            ("tool".to_string(), "file", 10, true),
            ("LICENSE".to_string(), "file", 10, false),
        ];
        assert_eq!(
            detect_layout(&entries),
            ArchiveLayout::Portable { root: None }
        );
    }

    #[test]
    fn finds_executables_inside_root() {
        let entries = vec![
            ("app".to_string(), "dir", 0, false),
            ("app/bin/run".to_string(), "file", 10, true),
            ("app/bin/helper".to_string(), "file", 10, true),
            ("app/lib/libx.so".to_string(), "file", 10, true),
            ("app/README.md".to_string(), "file", 10, false),
        ];
        assert_eq!(
            detect_executables(&entries, Some("app")),
            vec!["helper".to_string(), "run".to_string()]
        );
    }

    #[test]
    fn reads_desktop_comment() {
        let content = b"[Desktop Entry]\nType=Application\nName=App\nComment=Does a thing\n";
        assert_eq!(
            desktop_field(content, "Comment").as_deref(),
            Some("Does a thing")
        );
        assert_eq!(desktop_field(content, "Name").as_deref(), Some("App"));
        assert_eq!(desktop_field(content, "Icon"), None);
    }

    #[test]
    fn skips_binaries_for_other_architectures() {
        let entries = vec![
            ("app".to_string(), "dir", 0, false),
            ("app/VentoyGUI.x86_64".to_string(), "file", 10, true),
            ("app/VentoyGUI.aarch64".to_string(), "file", 10, true),
            ("app/VentoyGUI.i386".to_string(), "file", 10, true),
            ("app/Ventoy2Disk.sh".to_string(), "file", 10, true),
        ];
        let names = detect_executables(&entries, Some("app"));
        // Hanya varian yang cocok dengan host (x86_64 pada mesin uji) plus skrip.
        assert!(names.contains(&"Ventoy2Disk.sh".to_string()));
        if std::env::consts::ARCH == "x86_64" {
            assert!(names.contains(&"VentoyGUI.x86_64".to_string()));
            assert!(!names.contains(&"VentoyGUI.aarch64".to_string()));
            assert!(!names.contains(&"VentoyGUI.i386".to_string()));
        }
    }

    #[test]
    fn picks_gui_binary_for_desktop_entry() {
        let executables = vec![
            "CreatePersistentImg.sh".to_string(),
            "Ventoy2Disk.sh".to_string(),
            "VentoyGUI.x86_64".to_string(),
        ];
        assert_eq!(
            desktop_executable(&executables).as_deref(),
            Some("VentoyGUI.x86_64")
        );

        // Tanpa nama bergaya GUI, binari non-skrip tetap dipilih.
        let executables = vec!["run.sh".to_string(), "app".to_string()];
        assert_eq!(desktop_executable(&executables).as_deref(), Some("app"));

        // Hanya skrip: pakai yang pertama, dan entri menandai Terminal=true.
        let executables = vec!["tool.sh".to_string()];
        assert_eq!(desktop_executable(&executables).as_deref(), Some("tool.sh"));
        assert!(render_desktop_entry("tool-deb", "tool.sh", None, None, None).contains("Terminal=true"));

        assert_eq!(desktop_executable(&[]), None);
    }

    #[test]
    fn renders_desktop_entry_with_readable_name() {
        let entry = render_desktop_entry(
            "my-app-deb",
            "my-app",
            Some("Does things"),
            Some("/opt/my-app-deb"),
            Some("my-app-deb"),
        );
        assert!(entry.contains("Name=My app\n"));
        assert!(entry.contains("Exec=my-app\n"));
        assert!(entry.contains("Comment=Does things\n"));
        assert!(entry.contains("Path=/opt/my-app-deb\n"));
        assert!(entry.contains("Icon=my-app-deb\n"));
        assert!(entry.contains("Terminal=false\n"));
        assert!(entry.contains("X-DebInstaller-Generated=true\n"));

        // Tanpa workdir, kunci Path tidak ditulis; tanpa ikon, pakai ikon umum.
        let entry = render_desktop_entry("x-deb", "x", None, None, None);
        assert!(!entry.contains("Path="));
        assert!(entry.contains("Icon=application-x-executable\n"));
    }

    #[test]
    fn picks_best_icon_and_updates_desktop_entry() {
        let icons = vec![
            ("app/theme/menu.png".to_string(), 1200),
            ("app/assets/usage.png".to_string(), 20_000),
            ("app/assets/satty.svg".to_string(), 4000),
            ("app/WebUI/static/img/VentoyLogo.png".to_string(), 30_000),
        ];
        assert_eq!(
            pick_icon(&icons, Some("satty"), "satty-deb"),
            Some(("app/assets/satty.svg".to_string(), "svg"))
        );
        assert_eq!(
            pick_icon(&icons[3..], None, "ventoy-deb"),
            Some(("app/WebUI/static/img/VentoyLogo.png".to_string(), "png"))
        );
        assert_eq!(pick_icon(&[], None, "rustyard-deb"), None);

        let desktop = "[Desktop Entry]\nType=Application\nName=App\nIcon=old\nExec=app\n";
        let updated = set_desktop_icon(desktop, "app-deb").unwrap();
        assert!(updated.contains("Icon=app-deb\n"));
        assert!(!updated.contains("Icon=old"));

        let desktop = "[Desktop Entry]\nType=Application\nName=App\nExec=app\n";
        let updated = set_desktop_icon(desktop, "app-deb").unwrap();
        assert!(updated.contains("Icon=app-deb\n"));
    }

    #[test]
    fn build_installs_archive_icon_and_updates_desktop_entry() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("demo-v1.2.3-linux-x64.tar.gz");
        {
            use std::io::Write as _;
            let file = fs::File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let mut add = |path: &str, bytes: &[u8], mode: u32| {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(mode);
                header.set_cksum();
                builder.append_data(&mut header, path, bytes).unwrap();
            };
            add("demo/demo", b"#!/bin/sh\n", 0o755);
            add(
                "demo/demo.desktop",
                b"[Desktop Entry]\nType=Application\nName=Demo\nIcon=demo\nExec=demo\n",
                0o644,
            );
            add("demo/assets/demo.svg", b"<svg/>", 0o644);
            builder.into_inner().unwrap().finish().unwrap();
        }

        let staging = dir.path().join("staging");
        let output = dir.path().join("out");
        let pkg = ArchivePackage::open(&archive_path).unwrap();
        let mut options = BuildOptions::new(&staging, &output);
        options.compression_level = 1;
        pkg.build(&options).unwrap();

        let icon = staging.join("usr/share/icons/hicolor/scalable/apps/demo-deb.svg");
        assert!(icon.is_file());
        let desktop =
            fs::read_to_string(staging.join("usr/share/applications/demo.desktop")).unwrap();
        assert!(desktop.contains("Icon=demo-deb\n"));
    }

    #[test]
    fn rejects_unsupported_extension() {
        assert!(compression_for(Path::new("x.zip")).is_err());
        assert_eq!(
            compression_for(Path::new("x.tgz")).unwrap(),
            Compression::Gzip
        );
    }
}
