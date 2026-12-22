//! Backend Tauri: menjembatani UI dengan `deb-installer-core`.

use deb_installer_core::archive::{self, ArchiveLayout, ArchivePackage};
use deb_installer_core::deb::{DebPackage, FileKind};
use deb_installer_core::deps::{
    Alternative, DepMapper, DepResolution, DepStatus, MappingTable, SystemPacman,
};
use deb_installer_core::install::{InstallOutcome, PacmanInstaller};
use deb_installer_core::launch::{discover as discover_launcher, launch as launch_application};
use deb_installer_core::pkgbuild::{self, BuildOptions, BuildResult, BuildStage, PackageBuilder};
use deb_installer_core::scripts::{self, Risk, ScriptReport};
use deb_installer_core::security::SensitivePath;
use deb_installer_core::state::{self, History, InstallRecord};
use deb_installer_core::LaunchTarget as DebLaunchTarget;
use deb_installer_core::{normalize, security};
use reqwest::header::{ACCEPT, USER_AGENT as REQUEST_USER_AGENT};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

mod update;
use tauri::{AppHandle, Emitter, Manager};

const USER_AGENT: &str = "DebInstaller/0.1.0";

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_url: Option<String>,
    pub release_name: Option<String>,
    pub released_at: Option<String>,
    pub update_available: bool,
    pub error: Option<String>,
}

const MAX_ENTRIES: usize = 5000;

/// Ringkasan satu berkas di dalam paket, untuk tabel UI.
#[derive(Debug, Clone, Serialize)]
pub struct EntryView {
    pub path: String,
    pub original: String,
    pub kind: &'static str,
    pub size: u64,
    pub link_target: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DepSummary {
    pub total: usize,
    pub installed: usize,
    pub available: usize,
    pub aur: usize,
    pub missing: usize,
    pub ignored: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Analysis {
    pub path: String,
    pub package: String,
    pub version: String,
    pub arch: String,
    pub arch_mapped: String,
    pub suggested_pkgname: String,
    pub description: String,
    pub maintainer: String,
    pub homepage: String,
    pub file_size: u64,
    pub installed_size: u64,
    pub sha256: String,
    pub data_member: String,
    pub file_count: usize,
    pub entries: Vec<EntryView>,
    pub entries_truncated: bool,
    pub sensitive: Vec<SensitivePath>,
    pub deps: Vec<DepResolution>,
    pub dep_summary: DepSummary,
    pub scripts: ScriptReport,
    pub install_script: Option<String>,
    pub max_risk: Risk,
    pub alternatives: Vec<Alternative>,
    /// Konversi ditolak karena menyentuh path sistem yang dilindungi.
    pub blocked: bool,
    /// `deb` atau `archive`. Arsip adalah fitur tambahan.
    pub kind: &'static str,
    /// Tata letak arsip; `None` untuk `.deb`.
    pub layout: Option<ArchiveLayout>,
    /// Binari yang akan ditautkan ke /usr/bin (arsip portable).
    pub executables: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub stage: String,
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BuildRequest {
    pub path: String,
    /// Direktori keluaran; `None` = direktori cache aplikasi.
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default = "default_true")]
    pub include_install_script: bool,
    /// Level zstd. Bawaan 10: pada payload 295 MB, level 10 ≈ 3 detik untuk
    /// 118 MB, sedangkan level 19 ≈ 20 detik untuk 107 MB.
    #[serde(default = "default_level")]
    pub compression_level: i32,
    /// Tunda staging biar tersedia untuk inspeksi manual.
    #[serde(default)]
    pub keep_staging: bool,
    /// URL sumber .deb (untuk deteksi update nanti).
    #[serde(default)]
    pub source_url: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_level() -> i32 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// `en` (bawaan) atau `id`.
    #[serde(default = "default_language")]
    pub language: String,
    /// `system`, `light`, atau `dark`.
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Direktori keluaran paket hasil konversi.
    #[serde(default)]
    pub output_dir: Option<String>,
    /// Simpan `.pkg.tar.zst` setelah instalasi berhasil.
    #[serde(default = "default_true")]
    pub keep_packages: bool,
    /// Query AUR saat menganalisis dependensi.
    #[serde(default = "default_true")]
    pub check_aur: bool,
    /// Isi `mapping.toml` tambahan milik pengguna.
    #[serde(default)]
    pub custom_mapping: String,
    /// URL repositori GitHub untuk pemeriksaan update (opsional).
    #[serde(default)]
    pub repository_url: Option<String>,
    /// Token GitHub pribadi (opsional). Bila diisi, request ke GitHub API
    /// menggunakan autentikasi Bearer, sehingga rate limit lebih tinggi dan
    /// tidak diblokir dengan 403 seperti request tanpa autentikasi.
    #[serde(default)]
    pub github_token: Option<String>,
}

fn default_language() -> String {
    "en".to_string()
}

fn default_theme() -> String {
    "system".to_string()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: default_language(),
            theme: default_theme(),
            output_dir: None,
            keep_packages: true,
            check_aur: true,
            custom_mapping: String::new(),
            repository_url: None,
            github_token: None,
        }
    }
}

fn settings_path() -> PathBuf {
    state::data_dir().join("settings.json")
}

fn load_settings_inner() -> Settings {
    std::fs::read(settings_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn mapping_table(settings: &Settings) -> deb_installer_core::Result<MappingTable> {
    let base = MappingTable::builtin();
    if settings.custom_mapping.trim().is_empty() {
        Ok(base)
    } else {
        Ok(base.merged_with(&MappingTable::from_toml(&settings.custom_mapping)?))
    }
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn kind_label(kind: FileKind) -> &'static str {
    match kind {
        FileKind::File => "file",
        FileKind::Directory => "dir",
        FileKind::Symlink => "symlink",
        FileKind::Hardlink => "hardlink",
    }
}

fn analyze_inner(path: &Path, settings: &Settings) -> Result<Analysis, String> {
    if archive::compression_for(path).is_ok() {
        return analyze_archive(path);
    }
    let deb = DebPackage::open(path).map_err(err)?;
    let entries = deb.data_entries().map_err(err)?;

    let mut views = Vec::with_capacity(entries.len().min(MAX_ENTRIES));
    let mut sensitive = Vec::new();
    let mut forbidden = false;
    let mut installed_size = 0u64;
    let mut file_count = 0usize;

    for entry in &entries {
        if entry.kind == FileKind::File {
            installed_size += entry.size;
            file_count += 1;
        }
        let normalized = normalize::normalize_path(&entry.path);
        if let Some(hit) = security::check_path(&normalized) {
            if hit.level == security::Sensitivity::Forbidden {
                forbidden = true;
            }
            sensitive.push(hit);
        }
        if views.len() < MAX_ENTRIES {
            views.push(EntryView {
                path: normalized,
                original: entry.path.clone(),
                kind: kind_label(entry.kind),
                size: entry.size,
                link_target: entry.link_target.clone(),
            });
        }
    }

    let table = mapping_table(settings).map_err(err)?;
    let mut mapper = DepMapper::new(table, SystemPacman::new());
    mapper.allow_network = settings.check_aur;

    let relationships: Vec<_> = deb
        .control
        .pre_depends()
        .into_iter()
        .chain(deb.control.depends())
        .collect();
    let deps = mapper.resolve_all(&relationships);

    let mut summary = DepSummary {
        total: deps.len(),
        ..DepSummary::default()
    };
    for dep in &deps {
        match dep.status {
            DepStatus::Installed => summary.installed += 1,
            DepStatus::Available => summary.available += 1,
            DepStatus::AurOnly => summary.aur += 1,
            DepStatus::Missing => summary.missing += 1,
            DepStatus::Ignored => summary.ignored += 1,
        }
    }

    let package = deb.control.package().map_err(err)?.to_string();
    let alternatives = mapper.suggest_alternatives(&package);

    let scripts = scripts::analyze(&deb.maintainer_scripts());
    let install_script = scripts::build_install_script(&scripts);
    let max_risk = scripts.max_risk();

    // Hanya path sistem yang dilindungi yang memblokir konversi. Script
    // berisiko tinggi tidak dieksekusi sama sekali, tetapi UI mewajibkan
    // persetujuan eksplisit sebelum instalasi.
    let blocked = forbidden;

    Ok(Analysis {
        path: std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .to_string(),
        package: package.clone(),
        version: deb.control.version().map_err(err)?.to_string(),
        arch: deb.control.architecture().map_err(err)?.to_string(),
        arch_mapped: pkgbuild::convert_arch(deb.control.architecture().map_err(err)?),
        suggested_pkgname: pkgbuild::arch_package_name(&package),
        description: deb.control.description().to_string(),
        maintainer: deb.control.maintainer().to_string(),
        homepage: deb.control.get("homepage").unwrap_or("").to_string(),
        file_size: deb.file_size,
        installed_size,
        sha256: deb.sha256.clone(),
        data_member: deb.data_member_name().to_string(),
        file_count,
        entries_truncated: entries.len() > views.len(),
        entries: views,
        sensitive,
        deps,
        dep_summary: summary,
        scripts,
        install_script,
        max_risk,
        alternatives,
        blocked,
        kind: "deb",
        layout: None,
        executables: Vec::new(),
    })
}

/// Analisis arsip tar: tanpa dependensi dan tanpa script maintainer.
fn analyze_archive(path: &Path) -> Result<Analysis, String> {
    let pkg = ArchivePackage::open(path).map_err(err)?;

    let mut views = Vec::with_capacity(pkg.entries.len().min(MAX_ENTRIES));
    let mut sensitive = Vec::new();
    let mut forbidden = false;
    let mut installed_size = 0u64;
    let mut file_count = 0usize;

    for entry in &pkg.entries {
        if entry.kind == "file" {
            installed_size += entry.size;
            file_count += 1;
        }
        // Path arsip dipetakan sama seperti saat konversi agar peringatan
        // yang ditampilkan cocok dengan yang akan ditolak backend.
        let shown = match &pkg.layout {
            ArchiveLayout::System => format!("/{}", entry.path),
            ArchiveLayout::Portable { root } => {
                let stripped = match root {
                    Some(root) => entry
                        .path
                        .strip_prefix(&format!("{root}/"))
                        .unwrap_or(&entry.path)
                        .to_string(),
                    None => entry.path.clone(),
                };
                format!("/opt/{}/{}", pkg.suggested_pkgname(), stripped)
            }
        };
        if let Some(hit) = security::check_path(&shown) {
            if hit.level == security::Sensitivity::Forbidden {
                forbidden = true;
            }
            sensitive.push(hit);
        }
        if views.len() < MAX_ENTRIES {
            views.push(EntryView {
                path: shown,
                original: entry.path.clone(),
                kind: entry.kind,
                size: entry.size,
                link_target: None,
            });
        }
    }

    Ok(Analysis {
        path: std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .to_string(),
        package: pkg.name.clone(),
        version: pkg.version.clone(),
        arch: "amd64".to_string(),
        arch_mapped: pkgbuild::convert_arch("amd64"),
        suggested_pkgname: pkg.suggested_pkgname(),
        description: pkg.description.clone().unwrap_or_default(),
        maintainer: String::new(),
        homepage: String::new(),
        file_size: pkg.file_size,
        installed_size,
        sha256: pkg.sha256.clone(),
        data_member: "tar".to_string(),
        file_count,
        entries_truncated: pkg.entries.len() > views.len(),
        entries: views,
        sensitive,
        deps: Vec::new(),
        dep_summary: DepSummary::default(),
        scripts: ScriptReport::default(),
        install_script: None,
        max_risk: Risk::Safe,
        alternatives: Vec::new(),
        blocked: forbidden,
        kind: "archive",
        layout: Some(pkg.layout.clone()),
        executables: pkg.executables.clone(),
    })
}

/// Berkas yang bisa dibuka: `.deb` atau arsip tar.
fn is_supported_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.ends_with(".deb") || archive::compression_for(Path::new(path)).is_ok()
}

/// Path `.deb` atau arsip yang diberikan lewat argumen CLI / asosiasi berkas.
#[tauri::command]
fn initial_file() -> Option<String> {
    std::env::args().skip(1).find(|arg| is_supported_path(arg))
}

#[tauri::command]
async fn analyze(path: String) -> Result<Analysis, String> {
    let settings = load_settings_inner();
    tauri::async_runtime::spawn_blocking(move || analyze_inner(Path::new(&path), &settings))
        .await
        .map_err(|e| format!("tugas analisis gagal: {e}"))?
}

#[tauri::command]
async fn build_package(app: AppHandle, request: BuildRequest) -> Result<BuildResult, String> {
    let settings = load_settings_inner();
    tauri::async_runtime::spawn_blocking(move || {
        let emit = |stage: &str, message: String| {
            let _ = app.emit(
                "progress",
                Progress {
                    stage: stage.to_string(),
                    message,
                },
            );
        };
        let emit_stage = |stage: BuildStage| {
            let _ = app.emit(
                "progress",
                Progress {
                    stage: "convert".to_string(),
                    message: stage.message(),
                },
            );
        };

        let source = PathBuf::from(&request.path);
        let is_archive = archive::compression_for(&source).is_ok();

        let output_dir = request
            .output_dir
            .clone()
            .map(PathBuf::from)
            .or_else(|| settings.output_dir.clone().map(PathBuf::from))
            .unwrap_or_else(state::default_cache_dir);
        std::fs::create_dir_all(&output_dir).map_err(err)?;

        // Arsip dan .deb butuh nama berbeda untuk direktori staging.
        let staging_name = if is_archive {
            ArchivePackage::open(&source)
                .map(|pkg| pkg.name)
                .map_err(err)?
        } else {
            DebPackage::open(&source)
                .and_then(|deb| deb.control.package().map(|s| s.to_string()))
                .map_err(err)?
        };

        // TempDir menghapus staging saat drop; `keep_staging` menyimpannya
        // di samping paket hasil konversi untuk inspeksi manual.
        let temp_dir = if request.keep_staging {
            None
        } else {
            Some(tempfile::tempdir().map_err(err)?)
        };
        let staging_root = match &temp_dir {
            Some(dir) => dir.path().to_path_buf(),
            None => output_dir.join(format!("{staging_name}-staging")),
        };
        let staging = staging_root.join("stage");
        if staging.exists() {
            std::fs::remove_dir_all(&staging).map_err(err)?;
        }

        let mut options = BuildOptions::new(staging, &output_dir);
        options.include_install_script = request.include_install_script;
        options.compression_level = request.compression_level.clamp(1, 22);

        // Sumber asal untuk catatan riwayat.
        let (source_name, source_version, source_sha256, result) = if is_archive {
            emit("analyze", "Membaca arsip tar".into());
            let pkg = ArchivePackage::open(&source).map_err(err)?;
            emit("convert", "Mengekstrak arsip".into());
            let result = pkg
                .build_with_progress(&options, &mut |stage| emit_stage(stage))
                .map_err(err)?;
            (
                pkg.name.clone(),
                pkg.version.clone(),
                pkg.sha256.clone(),
                result,
            )
        } else {
            emit("analyze", "Membaca paket .deb".into());
            let deb = DebPackage::open(&source).map_err(err)?;
            let table = mapping_table(&settings).map_err(err)?;
            let mut mapper = DepMapper::new(table, SystemPacman::new());
            mapper.allow_network = settings.check_aur;
            let relationships: Vec<_> = deb
                .control
                .pre_depends()
                .into_iter()
                .chain(deb.control.depends())
                .collect();
            emit("deps", "Memetakan dependensi".into());
            let deps = mapper.resolve_all(&relationships);

            emit("convert", "Mengekstrak dan menormalisasi berkas".into());
            let result = PackageBuilder::new(&deb, options)
                .build_with_progress(&deps, &mut |stage| emit_stage(stage))
                .map_err(err)?;
            let name = deb.control.package().map_err(err)?.to_string();
            let version = deb.control.version().map_err(err)?.to_string();
            (name, version, deb.sha256.clone(), result)
        };

        emit(
            "done",
            format!("Paket siap: {}", result.package_path.display()),
        );

        let mut history = History::load(&state::default_history_path()).unwrap_or_default();
        history.add(InstallRecord {
            id: state::record_id(&source_name, &source_sha256),
            deb_name: source_name,
            deb_version: source_version,
            deb_path: std::fs::canonicalize(&source)
                .unwrap_or_else(|_| source.clone())
                .to_string_lossy()
                .to_string(),
            deb_sha256: source_sha256,
            source_url: request.source_url.clone(),
            pkgname: result.pkgname.clone(),
            pkgver: result.full_version(),
            package_path: result.package_path.to_string_lossy().to_string(),
            converted_at: state::now_secs(),
            installed_at: None,
            uninstalled_at: None,
        });
        if let Err(e) = history.save(&state::default_history_path()) {
            eprintln!("peringatan: riwayat tidak tersimpan: {e}");
        }

        Ok(result)
    })
    .await
    .map_err(|e| format!("tugas konversi gagal: {e}"))?
}

#[tauri::command]
async fn install_package(
    app: AppHandle,
    package_path: String,
    keep_package: Option<bool>,
) -> Result<InstallOutcome, String> {
    let keep_package = keep_package.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        let installer = PacmanInstaller::new();
        let emit_app = app.clone();
        let outcome = installer
            .install(Path::new(&package_path), &mut |line| {
                let _ = emit_app.emit("install-log", line.to_string());
            })
            .map_err(err)?;

        if outcome.success {
            let mut history = History::load(&state::default_history_path()).unwrap_or_default();
            if let Some(record) = history
                .records
                .iter_mut()
                .find(|r| Path::new(&r.package_path) == Path::new(&package_path))
            {
                record.installed_at = Some(state::now_secs());
                record.uninstalled_at = None;
            }
            let _ = history.save(&state::default_history_path());
        }

        if outcome.success && !keep_package {
            let _ = std::fs::remove_file(&package_path);
        }

        let _ = app.emit(
            "install-done",
            serde_json::json!({
                "success": outcome.success,
                "message": outcome.diagnosis_message,
            }),
        );
        Ok(outcome)
    })
    .await
    .map_err(|e| format!("tugas instalasi gagal: {e}"))?
}

#[tauri::command]
async fn uninstall_package(app: AppHandle, pkgname: String) -> Result<InstallOutcome, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let installer = PacmanInstaller::new();
        let emit_app = app.clone();
        let outcome = installer
            .uninstall(&pkgname, &mut |line| {
                let _ = emit_app.emit("install-log", line.to_string());
            })
            .map_err(err)?;

        // `target not found` berarti paket sudah tidak terpasang — biasanya
        // karena dihapus di luar aplikasi. Itu bukan kegagalan: catat saja.
        let already_gone = outcome.diagnosis == Some(deb_installer_core::Diagnosis::TargetNotFound);

        if outcome.success || already_gone {
            let mut history = History::load(&state::default_history_path()).unwrap_or_default();
            if history.mark_uninstalled(&pkgname, state::now_secs()) {
                let _ = history.save(&state::default_history_path());
            }
        }

        if already_gone {
            let message = format!("{pkgname} sudah tidak terpasang; catatan riwayat diperbarui.");
            let _ = app.emit("install-log", message.clone());
            return Ok(InstallOutcome {
                success: true,
                diagnosis: None,
                diagnosis_message: Some(message),
                ..outcome
            });
        }

        Ok(outcome)
    })
    .await
    .map_err(|e| format!("tugas penghapusan gagal: {e}"))?
}

/// Nama semua paket yang benar-benar terpasang menurut pacman.
/// Satu panggilan untuk seluruh daftar, bukan satu per paket.
fn installed_package_names() -> Option<std::collections::HashSet<String>> {
    let output = std::process::Command::new("pacman")
        .args(["-Qq"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect(),
    )
}

/// Menyelaraskan riwayat dengan kenyataan pacman.
///
/// Riwayat bisa basi bila paket dihapus di luar aplikasi (`pacman -R`,
/// pembaruan sistem, atau percobaan manual). Tanpa ini, GUI menampilkan
/// paket sebagai "terpasang" padahal sudah tidak ada, dan tombol hapus
/// gagal dengan pesan pacman yang membingungkan.
fn reconcile_history(history: &mut History) -> bool {
    let Some(installed) = installed_package_names() else {
        // pacman tidak tersedia: jangan mengubah apa pun.
        return false;
    };
    history.reconcile(&installed, state::now_secs())
}

/// Satu baris daftar terpasang: catatan riwayat plus cara membukanya.
#[derive(serde::Serialize)]
struct InstalledEntry {
    #[serde(flatten)]
    record: InstallRecord,
    /// `None` bila paket tidak punya aplikasi GUI maupun binari.
    launcher: Option<DebLaunchTarget>,
}

#[tauri::command]
fn list_installed() -> Result<Vec<InstalledEntry>, String> {
    let mut history = History::load(&state::default_history_path()).map_err(err)?;
    if reconcile_history(&mut history) {
        if let Err(e) = history.save(&state::default_history_path()) {
            eprintln!("peringatan: riwayat tidak tersimpan: {e}");
        }
    }
    let mut records = history.records.clone();
    records.sort_by_key(|record| std::cmp::Reverse(record.converted_at));
    Ok(records
        .into_iter()
        .map(|record| {
            // Hanya paket yang benar-benar terpasang yang bisa dibuka.
            let launcher = record
                .is_installed()
                .then(|| discover_launcher(&record.pkgname))
                .flatten();
            InstalledEntry { record, launcher }
        })
        .collect())
}

/// Membuka aplikasi dari paket yang terpasang.
#[tauri::command]
fn launch_package(pkgname: String) -> Result<(), String> {
    let target = discover_launcher(&pkgname).ok_or_else(|| {
        format!("{pkgname} tidak punya aplikasi GUI atau binari yang bisa dibuka")
    })?;
    launch_application(&target).map_err(err)
}

#[tauri::command]
fn get_settings() -> Settings {
    load_settings_inner()
}

#[tauri::command]
fn save_settings(settings: Settings) -> Result<(), String> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(err)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&settings).map_err(err)?).map_err(err)
}

/// Menyegarkan database `pacman -F` agar pemetaan lewat soname bekerja.
#[tauri::command]
async fn refresh_file_db(app: AppHandle) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut child = std::process::Command::new("pkexec")
            .args(["pacman", "-Fy"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("tidak bisa menjalankan pkexec: {e}"))?;

        use std::io::{BufRead, BufReader};
        if let Some(stderr) = child.stderr.take() {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = app.emit("install-log", line);
            }
        }
        let status = child.wait().map_err(err)?;
        Ok(status.success())
    })
    .await
    .map_err(|e| format!("tugas refresh gagal: {e}"))?
}

#[tauri::command]
fn delete_record(app: AppHandle, pkgname: String) -> Result<(), String> {
    let mut history = History::load(&state::default_history_path()).map_err(err)?;
    history.records.retain(|r| r.pkgname != pkgname);
    history.save(&state::default_history_path()).map_err(err)?;
    let _ = app;
    Ok(())
}

/// Parse URL repositori atau rilis GitHub menjadi `(owner, repo)`. Menerima
/// `https://github.com/owner/repo`, URL halaman rilis/tag, `github.com/owner/repo`,
/// dan singkatan `owner/repo`. Huruf besar-kecil nama dipertahankan.
fn parse_github_release_url(url: &str) -> Option<(String, String)> {
    let trimmed = url.trim();
    let cleaned = trimmed.split(['#', '?']).next().unwrap_or(trimmed);
    let lower = cleaned.to_lowercase();

    let (path, shorthand) = ["https://github.com/", "http://github.com/", "github.com/"]
        .iter()
        .find(|prefix| lower.starts_with(*prefix))
        .map(|prefix| (&cleaned[prefix.len()..], false))
        .or_else(|| (!cleaned.contains(':')).then_some((cleaned, true)))?;

    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 || (shorthand && segments.len() != 2) {
        return None;
    }
    let owner = segments[0];
    let repo = segments[1].strip_suffix(".git").unwrap_or(segments[1]);
    // Nama GitHub: pemilik hanya huruf, angka, `-`; repositori boleh `.` dan `_`.
    let owner_ok = owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let repo_ok = !repo.is_empty()
        && repo.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    (owner_ok && repo_ok).then(|| (owner.to_string(), repo.to_string()))
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    name: Option<String>,
    html_url: String,
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<update::ReleaseAsset>,
}

/// Mengambil rilis terbaru dari GitHub.
async fn fetch_latest_release(owner: &str, repo: &str) -> Result<GithubRelease, String> {
    let api_url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    let mut request = reqwest::Client::new()
        .get(&api_url)
        .header(REQUEST_USER_AGENT, USER_AGENT)
        .header(ACCEPT, "application/vnd.github+json");
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        if !token.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("Gagal terhubung ke GitHub API: {e}"))?;
    let status = response.status();
    if status == 403 {
        return Err("GitHub API membatasi request. Gunakan token GitHub via env GITHUB_TOKEN untuk rate limit lebih tinggi.".to_string());
    }
    if status == 404 {
        return Err("Rilis tidak ditemukan. Pastikan repositori punya GitHub Release.".to_string());
    }
    if !status.is_success() {
        return Err(format!("GitHub API mengembalikan status {status}"));
    }
    response
        .json()
        .await
        .map_err(|e| format!("Respons GitHub tidak valid: {e}"))
}

/// Memeriksa apakah versi aplikasi sudah terbaru dengan membandingkan
/// dengan release terbaru di GitHub.
///
/// `release_url` bisa berupa URL halaman release, URL tag, atau kosong
/// (maka akan digunakan repo default dari konfigurasi proyek). Versi
/// saat ini bisa kosong — misalnya dari UI yang belum mengetahuinya.
#[tauri::command]
async fn check_update(
    current_version: String,
    release_url: Option<String>,
) -> Result<UpdateInfo, String> {
    let (owner, repo) = match release_url {
        Some(ref url) if !url.trim().is_empty() => {
            parse_github_release_url(url).ok_or_else(|| {
                "tidak bisa mem Parsing URL release GitHub. Gunakan tautan ke halaman release atau tag, mis. https://github.com/owner/repo/releases/tag/v1.0.0"
            })?
        }
        _ => {
            let repo_url = std::env::var("DEB_INSTALLER_REPO_URL").unwrap_or_else(|_| {
                "https://github.com/ebudsss/deb-installer-arch".to_string()
            });
            let url = repo_url.trim();
            parse_github_release_url(url).ok_or_else(|| {
                format!("tidak bisa mem Parsing URL repo default: {url}")
            })?
        }
    };

    let client = reqwest::Client::new();
    let api_url = format!(
        "https://api.github.com/repos/{owner}/{repo}/releases/latest",
        owner = owner,
        repo = repo
    );

    let mut request = client
        .get(&api_url)
        .header(REQUEST_USER_AGENT, USER_AGENT)
        .header(ACCEPT, "application/vnd.github+json");

    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        if !token.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
    }

    let response = request
        .send()
        .await
        .map_err(|e| format!("gagal terhubung ke GitHub API: {e}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if status == 403 {
            return Err(format!("GitHub API membatasi request: {body}. Gunakan token GitHub via env GITHUB_TOKEN untuk rate limit lebih tinggi."));
        }
        return Err(format!("GitHub API mengembalikan status {status}: {body}"));
    }

    let release: GithubRelease = response
        .json()
        .await
        .map_err(|e| format!("respons GitHub tidak valid: {e}"))?;

    let latest_version = release.tag_name.trim_start_matches('v').to_string();
    let update_available = update::is_newer(&current_version, &latest_version);

    Ok(UpdateInfo {
        current_version: current_version.clone(),
        latest_version: Some(latest_version),
        release_url: Some(release.html_url),
        release_name: release.name,
        released_at: release.published_at,
        update_available,
        error: None,
    })
}

#[derive(Deserialize, Serialize)]
struct PackageUpdateInfo {
    pkgname: String,
    current_version: String,
    latest_version: Option<String>,
    update_available: bool,
    release_url: Option<String>,
    error: Option<String>,
}

/// Memeriksa apakah ada versi lebih baru untuk package yang ditentukan,
/// berdasarkan source_url yang disimpan di riwayat.
#[tauri::command]
async fn check_package_updates(
    mut packages: Vec<String>,
) -> Result<Vec<PackageUpdateInfo>, String> {
    let history = History::load(&state::default_history_path()).map_err(err)?;
    let mut results = Vec::new();

    // Urutkan paket agar hasil stabil.
    packages.sort();

    for pkgname in &packages {
        let record = match history.find(pkgname) {
            Some(r) => r,
            None => {
                results.push(PackageUpdateInfo {
                    pkgname: pkgname.clone(),
                    current_version: String::new(),
                    latest_version: None,
                    update_available: false,
                    release_url: None,
                    error: Some("Package tidak ditemukan di riwayat".to_string()),
                });
                continue;
            }
        };

        let url = match &record.source_url {
            Some(url) if !url.trim().is_empty() => url.clone(),
            _ => {
                results.push(PackageUpdateInfo {
                    pkgname: pkgname.clone(),
                    current_version: record.deb_version.clone(),
                    latest_version: None,
                    update_available: false,
                    release_url: None,
                    error: Some("Tidak ada URL sumber yang disimpan".to_string()),
                });
                continue;
            }
        };

        match check_update_from_url(&url, &record.deb_version).await {
            Ok(info) => results.push(PackageUpdateInfo {
                pkgname: pkgname.clone(),
                current_version: record.deb_version.clone(),
                latest_version: info.latest_version,
                update_available: info.update_available,
                release_url: info.release_url,
                error: info.error,
            }),
            Err(e) => results.push(PackageUpdateInfo {
                pkgname: pkgname.clone(),
                current_version: record.deb_version.clone(),
                latest_version: None,
                update_available: false,
                release_url: None,
                error: Some(e),
            }),
        }
    }

    Ok(results)
}

async fn check_update_from_url(
    url: &str,
    current_version: &str,
) -> Result<UpdateInfo, String> {
    let (owner, repo) = parse_github_release_url(url)
        .ok_or("Tidak bisa mem-parsing URL sumber. Hanya URL GitHub yang didukung.")?;
    let release = fetch_latest_release(&owner, &repo).await?;
    let latest_version = release.tag_name.trim_start_matches('v').to_string();
    let update_available = update::is_newer(current_version, &latest_version);

    Ok(UpdateInfo {
        current_version: current_version.to_string(),
        latest_version: Some(latest_version),
        release_url: Some(release.html_url),
        release_name: release.name,
        released_at: release.published_at,
        update_available,
        error: None,
    })
}

/// Mengunduh `url` ke `dest`, mengirim kemajuan lewat event `progress`.
async fn download_to(app: &AppHandle, url: &str, dest: &Path, total_hint: u64) -> Result<(), String> {
    use std::io::Write;

    let mut response = reqwest::Client::new()
        .get(url)
        .header(REQUEST_USER_AGENT, USER_AGENT)
        .send()
        .await
        .map_err(|e| format!("Gagal mengunduh: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("Unduhan gagal: status {}", response.status()));
    }
    let total = response.content_length().unwrap_or(total_hint);
    let tmp = dest.with_extension("part");
    let mut file = std::fs::File::create(&tmp).map_err(err)?;
    let mut done: u64 = 0;
    let mut last_pct = u64::MAX;
    let result: Result<(), String> = async {
        while let Some(chunk) = response.chunk().await.map_err(|e| format!("Unduhan terputus: {e}"))? {
            file.write_all(&chunk).map_err(err)?;
            done += chunk.len() as u64;
            if total > 0 {
                let pct = done * 100 / total;
                if pct != last_pct {
                    last_pct = pct;
                    let _ = app.emit(
                        "progress",
                        Progress {
                            stage: "download".into(),
                            message: format!("Mengunduh pembaruan… {pct}%"),
                        },
                    );
                }
            }
        }
        file.flush().map_err(err)
    }
    .await;
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, dest).map_err(err)
}

/// Memilih aset rilis yang cocok dengan sistem ini dan mengunduhnya ke
/// `download_dir`. Mengembalikan jalur berkas hasil unduhan.
async fn download_release_asset(
    app: &AppHandle,
    release: &GithubRelease,
    previous: update::SourceKind,
    download_dir: &Path,
) -> Result<PathBuf, String> {
    let version = release.tag_name.trim_start_matches('v');
    let asset = update::pick_asset(&release.assets, previous, std::env::consts::ARCH, is_supported_path)
        .ok_or_else(|| {
            format!(
                "Rilis {version} tidak punya berkas .deb atau arsip tar untuk {}",
                std::env::consts::ARCH
            )
        })?;
    if !update::is_trusted_download_url(&asset.browser_download_url) {
        return Err("URL unduhan tidak tepercaya; hanya github.com via HTTPS".to_string());
    }
    let file_name = update::safe_file_name(&asset.name).ok_or("Nama aset tidak valid")?;
    std::fs::create_dir_all(download_dir).map_err(err)?;
    let dest = download_dir.join(&file_name);
    let _ = app.emit(
        "progress",
        Progress {
            stage: "download".into(),
            message: format!("Mengunduh {file_name}…"),
        },
    );
    download_to(app, &asset.browser_download_url, &dest, asset.size).await?;
    Ok(dest)
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedPackage {
    pub path: String,
    pub file_name: String,
    pub version: String,
    pub release_name: Option<String>,
    pub release_url: String,
    /// URL repositori kanonis, disimpan sebagai sumber untuk cek update.
    pub source_url: String,
}

/// Memasang dari GitHub: cari rilis terbaru repositori, unduh aset `.deb`
/// atau arsip yang cocok, lalu serahkan jalurnya untuk dianalisis.
#[tauri::command]
async fn fetch_github_package(app: AppHandle, url: String) -> Result<FetchedPackage, String> {
    let (owner, repo) = parse_github_release_url(&url).ok_or(
        "URL GitHub tidak valid. Contoh: https://github.com/owner/repo atau owner/repo",
    )?;
    let _ = app.emit(
        "progress",
        Progress {
            stage: "download".into(),
            message: "Mencari rilis terbaru…".into(),
        },
    );
    let release = fetch_latest_release(&owner, &repo).await?;
    let download_dir = state::default_cache_dir()
        .join("downloads")
        .join(format!("{owner}-{repo}"));
    let path = download_release_asset(&app, &release, update::SourceKind::Deb, &download_dir).await?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(FetchedPackage {
        path: path.to_string_lossy().to_string(),
        file_name,
        version: release.tag_name.trim_start_matches('v').to_string(),
        release_name: release.name,
        release_url: release.html_url,
        source_url: format!("https://github.com/{owner}/{repo}"),
    })
}

/// Memperbarui paket terpasang: ambil rilis terbaru dari `source_url`,
/// unduh aset yang cocok, konversi, lalu pasang. Riwayat (termasuk
/// `source_url`) diperbarui oleh langkah konversi.
#[tauri::command]
async fn update_package(app: AppHandle, pkgname: String) -> Result<InstallOutcome, String> {
    let history = History::load(&state::default_history_path()).map_err(err)?;
    let record = history
        .find(&pkgname)
        .ok_or("Paket tidak ditemukan di riwayat")?
        .clone();
    if !record.is_installed() {
        return Err("Paket tidak sedang terpasang".to_string());
    }
    let source_url = record
        .source_url
        .clone()
        .filter(|u| !u.trim().is_empty())
        .ok_or("Tidak ada URL sumber yang disimpan untuk paket ini")?;
    let (owner, repo) = parse_github_release_url(&source_url)
        .ok_or("Hanya URL GitHub yang didukung untuk pembaruan")?;

    let emit = |message: String| {
        let _ = app.emit(
            "progress",
            Progress {
                stage: "download".into(),
                message,
            },
        );
    };

    emit("Memeriksa rilis terbaru…".into());
    let release = fetch_latest_release(&owner, &repo).await?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    if !update::is_newer(&record.deb_version, &latest) {
        return Err(format!(
            "{pkgname} sudah versi terbaru ({})",
            record.deb_version
        ));
    }

    let previous = update::SourceKind::from_path(&record.deb_path);
    let download_dir = state::default_cache_dir().join("downloads").join(&pkgname);
    let dest = download_release_asset(&app, &release, previous, &download_dir).await?;

    let built = build_package(
        app.clone(),
        BuildRequest {
            path: dest.to_string_lossy().to_string(),
            output_dir: None,
            include_install_script: true,
            compression_level: default_level(),
            keep_staging: false,
            source_url: Some(source_url),
        },
    )
    .await;
    let built = match built {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_file(&dest);
            return Err(e);
        }
    };

    let keep = load_settings_inner().keep_packages;
    let outcome = install_package(app, built.package_path.to_string_lossy().to_string(), Some(keep)).await;
    let _ = std::fs::remove_file(&dest);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_github_release_url_tag() {
        let url = "https://github.com/owner/repo/releases/tag/v1.2.3";
        let (owner, repo) = parse_github_release_url(url).unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn parse_github_release_url_release_page() {
        let url = "https://github.com/cli/cli/releases/latest";
        let (owner, repo) = parse_github_release_url(url).unwrap();
        assert_eq!(owner, "cli");
        assert_eq!(repo, "cli");
    }

    #[test]
    fn parse_github_release_url_http() {
        let url = "http://github.com/owner/repo/releases/tag/v1.0.0";
        let (owner, repo) = parse_github_release_url(url).unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn parse_github_release_url_with_fragment() {
        let url = "https://github.com/owner/repo/releases/tag/v1.0.0#bottom";
        let (owner, repo) = parse_github_release_url(url).unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn parse_github_release_url_rejects_non_github() {
        assert!(parse_github_release_url("https://gitlab.com/owner/repo").is_none());
    }

    #[test]
    fn parse_github_release_url_rejects_malformed() {
        assert!(parse_github_release_url("https://github.com/").is_none());
        assert!(parse_github_release_url("https://github.com/owner").is_none());
        assert!(parse_github_release_url("https://github.com/owner/").is_none());
    }

    #[test]
    fn parse_github_release_url_case_insensitive_scheme() {
        let url = "HTTP://GITHUB.COM/owner/repo/releases/tag/v1.0.0";
        let (owner, repo) = parse_github_release_url(url).unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn parse_github_release_url_accepts_repo_and_shorthand() {
        for input in [
            "https://github.com/Owner/Repo",
            "https://github.com/Owner/Repo.git",
            "https://github.com/Owner/Repo/",
            "github.com/Owner/Repo",
            "Owner/Repo",
            "https://github.com/Owner/Repo?tab=readme#top",
        ] {
            let (owner, repo) = parse_github_release_url(input).unwrap_or_else(|| panic!("{input}"));
            assert_eq!((owner.as_str(), repo.as_str()), ("Owner", "Repo"), "{input}");
        }
    }

    #[test]
    fn parse_github_release_url_rejects_other_hosts_and_junk() {
        for input in [
            "gitlab.com/owner/repo",
            "https://example.com/owner/repo",
            "a/b/c",
            "owner",
            "own er/repo",
            "owner/re$po",
            "../repo",
        ] {
            assert!(parse_github_release_url(input).is_none(), "{input}");
        }
    }

    #[test]
    fn parse_github_release_url_strips_whitespace() {
        let url = "  https://github.com/owner/repo/releases/latest  ";
        let (owner, repo) = parse_github_release_url(url).unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn update_source_url_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let mut history = History::default();
        history.add(InstallRecord {
            id: "id-1".into(),
            deb_name: "demo".into(),
            deb_version: "1.0-1".into(),
            deb_path: "/tmp/x.deb".into(),
            deb_sha256: "abc".into(),
            source_url: None,
            pkgname: "demo-deb".into(),
            pkgver: "1.0-1".into(),
            package_path: "/tmp/x.pkg.tar.zst".into(),
            converted_at: 100,
            installed_at: None,
            uninstalled_at: None,
        });
        history.save(&path).unwrap();

        update_source_url_in_history(&path, "demo-deb".to_string(), Some("https://github.com/owner/repo/releases/latest".to_string())).unwrap();
        let loaded = History::load(&path).unwrap();
        let record = loaded.find("demo-deb").unwrap();
        assert_eq!(
            record.source_url.as_deref(),
            Some("https://github.com/owner/repo/releases/latest")
        );

        update_source_url_in_history(&path, "demo-deb".to_string(), None).unwrap();
        let loaded = History::load(&path).unwrap();
        assert_eq!(loaded.find("demo-deb").unwrap().source_url, None);
    }

    #[test]
    fn update_source_url_missing_pkg_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        update_source_url_in_history(&path, "nonexistent".to_string(), Some("https://github.com/o/r".to_string()))
            .unwrap_err();
    }
}

/// Perbarui `source_url` untuk satu paket yang ada di riwayat.
fn update_source_url_in_history(history_path: &Path, pkgname: String, source_url: Option<String>) -> Result<(), String> {
    let mut history = History::load(history_path).map_err(err)?;
    let mut updated = false;
    for record in &mut history.records {
        if record.pkgname == pkgname {
            record.source_url = source_url.clone();
            updated = true;
            break;
        }
    }
    if !updated {
        return Err(format!("paket {pkgname} tidak ditemukan di riwayat"));
    }
    history.save(history_path).map_err(err)
}

#[tauri::command]
fn update_source_url(pkgname: String, source_url: Option<String>) -> Result<(), String> {
    update_source_url_in_history(&state::default_history_path(), pkgname, source_url)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            // Pastikan direktori data ada sejak awal.
            let _ = std::fs::create_dir_all(state::data_dir());
            let _ = app.get_webview_window("main");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            initial_file,
            analyze,
            build_package,
            install_package,
            uninstall_package,
            list_installed,
            launch_package,
            get_settings,
            save_settings,
            refresh_file_db,
            delete_record,
            check_update,
            check_package_updates,
            update_package,
            fetch_github_package,
            update_source_url
        ])
        .run(tauri::generate_context!())
        .expect("gagal menjalankan DebInstaller");
}
