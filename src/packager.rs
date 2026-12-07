//! Packages a static site directory into a production-ready `.zip` archive.
//!
//! Designed so the archive can be copied directly to the production web server
//! and extracted into the webroot (`public_html`, `/var/www/html`, etc.):
//! - Files are stored at the archive root with forward-slash paths (`index.html`, `assets/...`)
//!   and UNIX `0o644` permissions.
//! - Internal `joomla2static` metadata files (`migration-report.json`, `migration-report.html`,
//!   `forms-map.json`, custom report files inside `--output`), OS junk (`.DS_Store`, `Thumbs.db`,
//!   `._*`), and the target `.zip` file itself are excluded automatically.
//! - Already-compressed media/font/archive formats use `Stored` for speed; text and markup
//!   files use `Deflated`.
//! - The archive is written atomically via a staging temp file and renamed into place.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use tracing::warn;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::forms_api::FORMS_MAP_FILENAME;
use crate::reporter::html_report_path_for;

const STAGING_SUFFIX: &str = ".j2s-tmp";

/// Configuration for creating a deployable `.zip` archive of an `--output` site.
#[derive(Debug, Clone)]
pub struct ZipConfig {
    /// Static site directory to package.
    pub output_dir: PathBuf,
    /// Optional custom filename (placed inside `output_dir`) or explicit path for the archive.
    /// Defaults to `<output_dir>/<folder_name>.zip` (or `<output_dir>/site.zip`).
    pub zip_name: Option<PathBuf>,
    /// Optional explicit `--report` path so that, if it lies inside `output_dir`, both the
    /// JSON report and its companion `.html` report are excluded from the archive.
    pub report_path: Option<PathBuf>,
}

/// Summary statistics returned after creating a `.zip` archive.
#[derive(Debug, Clone)]
pub struct ZipSummary {
    pub zip_path: PathBuf,
    pub files_added: usize,
    pub files_skipped: usize,
    pub uncompressed_bytes: u64,
    pub compressed_bytes: u64,
}

/// Resolves the final destination path for the generated `.zip` archive.
pub fn resolve_zip_path(output_dir: &Path, zip_name: Option<&Path>) -> PathBuf {
    if let Some(custom) = zip_name {
        let raw = custom.to_string_lossy();
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let mut candidate = PathBuf::from(trimmed);
            if !has_zip_extension(&candidate) {
                let mut os = candidate.into_os_string();
                os.push(".zip");
                candidate = PathBuf::from(os);
            }

            let has_parent = candidate.is_absolute()
                || candidate
                    .parent()
                    .is_some_and(|p| !p.as_os_str().is_empty());
            return if has_parent {
                candidate
            } else {
                output_dir.join(candidate)
            };
        }
    }

    let base_name = derive_default_zip_stem(output_dir);
    output_dir.join(format!("{base_name}.zip"))
}

/// Creates a production-ready `.zip` archive of `cfg.output_dir`.
pub async fn package_site_zip(cfg: &ZipConfig) -> anyhow::Result<ZipSummary> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || package_site_zip_sync(&cfg))
        .await
        .context("ZIP packaging task panicked")?
}

/// Synchronous implementation of [`package_site_zip`].
pub fn package_site_zip_sync(cfg: &ZipConfig) -> anyhow::Result<ZipSummary> {
    if !cfg.output_dir.exists() {
        bail!(
            "output directory '{}' does not exist",
            cfg.output_dir.display()
        );
    }
    if !cfg.output_dir.is_dir() {
        bail!(
            "output path '{}' is not a directory",
            cfg.output_dir.display()
        );
    }

    let zip_path = resolve_zip_path(&cfg.output_dir, cfg.zip_name.as_deref());
    if let Some(parent) = zip_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create parent directory '{}' for ZIP archive",
                parent.display()
            )
        })?;
    }

    let tmp_path = staging_path_for(&zip_path);
    let canon_root = fs::canonicalize(&cfg.output_dir).with_context(|| {
        format!(
            "failed to canonicalize output directory '{}'",
            cfg.output_dir.display()
        )
    })?;

    let excluded_rel_paths =
        build_excluded_relative_paths(&canon_root, &zip_path, &tmp_path, cfg.report_path.as_deref());

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let mut files_skipped = 0usize;
    collect_files_recursive(
        &canon_root,
        &canon_root,
        &excluded_rel_paths,
        &mut entries,
        &mut files_skipped,
    )?;

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let write_result = write_zip_file(&tmp_path, &entries);
    let uncompressed_bytes = match write_result {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if let Err(err) = fs::rename(&tmp_path, &zip_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to move staging archive '{}' to '{}'",
                tmp_path.display(),
                zip_path.display()
            )
        });
    }

    let compressed_bytes = fs::metadata(&zip_path)
        .map(|m| m.len())
        .unwrap_or_default();

    Ok(ZipSummary {
        zip_path,
        files_added: entries.len(),
        files_skipped,
        uncompressed_bytes,
        compressed_bytes,
    })
}

/// Prints a concise Italian terminal summary of the generated ZIP archive.
pub fn print_zip_summary(summary: &ZipSummary) {
    println!("\n=== Pacchetto ZIP di Produzione ===");
    println!("Archivio creato:    {}", summary.zip_path.display());
    println!("File inclusi:       {}", summary.files_added);
    println!(
        "File esclusi:       {} (report, cache interna, file OS)",
        summary.files_skipped
    );

    let savings = if summary.uncompressed_bytes > 0 && summary.compressed_bytes <= summary.uncompressed_bytes {
        let ratio = (1.0 - (summary.compressed_bytes as f64 / summary.uncompressed_bytes as f64)) * 100.0;
        format!(" (-{ratio:.1}%)")
    } else {
        String::new()
    };

    println!(
        "Dimensione:         {} -> {}{}",
        format_bytes(summary.uncompressed_bytes),
        format_bytes(summary.compressed_bytes),
        savings
    );
    println!(
        "Deploy:             copia lo ZIP nella webroot del server in esercizio ed estrailo direttamente."
    );
}

fn write_zip_file(tmp_path: &Path, entries: &[(String, PathBuf)]) -> anyhow::Result<u64> {
    let file = File::create(tmp_path).with_context(|| {
        format!(
            "failed to create temporary ZIP file '{}'",
            tmp_path.display()
        )
    })?;
    let mut writer = ZipWriter::new(BufWriter::new(file));
    let mut total_uncompressed = 0u64;

    for (zip_entry_name, disk_path) in entries {
        let meta = fs::metadata(disk_path).with_context(|| {
            format!(
                "failed to read metadata for '{}'",
                disk_path.display()
            )
        })?;
        let file_len = meta.len();
        total_uncompressed = total_uncompressed.saturating_add(file_len);

        let method = compression_method_for(disk_path);
        let options = SimpleFileOptions::default()
            .compression_method(method)
            .unix_permissions(0o644)
            .large_file(file_len >= u64::from(u32::MAX));

        writer.start_file(zip_entry_name, options).with_context(|| {
            format!("failed to start ZIP entry '{zip_entry_name}'")
        })?;

        let src = File::open(disk_path).with_context(|| {
            format!(
                "failed to open '{}' for ZIP packaging",
                disk_path.display()
            )
        })?;
        let mut reader = BufReader::new(src);
        io::copy(&mut reader, &mut writer).with_context(|| {
            format!(
                "failed to write '{}' into ZIP archive",
                disk_path.display()
            )
        })?;
    }

    let mut buf_writer = writer
        .finish()
        .context("failed to finalize ZIP archive")?;
    buf_writer
        .flush()
        .context("failed to flush ZIP archive to disk")?;

    Ok(total_uncompressed)
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    excluded_rel_paths: &HashSet<String>,
    out: &mut Vec<(String, PathBuf)>,
    skipped: &mut usize,
) -> anyhow::Result<()> {
    let entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory '{}'", dir.display()))?;

    for entry in entries {
        let entry = entry.with_context(|| {
            format!("failed to read directory entry in '{}'", dir.display())
        })?;
        let path = entry.path();
        let file_type = entry.file_type().with_context(|| {
            format!("failed to inspect file type of '{}'", path.display())
        })?;

        if file_type.is_symlink() {
            warn!(path = %path.display(), "skipping symlink while creating ZIP archive");
            *skipped += 1;
            continue;
        }

        if file_type.is_dir() {
            collect_files_recursive(root, &path, excluded_rel_paths, out, skipped)?;
            continue;
        }

        if !file_type.is_file() {
            continue;
        }

        let rel = path.strip_prefix(root).with_context(|| {
            format!(
                "failed to compute relative path of '{}' inside '{}'",
                path.display(),
                root.display()
            )
        })?;
        let normalized_rel = normalize_zip_path(rel);

        if excluded_rel_paths.contains(&normalized_rel) || is_ignored_file(&path) {
            *skipped += 1;
            continue;
        }

        out.push((normalized_rel, path));
    }

    Ok(())
}

fn build_excluded_relative_paths(
    canon_root: &Path,
    zip_path: &Path,
    tmp_path: &Path,
    custom_report_path: Option<&Path>,
) -> HashSet<String> {
    let mut excluded = HashSet::new();
    excluded.insert("migration-report.json".to_string());
    excluded.insert("migration-report.html".to_string());
    excluded.insert(FORMS_MAP_FILENAME.to_string());

    for candidate in [Some(zip_path), Some(tmp_path), custom_report_path]
        .into_iter()
        .flatten()
    {
        if let Some(rel) = relative_path_inside_root(canon_root, candidate) {
            excluded.insert(rel);
        }
    }

    if let Some(report_json) = custom_report_path {
        let report_html = html_report_path_for(report_json);
        if let Some(rel) = relative_path_inside_root(canon_root, &report_html) {
            excluded.insert(rel);
        }
    }

    excluded
}

fn relative_path_inside_root(canon_root: &Path, path: &Path) -> Option<String> {
    // Target path may not exist yet (e.g. a brand-new .zip or .tmp file), so canonicalize its parent.
    let resolved = if let Ok(canon) = fs::canonicalize(path) {
        canon
    } else {
        let file_name = path.file_name()?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let canon_parent = fs::canonicalize(parent).ok()?;
        canon_parent.join(file_name)
    };

    let rel = resolved.strip_prefix(canon_root).ok()?;
    Some(normalize_zip_path(rel))
}

fn is_ignored_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };

    name == ".DS_Store"
        || name.starts_with("._")
        || name.eq_ignore_ascii_case("Thumbs.db")
        || name.eq_ignore_ascii_case("Desktop.ini")
        || name.ends_with(STAGING_SUFFIX)
}

fn compression_method_for(path: &Path) -> CompressionMethod {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    match ext.as_deref() {
        Some(
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "woff" | "woff2" | "mp4" | "m4v"
            | "webm" | "ogg" | "ogv" | "mp3" | "m4a" | "aac" | "flac" | "zip" | "gz" | "tgz"
            | "bz2" | "xz" | "zst" | "7z" | "rar" | "pdf" | "br",
        ) => CompressionMethod::Stored,
        _ => CompressionMethod::Deflated,
    }
}

fn derive_default_zip_stem(output_dir: &Path) -> String {
    let candidate = output_dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .map(ToOwned::to_owned)
        .or_else(|| {
            fs::canonicalize(output_dir)
                .ok()
                .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(ToOwned::to_owned))
        });

    match candidate {
        Some(name) if !name.trim().is_empty() => name,
        _ => "site".to_string(),
    }
}

fn has_zip_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

fn staging_path_for(zip_path: &Path) -> PathBuf {
    let mut os = zip_path.as_os_str().to_os_string();
    os.push(STAGING_SUFFIX);
    PathBuf::from(os)
}

fn normalize_zip_path(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use tempfile::TempDir;
    use zip::ZipArchive;

    #[test]
    fn resolves_default_and_custom_zip_paths() {
        let out = Path::new("/tmp/arredobagnomira");
        assert_eq!(
            resolve_zip_path(out, None),
            PathBuf::from("/tmp/arredobagnomira/arredobagnomira.zip")
        );
        assert_eq!(
            resolve_zip_path(out, Some(Path::new("deploy"))),
            PathBuf::from("/tmp/arredobagnomira/deploy.zip")
        );
        assert_eq!(
            resolve_zip_path(out, Some(Path::new("deploy.zip"))),
            PathBuf::from("/tmp/arredobagnomira/deploy.zip")
        );
        assert_eq!(
            resolve_zip_path(out, Some(Path::new("/var/backups/prod.zip"))),
            PathBuf::from("/var/backups/prod.zip")
        );
    }

    #[test]
    fn packages_site_excluding_tool_reports_os_junk_and_self_idempotently() {
        let tmp = TempDir::new().unwrap();
        let site_dir = tmp.path().join("mio-sito");
        fs::create_dir_all(site_dir.join("contatti")).unwrap();
        fs::create_dir_all(site_dir.join("assets/img")).unwrap();
        fs::create_dir_all(site_dir.join("downloads")).unwrap();

        fs::write(site_dir.join("index.html"), "<html><body>Home</body></html>").unwrap();
        fs::write(
            site_dir.join("contatti/index.html"),
            "<html><body>Contatti</body></html>",
        )
        .unwrap();
        fs::write(site_dir.join("assets/img/logo.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
        // A legitimate downloadable zip hosted by the site itself must be preserved.
        fs::write(site_dir.join("downloads/brochure.zip"), b"PK\x03\x04dummy").unwrap();

        // Non-production files that must be excluded.
        fs::write(site_dir.join("migration-report.json"), "{}").unwrap();
        fs::write(site_dir.join("migration-report.html"), "<html>report</html>").unwrap();
        fs::write(site_dir.join("forms-map.json"), "{}").unwrap();
        fs::write(site_dir.join(".DS_Store"), b"junk").unwrap();
        fs::write(site_dir.join("assets/.DS_Store"), b"junk").unwrap();
        fs::write(site_dir.join("assets/._logo.png"), b"junk").unwrap();
        fs::write(site_dir.join("Thumbs.db"), b"junk").unwrap();

        let cfg = ZipConfig {
            output_dir: site_dir.clone(),
            zip_name: None,
            report_path: None,
        };

        let first = package_site_zip_sync(&cfg).unwrap();
        assert_eq!(first.zip_path, site_dir.join("mio-sito.zip"));
        assert_eq!(first.files_added, 4);
        assert_eq!(first.files_skipped, 7);

        // Re-running must exclude the existing mio-sito.zip itself and keep the exact same 4 entries.
        let second = package_site_zip_sync(&cfg).unwrap();
        assert_eq!(second.files_added, 4);
        assert_eq!(second.files_skipped, 8); // 7 junk/reports + existing mio-sito.zip

        let file = File::open(&second.zip_path).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        names.sort();

        assert_eq!(
            names,
            vec![
                "assets/img/logo.png",
                "contatti/index.html",
                "downloads/brochure.zip",
                "index.html",
            ]
        );

        let mut index_entry = archive.by_name("index.html").unwrap();
        assert_eq!(index_entry.compression(), CompressionMethod::Deflated);
        let mut content = String::new();
        index_entry.read_to_string(&mut content).unwrap();
        assert_eq!(content, "<html><body>Home</body></html>");
        drop(index_entry);

        let png_entry = archive.by_name("assets/img/logo.png").unwrap();
        assert_eq!(png_entry.compression(), CompressionMethod::Stored);
    }
}
