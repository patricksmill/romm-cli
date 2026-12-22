//! HTTP download, URL fallback, and finalize helpers.

use crate::client::RommClient;
use crate::core::extras::DownloadTarget;
use crate::error::DownloadError;
use std::path::{Path, PathBuf};

pub async fn prepare_download_target_destination(
    target: &DownloadTarget,
) -> Result<bool, DownloadError> {
    let Some(expected_size) = target.expected_size_bytes else {
        return Ok(false);
    };
    if expected_size == 0 {
        return Ok(false);
    }

    let Ok(metadata) = tokio::fs::metadata(&target.destination).await else {
        return Ok(false);
    };
    let current_size = metadata.len();
    if current_size == expected_size {
        return Ok(true);
    }
    tracing::debug!(
        "download target {} has {} bytes, expected {}; preserving until replacement succeeds",
        target.destination.display(),
        current_size,
        expected_size
    );
    Ok(false)
}

/// Download a target, trying alternate RomM file URL shapes on HTTP 404.
pub async fn download_target_with_fallback<F, C>(
    client: &RommClient,
    target: &DownloadTarget,
    mut is_cancelled: C,
    on_progress: &mut F,
) -> Result<(), DownloadError>
where
    F: FnMut(u64, u64) + Send,
    C: FnMut(u64, u64) -> bool + Send,
{
    let urls = candidate_download_urls(target);
    let mut last_err: Option<DownloadError> = None;
    for url in urls {
        let verified_temp = expected_download_size(target).map(|_| verified_temp_path(target));
        let download_path = verified_temp.as_deref().unwrap_or(&target.destination);
        match client
            .download_url_with_query_with_cancel(
                &url,
                &target.source_query,
                download_path,
                &mut is_cancelled,
                on_progress,
            )
            .await
        {
            Ok(()) => {
                if let Some(temp_path) = verified_temp {
                    let expected_size = expected_download_size(target).expect("checked above");
                    if let Err(err) =
                        verify_download_path_size(&temp_path, &target.destination, expected_size)
                            .await
                    {
                        let _ = tokio::fs::remove_file(&temp_path).await;
                        return Err(err);
                    }
                    return replace_verified_download(&temp_path, &target.destination).await;
                }
                return Ok(());
            }
            Err(err) => {
                if let Some(temp_path) = verified_temp {
                    let _ = tokio::fs::remove_file(temp_path).await;
                }
                if !err.is_not_found() {
                    return Err(err);
                }
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or(DownloadError::FailedWithoutDetails))
}

fn expected_download_size(target: &DownloadTarget) -> Option<u64> {
    target.expected_size_bytes.filter(|size| *size > 0)
}

fn verified_temp_path(target: &DownloadTarget) -> PathBuf {
    let parent = target
        .destination
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .destination
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!(".{name}.{}-{nonce}.verified", std::process::id()))
}

async fn verify_download_path_size(
    path: &Path,
    final_path: &Path,
    expected_size: u64,
) -> Result<(), DownloadError> {
    let actual_size = tokio::fs::metadata(path)
        .await
        .map_err(|e| DownloadError::IoContext {
            context: format!("verify downloaded file size {}", path.display()),
            source: e,
        })?
        .len();
    if actual_size == expected_size {
        return Ok(());
    }

    Err(DownloadError::Unexpected(format!(
        "downloaded file {} is {actual_size} bytes, expected {expected_size} bytes",
        final_path.display()
    )))
}

async fn replace_verified_download(temp_path: &Path, dest: &Path) -> Result<(), DownloadError> {
    match tokio::fs::rename(temp_path, dest).await {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if tokio::fs::metadata(dest).await.is_err() {
                return Err(rename_failed(temp_path, dest, first_err));
            }

            let backup_path = verified_backup_path(dest);
            tokio::fs::rename(dest, &backup_path)
                .await
                .map_err(|e| DownloadError::IoContext {
                    context: format!("move existing download aside {}", dest.display()),
                    source: e,
                })?;

            match tokio::fs::rename(temp_path, dest).await {
                Ok(()) => {
                    let _ = tokio::fs::remove_file(&backup_path).await;
                    Ok(())
                }
                Err(err) => {
                    let _ = tokio::fs::rename(&backup_path, dest).await;
                    Err(rename_failed(temp_path, dest, err))
                }
            }
        }
    }
}

fn verified_backup_path(dest: &Path) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!(".{name}.{}-{nonce}.backup", std::process::id()))
}

fn rename_failed(temp_path: &Path, dest: &Path, source: std::io::Error) -> DownloadError {
    DownloadError::IoContext {
        context: format!(
            "move verified download {} to {}",
            temp_path.display(),
            dest.display()
        ),
        source,
    }
}

pub(crate) fn candidate_download_urls(target: &DownloadTarget) -> Vec<String> {
    let mut out = vec![target.source_url.clone()];
    if let Some((file_id, file_name)) = parse_current_rom_file_content_path(&target.source_url) {
        out.push(format!("/api/romsfiles/{file_id}/content/{file_name}"));
        out.push(format!("/api/roms/files/{file_id}/content/{file_name}"));
    } else if let Some((file_id, file_name)) = parse_romsfiles_path(&target.source_url) {
        out.push(format!("/api/roms/{file_id}/files/content/{file_name}"));
        out.push(format!("/api/roms/files/{file_id}/content/{file_name}"));
    } else if let Some((file_id, file_name)) = parse_legacy_roms_files_path(&target.source_url) {
        out.push(format!("/api/roms/{file_id}/files/content/{file_name}"));
        out.push(format!("/api/romsfiles/{file_id}/content/{file_name}"));
    }
    dedupe_preserve_order(out)
}

fn parse_current_rom_file_content_path(url: &str) -> Option<(String, String)> {
    let prefix = "/api/roms/";
    let marker = "/files/content/";
    let rest = url.strip_prefix(prefix)?;
    let (id, name) = rest.split_once(marker)?;
    Some((id.to_string(), name.to_string()))
}

fn parse_romsfiles_path(url: &str) -> Option<(String, String)> {
    let prefix = "/api/romsfiles/";
    let marker = "/content/";
    let rest = url.strip_prefix(prefix)?;
    let (id, name) = rest.split_once(marker)?;
    Some((id.to_string(), name.to_string()))
}

fn parse_legacy_roms_files_path(url: &str) -> Option<(String, String)> {
    let prefix = "/api/roms/files/";
    let marker = "/content/";
    let rest = url.strip_prefix(prefix)?;
    let (id, name) = rest.split_once(marker)?;
    Some((id.to_string(), name.to_string()))
}

fn dedupe_preserve_order(urls: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for u in urls {
        if seen.insert(u.clone()) {
            out.push(u);
        }
    }
    out
}

#[cfg(test)]
use crate::core::path_segment::{JoinSegment, PathSegment};

#[cfg(test)]
pub(crate) fn sanitized_final_filename(fs_name: &str, rom_id: u64) -> PathSegment {
    PathSegment::sanitize(fs_name, &format!("rom-{rom_id}.zip"))
}

#[cfg(test)]
pub(crate) fn final_download_path_for_rom(
    roms_dir: &std::path::Path,
    rom: &crate::types::Rom,
) -> std::path::PathBuf {
    let platform_slug = rom
        .platform_fs_slug
        .clone()
        .or_else(|| rom.platform_slug.clone())
        .unwrap_or_else(|| format!("platform-{}", rom.platform_id));
    let fallback = format!("platform-{}", rom.platform_id);
    let console_dir = roms_dir.join_segment(&PathSegment::sanitize(&platform_slug, &fallback));
    console_dir.join_segment(&sanitized_final_filename(&rom.fs_name, rom.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::extras::{DownloadAssetKind, DownloadTarget};

    fn temp_path(label: &str) -> std::path::PathBuf {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        std::env::temp_dir().join(format!("romm-download-{label}-{}-{ts}", std::process::id()))
    }

    fn target(destination: std::path::PathBuf, expected_size_bytes: Option<u64>) -> DownloadTarget {
        DownloadTarget {
            kind: DownloadAssetKind::RomFile,
            title: "file".into(),
            source_url: "/api/roms/1/files/content/file.bin".into(),
            source_query: Vec::new(),
            destination,
            expected_size_bytes,
        }
    }

    #[tokio::test]
    async fn prepare_target_preserves_undersized_existing_file_until_replacement() {
        let path = temp_path("undersized");
        std::fs::write(&path, b"OLD").expect("write stale partial");
        let target = target(path.clone(), Some(7));

        let already_present = prepare_download_target_destination(&target)
            .await
            .expect("prepare target");

        assert!(!already_present);
        assert_eq!(
            std::fs::read(&path).expect("existing file"),
            b"OLD",
            "prepare must keep the old file until a replacement is verified"
        );
        let _ = std::fs::remove_file(path);
    }
}
