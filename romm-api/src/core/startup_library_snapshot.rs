//! Compact on-disk snapshot of library **metadata** (platforms + merged collections).
//!
//! Used by the TUI to paint the library screen immediately on entry while a
//! background refresh reconciles with the API. Full ROM lists remain on-demand
//! and continue to use [`crate::core::cache::RomCache`].

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::client::RommClient;
use crate::endpoints::collections::{
    merge_all_collection_sources, ListCollections, ListSmartCollections, ListVirtualCollections,
};
use crate::endpoints::platforms::ListPlatforms;
use crate::types::{Collection, Platform};

const SNAPSHOT_VERSION: u32 = 1;
const DEFAULT_FILE: &str = "library-metadata-snapshot.json";

/// On-disk JSON envelope.
#[derive(Debug, Serialize, Deserialize)]
struct SnapshotFile {
    version: u32,
    /// Unix timestamp (seconds) when saved.
    saved_at_secs: u64,
    platforms: Vec<Platform>,
    collections: Vec<Collection>,
    #[serde(default)]
    collection_digest: Vec<CollectionDigestEntry>,
}

/// Compact digest used to quickly detect collection-summary changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionDigestEntry {
    pub key: String,
    pub rom_count: u64,
}

/// Result of a live metadata fetch (background or cold path).
#[derive(Debug, Clone)]
pub struct LibraryMetadataFetch {
    pub platforms: Vec<Platform>,
    pub collections: Vec<Collection>,
    pub collection_digest: Vec<CollectionDigestEntry>,
    pub warnings: Vec<String>,
}

/// Load a snapshot from disk if present and valid.
pub fn load_snapshot() -> Option<LibraryMetadataFetch> {
    let path = snapshot_path();
    let data = std::fs::read_to_string(&path).ok()?;
    let file: SnapshotFile = serde_json::from_str(&data).ok()?;
    if file.version != SNAPSHOT_VERSION {
        return None;
    }
    let collection_digest = if file.collection_digest.is_empty() {
        build_collection_digest_from_collections(&file.collections)
    } else {
        file.collection_digest.clone()
    };
    Some(LibraryMetadataFetch {
        platforms: file.platforms,
        collections: file.collections,
        collection_digest,
        warnings: Vec::new(),
    })
}

/// Persist merged metadata for next startup.
pub fn save_snapshot(platforms: &[Platform], collections: &[Collection]) {
    let path = snapshot_path();
    let file = SnapshotFile {
        version: SNAPSHOT_VERSION,
        saved_at_secs: unix_now_secs(),
        platforms: platforms.to_vec(),
        collections: collections.to_vec(),
        collection_digest: build_collection_digest_from_collections(collections),
    };
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            tracing::warn!(
                "Failed to create library metadata snapshot directory {:?}: {}",
                parent,
                err
            );
            return;
        }
    }
    match serde_json::to_string(&file) {
        Ok(json) => {
            if let Err(err) = std::fs::write(&path, json) {
                tracing::warn!(
                    "Failed to write library metadata snapshot {:?}: {}",
                    path.display(),
                    err
                );
            }
        }
        Err(err) => tracing::warn!("Failed to serialize library metadata snapshot: {}", err),
    }
}

/// Effective path to the snapshot file.
pub fn snapshot_effective_path() -> PathBuf {
    snapshot_path()
}

fn snapshot_path() -> PathBuf {
    if let Ok(p) = std::env::var("ROMM_LIBRARY_METADATA_SNAPSHOT_PATH") {
        return PathBuf::from(p);
    }
    if let Ok(dir) = std::env::var("ROMM_TEST_LIBRARY_SNAPSHOT_DIR") {
        return PathBuf::from(dir).join(DEFAULT_FILE);
    }
    default_snapshot_path()
}

fn default_snapshot_path() -> PathBuf {
    if let Some(dir) = dirs::cache_dir() {
        return dir.join("romm-cli").join(DEFAULT_FILE);
    }
    PathBuf::from(DEFAULT_FILE)
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Build a lightweight digest keyed by collection identity (manual/smart/virtual).
pub fn build_collection_digest_from_collections(
    collections: &[Collection],
) -> Vec<CollectionDigestEntry> {
    collections
        .iter()
        .map(|c| CollectionDigestEntry {
            key: if c.is_virtual {
                format!("virtual:{}", c.virtual_id.clone().unwrap_or_default())
            } else if c.is_smart {
                format!("smart:{}", c.id)
            } else {
                format!("manual:{}", c.id)
            },
            rom_count: c.rom_count.unwrap_or(0),
        })
        .collect()
}

/// Fetch platforms and merged collections from the API (same behavior as the
/// former synchronous TUI main-menu path, including virtual collection timeout).
pub async fn fetch_merged_library_metadata(client: &RommClient) -> LibraryMetadataFetch {
    use std::time::Duration;

    let mut warnings = Vec::new();

    let platforms = match client.call(&ListPlatforms).await {
        Ok(p) => p,
        Err(e) => {
            warnings.push(format!("GET /api/platforms: {}", e.redacted_for_log()));
            Vec::new()
        }
    };

    let manual = match client.call(&ListCollections).await {
        Ok(c) => c.into_vec(),
        Err(e) => {
            warnings.push(format!("GET /api/collections: {}", e.redacted_for_log()));
            Vec::new()
        }
    };
    let smart = match client.call(&ListSmartCollections).await {
        Ok(c) => c.into_vec(),
        Err(e) => {
            warnings.push(format!(
                "GET /api/collections/smart: {}",
                e.redacted_for_log()
            ));
            Vec::new()
        }
    };
    let virtual_rows =
        match tokio::time::timeout(Duration::from_secs(3), client.call(&ListVirtualCollections))
            .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                warnings.push(format!(
                    "GET /api/collections/virtual?type=all: {}",
                    e.redacted_for_log()
                ));
                Vec::new()
            }
            Err(_) => {
                warnings
                    .push("GET /api/collections/virtual?type=all: timed out after 3s".to_string());
                Vec::new()
            }
        };

    let collections = merge_all_collection_sources(manual, smart, virtual_rows);

    LibraryMetadataFetch {
        platforms,
        collection_digest: build_collection_digest_from_collections(&collections),
        collections,
        warnings,
    }
}

/// Stage-A refresh: collections summary only (manual/smart/virtual merge).
pub async fn fetch_collection_summaries(client: &RommClient) -> LibraryMetadataFetch {
    let mut warnings = Vec::new();
    let manual = match client.call(&ListCollections).await {
        Ok(c) => c.into_vec(),
        Err(e) => {
            warnings.push(format!("GET /api/collections: {}", e.redacted_for_log()));
            Vec::new()
        }
    };
    let smart = match client.call(&ListSmartCollections).await {
        Ok(c) => c.into_vec(),
        Err(e) => {
            warnings.push(format!(
                "GET /api/collections/smart: {}",
                e.redacted_for_log()
            ));
            Vec::new()
        }
    };
    let virtual_rows = match client.call(&ListVirtualCollections).await {
        Ok(v) => v,
        Err(e) => {
            warnings.push(format!(
                "GET /api/collections/virtual?type=all: {}",
                e.redacted_for_log()
            ));
            Vec::new()
        }
    };
    let collections = merge_all_collection_sources(manual, smart, virtual_rows);

    LibraryMetadataFetch {
        // Stage-A intentionally skips platform refresh for faster collection-first UI updates.
        platforms: Vec::new(),
        collection_digest: build_collection_digest_from_collections(&collections),
        collections,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::RommClient;
    use crate::config::{default_theme_id, AuthConfig, Config, ExtrasDefaults};
    use crate::types::Collection;
    use std::sync::{Mutex, MutexGuard, OnceLock};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    struct TestEnv {
        _guard: MutexGuard<'static, ()>,
    }

    impl TestEnv {
        fn new() -> Self {
            let guard = env_lock().lock().expect("env lock");
            std::env::remove_var("ROMM_LIBRARY_METADATA_SNAPSHOT_PATH");
            std::env::remove_var("ROMM_TEST_LIBRARY_SNAPSHOT_DIR");
            Self { _guard: guard }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            std::env::remove_var("ROMM_LIBRARY_METADATA_SNAPSHOT_PATH");
            std::env::remove_var("ROMM_TEST_LIBRARY_SNAPSHOT_DIR");
        }
    }

    fn sample_fetch() -> LibraryMetadataFetch {
        LibraryMetadataFetch {
            platforms: vec![Platform {
                id: 1,
                slug: "nes".into(),
                fs_slug: "nes".into(),
                rom_count: 2,
                name: "NES".into(),
                igdb_slug: None,
                moby_slug: None,
                hltb_slug: None,
                custom_name: None,
                igdb_id: None,
                sgdb_id: None,
                moby_id: None,
                launchbox_id: None,
                ss_id: None,
                ra_id: None,
                hasheous_id: None,
                tgdb_id: None,
                flashpoint_id: None,
                category: None,
                generation: None,
                family_name: None,
                family_slug: None,
                url: None,
                url_logo: None,
                firmware: vec![],
                aspect_ratio: None,
                created_at: "".into(),
                updated_at: "".into(),
                fs_size_bytes: 0,
                is_unidentified: false,
                is_identified: true,
                missing_from_fs: false,
                display_name: Some("Nintendo Entertainment System".into()),
            }],
            collections: vec![Collection {
                id: 10,
                name: "Favorites".into(),
                collection_type: None,
                rom_count: Some(1),
                is_smart: false,
                is_virtual: false,
                virtual_id: None,
            }],
            collection_digest: vec![CollectionDigestEntry {
                key: "manual:10".into(),
                rom_count: 1,
            }],
            warnings: vec![],
        }
    }

    fn test_client(base_url: String) -> RommClient {
        RommClient::new(
            &Config {
                base_url,
                download_dir: ".".to_string(),
                use_https: false,
                auth: Some(AuthConfig::Bearer {
                    token: "client-token".to_string(),
                }),
                extras_defaults: ExtrasDefaults::default(),
                save_sync: Default::default(),
                roms_layout: Default::default(),
                theme: default_theme_id(),
                tui_layout: Default::default(),
            },
            false,
        )
        .expect("client")
    }

    #[tokio::test]
    async fn metadata_fetch_warnings_omit_api_response_body_secrets() {
        let server = MockServer::start().await;
        let leaked = "proxy echoed Authorization: Bearer leaked-token-value";

        Mock::given(method("GET"))
            .and(path("/api/platforms"))
            .respond_with(ResponseTemplate::new(401).set_body_string(leaked))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/collections"))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/collections/smart"))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/collections/virtual"))
            .and(query_param("type", "all"))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
            .mount(&server)
            .await;

        let fetch = fetch_merged_library_metadata(&test_client(server.uri())).await;
        let warnings = fetch.warnings.join("\n");
        assert!(warnings.contains("GET /api/platforms"), "{warnings}");
        assert!(warnings.contains("401"), "{warnings}");
        assert!(!warnings.contains("leaked-token-value"), "{warnings}");
        assert!(!warnings.contains("Authorization"), "{warnings}");
    }

    #[test]
    fn save_and_load_round_trip() {
        let _env = TestEnv::new();
        let dir = std::env::temp_dir().join(format!(
            "romm-lib-snap-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ROMM_TEST_LIBRARY_SNAPSHOT_DIR", &dir);

        let fetch = sample_fetch();
        save_snapshot(&fetch.platforms, &fetch.collections);

        let loaded = load_snapshot().expect("snapshot should load");
        assert_eq!(loaded.platforms.len(), 1);
        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.platforms[0].id, 1);
        assert_eq!(loaded.collections[0].id, 10);
        assert_eq!(loaded.collection_digest.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_returns_none() {
        let _env = TestEnv::new();
        let dir = std::env::temp_dir().join(format!(
            "romm-lib-snap-bad-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ROMM_TEST_LIBRARY_SNAPSHOT_DIR", &dir);
        let path = dir.join(DEFAULT_FILE);
        std::fs::write(&path, b"not json {{{").unwrap();
        assert!(load_snapshot().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_version_returns_none() {
        let _env = TestEnv::new();
        let dir = std::env::temp_dir().join(format!(
            "romm-lib-snap-ver-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ROMM_TEST_LIBRARY_SNAPSHOT_DIR", &dir);
        let path = dir.join(DEFAULT_FILE);
        let bad = serde_json::json!({
            "version": 999,
            "saved_at_secs": 0,
            "platforms": [],
            "collections": []
        });
        std::fs::write(&path, bad.to_string()).unwrap();
        assert!(load_snapshot().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
