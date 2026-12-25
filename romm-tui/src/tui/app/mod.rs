//! Application state and TUI event loop.
//!
//! Submodules:
//! - [`background`] — async task spawn/poll
//! - [`handlers`] — per-screen key handlers
//! - [`run`] — terminal event loop
//! - [`render`] — frame drawing
//! - [`rom_load`] — ROM fetch and prefetch scheduling

mod background;
pub(crate) mod event;
mod handlers;
mod render;
mod rom_load;
mod run;
mod update;

#[cfg(test)]
mod tests;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use romm_api::types::RomList;
use std::collections::{HashMap, HashSet, VecDeque};

use romm_api::client::RommClient;
use romm_api::config::{auth_for_persist_merge, config_cache_scope, Config};
use romm_api::core::cache::{RomCache, RomCacheKey};
use romm_api::core::download::DownloadManager;
use romm_api::core::library_scan::ScanCacheInvalidate;
use romm_api::endpoints::roms::GetRoms;
use romm_api::feature_compat::{
    AchievementsCompatibility, MetadataEditCompatibility, SaveSyncCompatibility,
};
use romm_api::update::UpdateStatus;

use super::screens::connected_splash::StartupSplash;
use super::screens::{
    DownloadScreen, GameDetailScreen, LibraryBrowseScreen, MetadataMatchScreen, SearchScreen,
    SettingsScreen,
};
use super::theme::resolve_theme_or_default;
use ratatui_themekit::Theme;

use background::types::{
    AchievementLoadDone, CollectionPrefetchDone, CoverLoadDone, DeferredLoadRoms, DeviceListDone,
    LibraryMetadataRefreshDone, LibraryUploadComplete, MetadataApplyDone, MetadataSearchDone,
    PlatformListDone, RomLoadDone, SaveDownloadDone, SaveListDone, SaveScreenshotLoadDone,
    SaveUploadDone, SearchLoadDone, StartupUpdatePrompt, SyncPushPullDone,
};

/// All possible high-level screens in the TUI.
///
/// `App` holds exactly one of these at a time and delegates both
/// rendering and key handling based on the current variant.
pub enum AppScreen {
    LibraryBrowse(Box<LibraryBrowseScreen>),
    Search(SearchScreen),
    Settings(Box<SettingsScreen>),
    GameDetail(Box<GameDetailScreen>),
    MetadataMatch(Box<MetadataMatchScreen>),
    Download(DownloadScreen),
    SetupWizard(Box<crate::tui::screens::setup_wizard::SetupWizard>),
}

/// Root application object for the TUI.
///
/// Owns shared services (`RommClient`, `RomCache`, `DownloadManager`)
/// as well as the currently active [`AppScreen`].
pub struct App {
    pub screen: AppScreen,
    client: RommClient,
    config: Config,
    config_reset_pending_restart: bool,
    /// RomM server version from `GET /api/heartbeat` (`SYSTEM.VERSION`), if available.
    server_version: Option<String>,
    save_sync_compat: SaveSyncCompatibility,
    metadata_edit_compat: MetadataEditCompatibility,
    achievements_compat: AchievementsCompatibility,
    rom_cache: RomCache,
    /// In-memory mid-pagination pages; disk cache stays complete-only.
    rom_partials: HashMap<RomCacheKey, (u64, RomList)>,
    downloads: DownloadManager,
    /// Screen to restore when closing the Download overlay.
    screen_before_download: Option<AppScreen>,
    /// Screen to restore when closing the Search overlay.
    screen_before_search: Option<AppScreen>,
    /// Screen to restore when closing the Settings overlay.
    screen_before_settings: Option<AppScreen>,
    /// Deferred ROM load: (cache_key, api_request, expected_rom_count, context, start).
    deferred_load_roms: Option<DeferredLoadRoms>,
    /// Brief “connected” banner after setup or when the server responds to heartbeat.
    startup_splash: Option<StartupSplash>,
    pub global_error: Option<String>,
    pub global_notice: Option<String>,
    show_keyboard_help: bool,
    keyboard_help_scroll: u16,
    startup_update_prompt: Option<StartupUpdatePrompt>,
    /// Receives completed background metadata refreshes for the library screen.
    library_metadata_rx: Option<tokio::sync::mpsc::UnboundedReceiver<LibraryMetadataRefreshDone>>,
    /// Incremented each time a new refresh is spawned; stale completions are ignored.
    library_metadata_refresh_gen: u64,
    collection_prefetch_rx: tokio::sync::mpsc::UnboundedReceiver<CollectionPrefetchDone>,
    collection_prefetch_tx: tokio::sync::mpsc::UnboundedSender<CollectionPrefetchDone>,
    collection_prefetch_queue: VecDeque<(RomCacheKey, GetRoms, u64)>,
    collection_prefetch_queued_keys: HashSet<RomCacheKey>,
    collection_prefetch_inflight_keys: HashSet<RomCacheKey>,
    /// Latest generation for primary ROM loads; completions with a lower gen are ignored.
    rom_load_gen: u64,
    rom_load_rx: tokio::sync::mpsc::UnboundedReceiver<RomLoadDone>,
    rom_load_tx: tokio::sync::mpsc::UnboundedSender<RomLoadDone>,
    rom_load_task: Option<tokio::task::JoinHandle<()>>,
    /// Latest generation for global search loads; completions with a lower gen are ignored.
    search_load_gen: u64,
    search_load_rx: tokio::sync::mpsc::UnboundedReceiver<SearchLoadDone>,
    search_load_tx: tokio::sync::mpsc::UnboundedSender<SearchLoadDone>,
    search_load_task: Option<tokio::task::JoinHandle<()>>,
    cover_load_rx: tokio::sync::mpsc::UnboundedReceiver<CoverLoadDone>,
    cover_load_tx: tokio::sync::mpsc::UnboundedSender<CoverLoadDone>,
    cover_load_task: Option<tokio::task::JoinHandle<()>>,
    save_screenshot_rx: tokio::sync::mpsc::UnboundedReceiver<SaveScreenshotLoadDone>,
    save_screenshot_tx: tokio::sync::mpsc::UnboundedSender<SaveScreenshotLoadDone>,
    save_screenshot_task: Option<tokio::task::JoinHandle<()>>,
    /// Receives `Ok(())` when a background `scan_library` (with wait) finishes successfully.
    library_scan_rx:
        Option<tokio::sync::mpsc::UnboundedReceiver<Result<(), romm_api::error::RommError>>>,
    library_scan_inflight: bool,
    /// Cache policy applied when the current background scan completes successfully.
    library_scan_pending_invalidate: Option<ScanCacheInvalidate>,
    /// After a successful server scan, force ROM list reload once metadata refresh completes.
    force_rom_reload_after_metadata: bool,
    /// Background chunked ROM upload to the selected platform.
    library_upload_inflight: bool,
    library_upload_progress_rx: Option<tokio::sync::mpsc::UnboundedReceiver<(u64, u64)>>,
    library_upload_done_rx: Option<
        tokio::sync::mpsc::UnboundedReceiver<
            Result<LibraryUploadComplete, romm_api::error::RommError>,
        >,
    >,
    save_list_rx: tokio::sync::mpsc::UnboundedReceiver<SaveListDone>,
    save_list_tx: tokio::sync::mpsc::UnboundedSender<SaveListDone>,
    achievement_load_gen: u64,
    achievement_load_rx: tokio::sync::mpsc::UnboundedReceiver<AchievementLoadDone>,
    achievement_load_tx: tokio::sync::mpsc::UnboundedSender<AchievementLoadDone>,
    save_upload_rx: tokio::sync::mpsc::UnboundedReceiver<SaveUploadDone>,
    save_upload_tx: tokio::sync::mpsc::UnboundedSender<SaveUploadDone>,
    save_download_rx: tokio::sync::mpsc::UnboundedReceiver<SaveDownloadDone>,
    save_download_tx: tokio::sync::mpsc::UnboundedSender<SaveDownloadDone>,
    /// Incremented for each metadata picker/search session; stale search completions are ignored.
    metadata_search_gen: u64,
    metadata_search_rx: tokio::sync::mpsc::UnboundedReceiver<MetadataSearchDone>,
    metadata_search_tx: tokio::sync::mpsc::UnboundedSender<MetadataSearchDone>,
    /// ROM ids with a metadata match/unmatch PUT currently in flight.
    metadata_apply_inflight_roms: HashSet<u64>,
    metadata_apply_rx: tokio::sync::mpsc::UnboundedReceiver<MetadataApplyDone>,
    metadata_apply_tx: tokio::sync::mpsc::UnboundedSender<MetadataApplyDone>,
    device_list_rx: tokio::sync::mpsc::UnboundedReceiver<DeviceListDone>,
    device_list_tx: tokio::sync::mpsc::UnboundedSender<DeviceListDone>,
    platform_list_rx: tokio::sync::mpsc::UnboundedReceiver<PlatformListDone>,
    platform_list_tx: tokio::sync::mpsc::UnboundedSender<PlatformListDone>,
    sync_push_pull_rx: tokio::sync::mpsc::UnboundedReceiver<SyncPushPullDone>,
    sync_push_pull_tx: tokio::sync::mpsc::UnboundedSender<SyncPushPullDone>,
    /// Post-paint OpenAPI / heartbeat / update-check completion.
    startup_bootstrap_rx:
        Option<tokio::sync::mpsc::UnboundedReceiver<background::types::StartupBootstrapDone>>,
    theme: Box<dyn Theme>,
}

impl App {
    fn blocks_global_chord_shortcuts(&self) -> bool {
        self.startup_splash.is_some()
            || self.startup_update_prompt.is_some()
            || self.global_error.is_some()
            || self.global_notice.is_some()
            || self.typing_in_text_field()
    }

    /// True while the active screen is accepting typed text (global overlay keys route to the field instead).
    fn typing_in_text_field(&self) -> bool {
        match &self.screen {
            AppScreen::Search(_) | AppScreen::SetupWizard(_) => true,
            AppScreen::Settings(s) => {
                s.editing
                    || s.path_picker.is_some()
                    || s.console_path_picker.is_some()
                    || s.console_picker_open
                    || s.device_picker_open
                    || s.confirm.is_some()
            }
            AppScreen::LibraryBrowse(lib) => {
                lib.any_upload_prompt_open() || lib.any_search_bar_open()
            }
            AppScreen::MetadataMatch(m) => m.is_query_input(),
            _ => false,
        }
    }

    fn blocks_global_d_shortcut(&self) -> bool {
        self.typing_in_text_field()
            || self.library_upload_inflight
            || self.startup_splash.is_some()
            || self.startup_update_prompt.is_some()
            || self.global_error.is_some()
            || self.global_notice.is_some()
    }

    fn blocks_global_slash_shortcut(&self) -> bool {
        self.typing_in_text_field()
            || self.startup_splash.is_some()
            || self.startup_update_prompt.is_some()
            || self.global_error.is_some()
            || self.global_notice.is_some()
    }

    fn blocks_global_comma_shortcut(&self) -> bool {
        self.typing_in_text_field()
            || self.startup_splash.is_some()
            || self.startup_update_prompt.is_some()
            || self.global_error.is_some()
            || self.global_notice.is_some()
    }

    fn allows_global_question_help(&self) -> bool {
        !self.typing_in_text_field()
            && self.startup_splash.is_none()
            && self.startup_update_prompt.is_none()
    }

    pub(crate) fn is_force_quit_key(key: &crossterm::event::KeyEvent) -> bool {
        key.kind == KeyEventKind::Press
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
    }
    /// Construct a new `App` with fresh cache and empty download list.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: RommClient,
        config: Config,
        save_sync_compat: SaveSyncCompatibility,
        metadata_edit_compat: MetadataEditCompatibility,
        achievements_compat: AchievementsCompatibility,
        server_version: Option<String>,
        startup_splash: Option<StartupSplash>,
        startup_update: Option<UpdateStatus>,
    ) -> Self {
        let (prefetch_tx, prefetch_rx) = tokio::sync::mpsc::unbounded_channel();
        let (rom_load_tx, rom_load_rx) = tokio::sync::mpsc::unbounded_channel();
        let (search_load_tx, search_load_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cover_load_tx, cover_load_rx) = tokio::sync::mpsc::unbounded_channel();
        let (save_screenshot_tx, save_screenshot_rx) = tokio::sync::mpsc::unbounded_channel();
        let (save_list_tx, save_list_rx) = tokio::sync::mpsc::unbounded_channel();
        let (achievement_load_tx, achievement_load_rx) = tokio::sync::mpsc::unbounded_channel();
        let (save_upload_tx, save_upload_rx) = tokio::sync::mpsc::unbounded_channel();
        let (save_download_tx, save_download_rx) = tokio::sync::mpsc::unbounded_channel();
        let (metadata_search_tx, metadata_search_rx) = tokio::sync::mpsc::unbounded_channel();
        let (metadata_apply_tx, metadata_apply_rx) = tokio::sync::mpsc::unbounded_channel();
        let (device_list_tx, device_list_rx) = tokio::sync::mpsc::unbounded_channel();
        let (platform_list_tx, platform_list_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sync_push_pull_tx, sync_push_pull_rx) = tokio::sync::mpsc::unbounded_channel();
        let theme = resolve_theme_or_default(&config.theme);
        let cache_scope = config_cache_scope(&config);
        Self {
            screen: AppScreen::LibraryBrowse(Box::new(LibraryBrowseScreen::new(
                Vec::new(),
                Vec::new(),
                config.tui_layout.library_left_panel_percent,
            ))),
            client,
            config,
            config_reset_pending_restart: false,
            server_version,
            save_sync_compat,
            metadata_edit_compat,
            achievements_compat,
            rom_cache: RomCache::load_scoped(&cache_scope),
            rom_partials: HashMap::new(),
            downloads: DownloadManager::new(),
            screen_before_download: None,
            screen_before_search: None,
            screen_before_settings: None,
            deferred_load_roms: None,
            startup_splash,
            global_error: None,
            global_notice: None,
            show_keyboard_help: false,
            keyboard_help_scroll: 0,
            startup_update_prompt: startup_update.map(|status| StartupUpdatePrompt {
                status,
                updating: false,
            }),
            library_metadata_rx: None,
            library_metadata_refresh_gen: 0,
            collection_prefetch_rx: prefetch_rx,
            collection_prefetch_tx: prefetch_tx,
            collection_prefetch_queue: VecDeque::new(),
            collection_prefetch_queued_keys: HashSet::new(),
            collection_prefetch_inflight_keys: HashSet::new(),
            rom_load_gen: 0,
            rom_load_rx,
            rom_load_tx,
            rom_load_task: None,
            search_load_gen: 0,
            search_load_rx,
            search_load_tx,
            search_load_task: None,
            cover_load_rx,
            cover_load_tx,
            cover_load_task: None,
            save_screenshot_rx,
            save_screenshot_tx,
            save_screenshot_task: None,
            library_scan_rx: None,
            library_scan_inflight: false,
            library_scan_pending_invalidate: None,
            force_rom_reload_after_metadata: false,
            library_upload_inflight: false,
            library_upload_progress_rx: None,
            library_upload_done_rx: None,
            save_list_rx,
            save_list_tx,
            achievement_load_gen: 0,
            achievement_load_rx,
            achievement_load_tx,
            save_upload_rx,
            save_upload_tx,
            save_download_rx,
            save_download_tx,
            metadata_search_gen: 0,
            metadata_search_rx,
            metadata_search_tx,
            metadata_apply_inflight_roms: HashSet::new(),
            metadata_apply_rx,
            metadata_apply_tx,
            device_list_rx,
            device_list_tx,
            platform_list_rx,
            platform_list_tx,
            sync_push_pull_rx,
            sync_push_pull_tx,
            startup_bootstrap_rx: None,
            theme,
        }
    }
    pub fn set_error(&mut self, err: romm_api::error::RommError) {
        self.global_error = Some(romm_api::error::user_message(&err));
    }

    /// Reapply the theme from persisted in-memory config (discards unsaved preview).
    pub(in crate::tui::app) fn apply_saved_theme(&mut self) {
        self.theme = resolve_theme_or_default(&self.config.theme);
    }

    pub(in crate::tui::app) fn persist_tui_layout(&self) {
        if self.config_reset_pending_restart {
            return;
        }
        let mut config = self.config.clone();
        config.auth = auth_for_persist_merge(config.auth);
        if let Err(e) = romm_api::config::persist_user_config(&config) {
            tracing::warn!("failed to persist TUI panel layout: {e:#}");
        }
    }

    /// Update and persist library selection when the list identity changes.
    pub(in crate::tui::app) fn persist_library_selection_if_changed(&mut self) {
        let AppScreen::LibraryBrowse(ref lib) = self.screen else {
            return;
        };
        let Some(next) = lib.selection_state() else {
            return;
        };
        if self.config.tui_layout.library_selection.as_ref() == Some(&next) {
            return;
        }
        self.config.tui_layout.library_selection = Some(next);
        self.persist_tui_layout();
    }

    #[cfg(test)]
    pub(crate) fn theme_id(&self) -> &str {
        self.theme.id()
    }
    /// Legacy test/helper entry: map key → actions → update.
    pub async fn handle_key_event(&mut self, key: &KeyEvent) -> Result<bool> {
        for action in event::map_key_to_actions(self, key) {
            if self.update(action).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
