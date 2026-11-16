use sqlx::PgPool;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

use crate::application::ports::blob_storage_ports::BlobStorageBackend;
use crate::application::ports::storage_ports::StorageUsagePort;
use crate::common::config::StorageBackendType;
use crate::domain::entities::drive::DriveKind;
use crate::domain::repositories::drive_repository::DriveRepository;
use crate::infrastructure::db::DbPools;

use crate::application::services::admin_settings_service::AdminSettingsService;
use crate::application::services::auth_application_service::AuthApplicationService;
use crate::application::services::storage_settings_service::StorageSettingsService;

use crate::application::ports::file_ports::FileUseCaseFactory;
use crate::application::services::favorites_service::FavoritesService;
use crate::application::services::folder_service::FolderService;
use crate::application::services::i18n_application_service::I18nApplicationService;
use crate::application::services::nextcloud_file_id_service::NextcloudFileIdService;
use crate::application::services::nextcloud_login_flow_service::NextcloudLoginFlowService;
use crate::application::services::people_service::PeopleService;
use crate::application::services::places_service::PlacesService;
use crate::application::services::recent_service::RecentService;
use crate::application::services::search_service::SearchService;
use crate::application::services::share_service::ShareService;
use crate::application::services::trash_service::TrashService;
use crate::application::services::{
    AppFileUseCaseFactory, FileManagementService, FileRetrievalService, FileUploadService,
};
use crate::common::config::AppConfig;
use crate::common::errors::{DomainError, ErrorKind};
use crate::common::locale::LocaleRegistry;
use crate::infrastructure::repositories::pg::SharePgRepository;
use crate::infrastructure::repositories::pg::{
    FileBlobReadRepository, FileBlobWriteRepository, FileMetadataRepository, FolderDbRepository,
    RecentChangesPgRepository, TrashDbRepository,
};
use crate::infrastructure::scheduler::{JobRegistry, SchedulerEngine};
use crate::infrastructure::services::file_content_cache::{
    FileContentCache, FileContentCacheConfig,
};
use crate::infrastructure::services::file_system_i18n_service::FileSystemI18nService;
use crate::infrastructure::services::nextcloud_chunked_upload_service::NextcloudChunkedUploadService;
use crate::infrastructure::services::path_service::PathService;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use crate::infrastructure::services::search_index::content_index_worker::ContentIndexWorker;
use crate::infrastructure::services::search_index::tantivy_content_index::TantivyContentIndex;
use crate::infrastructure::services::trash_cleanup_service::TrashCleanupService;

use crate::application::ports::video_frame_ports::VideoFramePort;
use crate::application::services::app_password_service::AppPasswordService;
use crate::application::services::blob_lifecycle_service::BlobLifecycleService;
use crate::application::services::calendar_service::CalendarService;
use crate::application::services::contact_service::ContactService;
use crate::application::services::device_auth_service::DeviceAuthService;
use crate::application::services::file_lifecycle_service::FileLifecycleService;
use crate::application::services::music_service::MusicService;
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::application::services::wopi_lock_service::WopiLockService;
use crate::application::services::wopi_token_service::WopiTokenService;
use crate::infrastructure::repositories::AppPasswordPgRepository;
use crate::infrastructure::repositories::DeviceCodePgRepository;
use crate::infrastructure::repositories::pg::{
    AddressBookPgRepository, AudioMetadataPgRepository, CalendarEventPgRepository,
    CalendarPgRepository, CalendarTodoPgRepository, ContactGroupPgRepository, ContactPgRepository,
    PlaylistItemPgRepository, PlaylistPgRepository, SessionPgRepository, UserPgRepository,
};
use crate::infrastructure::services::audio_metadata_service::AudioMetadataService;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::chunked_upload_service::ChunkedUploadService;
use crate::infrastructure::services::container_probe_service::ContainerProbe;
use crate::infrastructure::services::ffmpeg_video_frame_service::{
    FfmpegVideoFrameService, NoopVideoFrameService,
};
use crate::infrastructure::services::image_transcode_service::ImageTranscodeService;
use crate::infrastructure::services::jwt_service::JwtTokenService;
use crate::infrastructure::services::media_metadata_service::MediaMetadataService;
use crate::infrastructure::services::password_hasher::Argon2PasswordHasher;
use crate::infrastructure::services::path_resolver_service::PathResolverService;
use crate::infrastructure::services::thumbnail_service::{ThumbnailRefreshHook, ThumbnailService};
use crate::infrastructure::services::wopi_discovery_service::WopiDiscoveryService;
use crate::infrastructure::services::zip_service::ZipService;

/// Factory for the different application components
///
/// This factory centralizes the creation of all application services,
/// ensuring the correct initialization order and resolving circular dependencies.
pub struct AppServiceFactory {
    storage_path: PathBuf,
    locales_path: PathBuf,
    config: AppConfig,
    /// Validated set of locales discovered under `locales_path`. Built
    /// once at factory construction time; consumed by the I18n service
    /// and the `Accept-Language` extractor. See
    /// [`crate::common::locale::LocaleRegistry`] for the discovery rules.
    locale_registry: Arc<LocaleRegistry>,
}

/// What an `AppState` is being built FOR.
///
/// `generate-openapi` builds the REAL service graph, because the shape of
/// the router depends on it — feature flags and which optional services
/// exist decide which sub-routers are mounted, and therefore which
/// operations have declarations. The graph cannot be faked. But its
/// construction-time DATABASE READS can be skipped, and in CI they must
/// be: there is no Postgres there.
pub enum Bootstrap {
    /// Serving requests. Every construction-time read happens and a
    /// failure is fatal — a server that cannot reach its database at boot
    /// should say so loudly rather than start degraded.
    Serving,
    /// Generating the OpenAPI spec. Construction-time reads are skipped
    /// and their defaults used. `main` never passes this.
    SpecOnly,
}

impl AppServiceFactory {
    /// Creates a new service factory
    pub fn new(storage_path: PathBuf, locales_path: PathBuf) -> Self {
        let config = AppConfig::default();
        let locale_registry = Self::build_registry(&locales_path, &config);
        Self {
            storage_path,
            locales_path,
            config,
            locale_registry,
        }
    }

    /// Creates a new service factory with custom configuration
    pub fn with_config(storage_path: PathBuf, locales_path: PathBuf, config: AppConfig) -> Self {
        let locale_registry = Self::build_registry(&locales_path, &config);
        Self {
            storage_path,
            locales_path,
            config,
            locale_registry,
        }
    }

    /// Discover locales from disk at boot. A misconfigured default or
    /// an empty locale directory is treated as a fatal config error —
    /// fail fast so the operator notices at startup rather than when
    /// the first magic-link mail is queued.
    fn build_registry(locales_path: &Path, config: &AppConfig) -> Arc<LocaleRegistry> {
        let registry = LocaleRegistry::discover(locales_path, &config.i18n.default_locale)
            .unwrap_or_else(|e| {
                panic!(
                    "Failed to build locale registry from {}: {}. \
                     Check OXICLOUD_DEFAULT_LOCALE and that static/locales/ \
                     contains valid *.json files.",
                    locales_path.display(),
                    e
                )
            });
        Arc::new(registry)
    }

    /// Gets the configuration
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Gets the storage path
    pub fn storage_path(&self) -> &PathBuf {
        &self.storage_path
    }

    /// Initializes the core system services.
    ///
    /// Requires a `PgPool` because `BlobHandler` stores its index in PostgreSQL.
    /// The `maintenance_pool` is given to `BlobHandler` for long-running
    /// operations (verify_integrity, garbage_collect) so they cannot starve
    /// the primary pool.
    pub async fn create_core_services(
        &self,
        db_pool: &Arc<PgPool>,
        maintenance_pool: &Arc<PgPool>,
    ) -> Result<CoreServices, DomainError> {
        // Path service (still needed for blob storage root + thumbnails)
        let path_service = Arc::new(PathService::new(self.storage_path.clone()));

        // File content cache for ultra-fast file serving (hot files in RAM)
        let file_content_cache = Arc::new(FileContentCache::new(FileContentCacheConfig {
            max_file_size: 10 * 1024 * 1024,   // 10MB max per file
            max_total_size: 512 * 1024 * 1024, // 512MB total cache
            max_entries: 10000,                // Up to 10k files
        }));
        // Publish Prometheus gauges + counters for cache hit-rate and
        // capacity. `metrics` crate is a no-op when the recorder
        // isn't installed, so this spawn is free on deployments
        // without `OXICLOUD_METRICS_LISTEN`.
        file_content_cache.spawn_metrics_sampler();
        tracing::info!("FileContentCache initialized: max 10MB/file, 512MB total, 10k entries");

        // Thumbnail service for thumbnail generation with timeout protection
        let thumbnail_service = Arc::new(
            crate::infrastructure::services::thumbnail_service::ThumbnailService::new(
                &self.storage_path,
                5000,              // max 5000 thumbnails in cache
                100 * 1024 * 1024, // max 100MB cache
                Some(self.config.timeouts.thumbnail_timeout()),
            ),
        );
        // Initialize thumbnail directories
        thumbnail_service.initialize().await?;

        // Chunked upload service for large files (>10MB).
        // Root for both REST (`/api/uploads/...`) and NC (`/dav/uploads/...`)
        // chunked sessions: honour `OXICLOUD_CHUNK_DIR` when set so sysadmins
        // can put session directories on fast storage (NVMe) or on the same
        // filesystem as `.blobs/` (turns the final blob promotion into an
        // atomic rename instead of a cross-FS copy). Falls back to
        // `{storage_path}/.uploads/` when unset — backwards-compatible with
        // every existing deployment.
        let chunk_root = self
            .config
            .storage
            .chunk_dir
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from(&self.storage_path).join(".uploads"));
        let chunked_upload_service = Arc::new(
            crate::infrastructure::services::chunked_upload_service::ChunkedUploadService::new(
                chunk_root.clone(),
            )
            .await,
        );

        // Image transcoding service for automatic WebP conversion
        let image_transcode_service = Arc::new(
            crate::infrastructure::services::image_transcode_service::ImageTranscodeService::new(
                &self.storage_path,
                2000,             // max 2000 transcoded images in cache
                50 * 1024 * 1024, // max 50MB in-memory cache
            ),
        );
        image_transcode_service.initialize().await?;

        // Build blob storage backend.
        //
        // Two paths, chosen by whether `_ENTRIES` (or the legacy
        // synthesis) populated `storage_entries` at parse time:
        //
        // * `storage_entries` non-empty — multi-entry mode
        //   (`docs/plan/storage-multi-entry.md`). Look up the active
        //   entry name in `auth.admin_settings.storage.active_backend_name`,
        //   fall back to the first entry when unset (fresh install,
        //   no admin has picked one yet), fail-fast when the DB
        //   points at a name that isn't declared. Build via the
        //   shared `entry_backend::build_entry_backend` factory so
        //   the encryption decorator is applied uniformly here and
        //   in the migration handler (slice 3).
        //
        // * `storage_entries` empty — no explicit storage config at
        //   all (fresh install without env vars). Use the framework
        //   defaults captured on `config.storage` — matches today's
        //   behaviour so a bare `cargo run` in a dev workspace keeps
        //   working. Encryption never applies here (legacy synthesis
        //   would have created an entry if any legacy var was set).
        let active_backend_kind: StorageBackendType;
        // Track which named entry the LIVE backend was built from so
        // the migration handler can name-compare `target != active`
        // without re-reading the DB. `"legacy"` sentinel for the
        // no-entries branch — the migration handler refuses that
        // target name anyway (no entry exists), which is the correct
        // behaviour for the zero-config path.
        let active_backend_name: String;
        let base_backend: Arc<dyn BlobStorageBackend> = if self.config.storage_entries.is_empty() {
            active_backend_kind = self.config.storage.backend.clone();
            active_backend_name = "legacy".to_string();
            tracing::info!(
                "Storage: no OXICLOUD_STORAGE_ENTRIES declared and no legacy vars — using \
                 framework default (backend={:?}, path={:?})",
                active_backend_kind,
                self.storage_path,
            );
            match active_backend_kind {
                StorageBackendType::S3 => {
                    let s3_config = self
                        .config
                        .storage
                        .s3
                        .as_ref()
                        .expect("S3 config required when OXICLOUD_STORAGE_BACKEND=s3");
                    Arc::new(
                        crate::infrastructure::services::s3_blob_backend::S3BlobBackend::new(
                            s3_config,
                        ),
                    )
                }
                StorageBackendType::Azure => {
                    let az_config = self
                        .config
                        .storage
                        .azure
                        .as_ref()
                        .expect("Azure config required when OXICLOUD_STORAGE_BACKEND=azure");
                    Arc::new(
                        crate::infrastructure::services::azure_blob_backend::AzureBlobBackend::new(
                            az_config,
                        ),
                    )
                }
                StorageBackendType::Local => Arc::new(
                    crate::infrastructure::services::local_blob_backend::LocalBlobBackend::new(
                        &self.storage_path,
                    ),
                ),
            }
        } else {
            use crate::infrastructure::services::entry_backend::{
                ActiveEntry, build_entry_backend, resolve_active_entry,
            };
            let active = resolve_active_entry(db_pool, &self.config.storage_entries)
                .await
                .unwrap_or_else(|e| {
                    panic!("Storage boot failed: {e}");
                });
            let entry = match active {
                ActiveEntry::Explicit(e) => {
                    tracing::info!(
                        "Storage: booting on entry `{}` (from auth.admin_settings.storage.active_backend_name)",
                        e.name,
                    );
                    e
                }
                ActiveEntry::Unset => {
                    // No admin pick yet. Fall back to the first entry
                    // in `_ENTRIES` order. `storage_entries` is
                    // guaranteed non-empty in this branch, so [0] is
                    // safe. Loud info-level log so operators see
                    // which entry was chosen for them.
                    let first = &self.config.storage_entries[0];
                    tracing::info!(
                        "Storage: no active_backend_name set in DB — defaulting to first entry \
                         `{}` (declared first in OXICLOUD_STORAGE_ENTRIES). Set explicitly via \
                         the admin storage tab or `oxicloud storage select <name>` to pin.",
                        first.name,
                    );
                    first
                }
            };
            active_backend_kind = entry.backend.clone();
            active_backend_name = entry.name.clone();
            build_entry_backend(entry, &self.storage_path)
        };
        // Shared mutable handle to the active-entry name. Wrapped
        // here rather than at the field type so the two String
        // literal writes above stay simple; wrapping happens once
        // just before the struct init.
        let active_backend_name = Arc::new(std::sync::RwLock::new(active_backend_name));

        // Stack decorators: timeout → retry → encryption → cache
        // (inner-to-outer).
        //
        // Encryption is applied INSIDE build_entry_backend (per-entry
        // key), so it's already on the base returned above when the
        // entry declared one. The legacy-vars-no-entries branch skips
        // encryption (that path exists only for zero-storage-config
        // installs); if legacy synthesis fired it produced an entry
        // and we're on the entry branch instead.
        //
        // Retry + cache are app-level (config.storage.retry/cache), not
        // per-entry, so they still apply here. `active_backend_kind`
        // gates the "remote-only" decorators the same as before.
        let mut blob_backend: Arc<dyn BlobStorageBackend> = base_backend;
        // Concrete handle to the disk cache, when one is in the stack. `None` for
        // Local backends, where the cache is not built at all — which is also why
        // `backend_cache_cleanup` simply is not registered there: there is no
        // second copy of anything to go stale.
        let mut cache_handle: Option<
            Arc<crate::infrastructure::services::cached_blob_backend::CachedBlobBackend>,
        > = None;

        // Timeout decorator — INNERMOST, and applied to every backend
        // kind including Local.
        //
        // It has to sit below retry: a call that never returns produces
        // no error, so retry has nothing to react to and the job never
        // pauses. Converting the hang into a transient error first is
        // what gives every layer above it something to act on.
        //
        // Unconditional by design. Retry is gated on "not Local" because
        // the kernel already retries local I/O, but a bound that never
        // fires is free, and keeping the chain uniform avoids a class of
        // backend-specific surprise.
        {
            use crate::infrastructure::services::timeout_blob_backend::TimeoutBlobBackend;
            let policy = self.config.storage.timeout.clone();
            if policy.is_enabled() {
                blob_backend = Arc::new(TimeoutBlobBackend::new(blob_backend, policy.clone()));
                tracing::info!(
                    metadata_ms = policy.metadata.map(|d| d.as_millis() as u64),
                    open_ms = policy.open.map(|d| d.as_millis() as u64),
                    write_ms = policy.write.map(|d| d.as_millis() as u64),
                    "Blob storage timeout decorator enabled"
                );
            }
        }

        // Retry decorator (for remote backends)
        if self.config.storage.retry.enabled && active_backend_kind != StorageBackendType::Local {
            use crate::infrastructure::services::retry_blob_backend::{
                RetryBlobBackend, RetryPolicy,
            };
            let policy = RetryPolicy {
                max_retries: self.config.storage.retry.max_retries,
                initial_backoff: std::time::Duration::from_millis(
                    self.config.storage.retry.initial_backoff_ms,
                ),
                max_backoff: std::time::Duration::from_millis(
                    self.config.storage.retry.max_backoff_ms,
                ),
                backoff_multiplier: self.config.storage.retry.backoff_multiplier,
            };
            blob_backend = Arc::new(RetryBlobBackend::new(blob_backend, policy));
            tracing::info!("Blob storage retry decorator enabled");
        }

        // Encryption decorator — legacy path only.
        //
        // When `storage_entries` is non-empty, encryption is already
        // applied inside `build_entry_backend` from the entry's own
        // pair-list (head-pair key). This block is the
        // pre-multi-entry fallback that reads the flat
        // `OXICLOUD_STORAGE_ENCRYPTION_*` vars — reachable only for
        // fresh installs with no explicit storage config at all
        // (legacy synthesis would have created an entry if any legacy
        // var, including the encryption ones, was present).
        if self.config.storage_entries.is_empty() && self.config.storage.encryption.enabled {
            use crate::infrastructure::services::encrypted_blob_backend::EncryptedBlobBackend;
            let key_b64 = self
                .config
                .storage
                .encryption
                .key_base64
                .as_ref()
                .expect("OXICLOUD_STORAGE_ENCRYPTION_KEY required when encryption is enabled");
            let key_bytes =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, key_b64)
                    .expect("OXICLOUD_STORAGE_ENCRYPTION_KEY must be valid base64");
            let key: [u8; 32] = key_bytes.try_into().expect(
                "OXICLOUD_STORAGE_ENCRYPTION_KEY must be exactly 32 bytes (base64 of 32 bytes)",
            );
            blob_backend = Arc::new(EncryptedBlobBackend::new_single_aes(blob_backend, &key));
            tracing::info!("Blob storage encryption decorator enabled (AES-256-GCM) — legacy path");
        }

        // Cache decorator (for remote backends only)
        if self.config.storage.cache.enabled && active_backend_kind != StorageBackendType::Local {
            use crate::infrastructure::services::cached_blob_backend::{
                BlobCacheConfig as CacheCfg, CachedBlobBackend,
            };
            let cache_path = self
                .config
                .storage
                .cache
                .cache_path
                .as_ref()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| self.storage_path.join(".blob-cache"));
            let cfg = CacheCfg {
                cache_dir: cache_path,
                max_cache_bytes: self.config.storage.cache.max_size_bytes,
            };
            // Keep the CONCRETE handle as well as the trait object. The cache is
            // the only layer whose own storage needs sweeping —
            // `backend_cache_cleanup` has to walk its directory and invalidate its
            // index, neither of which is reachable through
            // `dyn BlobStorageBackend`. Coercing it away here (as this did) is
            // what would otherwise force a downcast later.
            let cached = Arc::new(CachedBlobBackend::new(blob_backend, &cfg));
            cache_handle = Some(cached.clone());
            blob_backend = cached;
            tracing::info!("Blob storage LRU disk cache enabled");
        }

        // Wrap the fully-decorated stack in the hot-swap wrapper.
        // Every downstream consumer holds `Arc<dyn BlobStorageBackend>`
        // as before; the wrapper is transparent from their point of
        // view. The `Arc<SwappableBlobBackend>` reference we retain
        // here (stored on `AppState.blob_backend_hot_swap`) is what
        // the migration handler calls `.swap()` on when cutover
        // completes — no restart needed. See
        // `swappable_blob_backend.rs` for the delegation contract.
        let blob_backend_hot_swap = Arc::new(
            crate::infrastructure::services::swappable_blob_backend::SwappableBlobBackend::new(
                blob_backend,
            ),
        );
        let blob_backend: Arc<dyn BlobStorageBackend> = blob_backend_hot_swap.clone();

        // Blob lifecycle — thumbnail disk-file cleanup when blob ref_count hits zero.
        // ThumbnailService (not ThumbnailRefreshHook) is used here to avoid a circular
        // Arc: BlobHandler→BlobLifecycleService→ThumbnailRefreshHook→BlobHandler.
        let blob_lifecycle =
            Arc::new(BlobLifecycleService::new().with_hook(thumbnail_service.clone()));

        // Hold a clone of the fully-decorated blob backend for use by
        // `blobs_consistency` (physical-existence + bit-rot probes)
        // further down the DI chain. Must be captured BEFORE the
        // `blob_handler` construction below because that call moves
        // `blob_backend` into BlobHandler.
        let blob_backend_for_consistency = blob_backend.clone();

        // Deduplication service — PRIMARY blob storage engine (PostgreSQL-backed index)
        let blob_handler = Arc::new(
            crate::infrastructure::services::blob_handler::BlobHandler::new(
                blob_backend,
                db_pool.clone(),
                maintenance_pool.clone(),
            )
            .with_blob_lifecycle(blob_lifecycle),
        );
        blob_handler.initialize().await?;

        // Hand the transcode service its derived tier.
        //
        // Deferred rather than injected at construction because that happens
        // ~240 lines above this, before `BlobHandler` exists, and the
        // retrieval path that needs the transcode service is wired earlier
        // still. Reordering DI to make the dependency a constructor argument
        // would move more than it is worth; the service treats a missing
        // handle as "local cache only", which is exactly its pre-derived-tier
        // behaviour.
        image_transcode_service.attach_dedup(blob_handler.clone());

        // One-time migration: re-chunk pre-CDC whole-file blobs into chunk
        // manifests so Range reads (and, with encryption, partial decrypts)
        // stop paying for the entire blob. No-op once converged.
        //
        // This is also available as the `backend_rechunk` job, which is where
        // it belongs — a job has an admin trigger, run history, findings and a
        // visible cursor, so an operator can answer "has this converged?"
        // without grepping boot logs. `OXICLOUD_LEGACY_RECHUNK` is DEPRECATED
        // for that reason and not because deferring the sweep was wrong:
        // re-reading every blob on a metered backend is a real cost to want
        // control over, but a triggerable job is schedulable by definition and
        // `OXICLOUD_JOBS_STARTUP` already decides what runs at boot. Two knobs
        // for one decision is the defect.
        //
        // Warn while set rather than ignoring it, per the house deprecation
        // path: silently dropping a variable that used to prevent an expensive
        // re-read would surprise exactly the operators who set it deliberately.
        // See `docs/plan/storage-consistency.md` §1b.
        // No spawned task any more: `backend_rechunk` is in the default
        // `OXICLOUD_JOBS_STARTUP`, so the sweep still runs on every boot — but as
        // a job, with an admin trigger, run history, findings and a cursor.
        //
        // Running both would be wasteful rather than wrong (the manifest row is
        // an idempotent done marker), but two walkers racing over the same blobs
        // is no one's intent.
        if !self.config.storage.legacy_rechunk_enabled {
            tracing::warn!(
                "OXICLOUD_LEGACY_RECHUNK=false is DEPRECATED and will be removed in the next \
                 major release. It still does what you set it for: `backend_rechunk` has been \
                 dropped from the default startup jobs, so pre-CDC whole-file blobs keep using \
                 the legacy read path and no egress is spent re-reading them at boot. To keep \
                 that behaviour once the variable is gone, set OXICLOUD_JOBS_STARTUP explicitly \
                 without `backend_rechunk`, and trigger the job from the admin panel when the \
                 egress is convenient."
            );
        }

        tracing::info!(
            "Core services initialized: path service, file content cache, thumbnails, chunked upload, image transcode, dedup (PRIMARY blob storage)"
        );

        // Audio metadata service — created here so it can be wired into file_lifecycle.
        let audio_metadata_service = self.create_audio_metadata_service(db_pool, &blob_handler);

        // Image/video capture-metadata service — extracts EXIF/container capture
        // dates so the Photos timeline groups by real capture time, not upload time.
        let media_metadata_service = self.create_media_metadata_service(db_pool, &blob_handler);

        // ThumbnailRefreshHook: handles FileLifecycleHook events (create/update/delete).
        // Implemented on ThumbnailRefreshHook (not ThumbnailService) to avoid circular Arc:
        //   BlobHandler → BlobLifecycleService → ThumbnailRefreshHook → BlobHandler.
        // Video frame extractor for thumbnails. Detect ffmpeg once at startup so
        // the choice (real extractor vs. no-op) is logged here instead of failing
        // per upload.
        let video_frame: Arc<dyn VideoFramePort> = {
            let video_cfg = &self.config.video_thumbnails;
            let ffmpeg_path = video_cfg.ffmpeg_path.clone();
            if self.config.features.enable_video_thumbnails
                && FfmpegVideoFrameService::is_available(&ffmpeg_path)
            {
                let cpus = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4);
                let concurrency = video_cfg.concurrency.unwrap_or((cpus / 2).max(1));
                let timeout = std::time::Duration::from_secs(video_cfg.timeout_secs);
                tracing::info!(
                    "🎬 Video thumbnails enabled (ffmpeg '{}', concurrency {})",
                    ffmpeg_path,
                    concurrency
                );
                Arc::new(FfmpegVideoFrameService::new(
                    ffmpeg_path,
                    concurrency,
                    timeout,
                ))
            } else {
                if self.config.features.enable_video_thumbnails {
                    tracing::warn!(
                        "🎬 Video thumbnails enabled but ffmpeg not found at '{}' \
                         (set OXICLOUD_FFMPEG_PATH) — videos will have no thumbnail",
                        ffmpeg_path
                    );
                } else {
                    tracing::info!("🎬 Video thumbnails disabled");
                }
                Arc::new(NoopVideoFrameService)
            }
        };
        // Cap on bytes streamed to a temp file for frame extraction (default 2 GB).
        // saturating_mul so an absurd MB value can't silently wrap to a tiny cap.
        let video_max_bytes: u64 = self
            .config
            .video_thumbnails
            .max_mb
            .saturating_mul(1024 * 1024);

        let thumbnail_refresh_hook = Arc::new(ThumbnailRefreshHook::new(
            thumbnail_service.clone(),
            blob_handler.clone(),
            video_frame,
            video_max_bytes,
        ));

        // Build the unified FileLifecycleService dispatcher.
        let mut fls = FileLifecycleService::new().with_hook(thumbnail_refresh_hook);
        if let Some(audio) = &audio_metadata_service {
            fls = fls.with_hook(audio.clone());
        }
        fls = fls.with_hook(media_metadata_service.clone());
        if self.config.features.enable_faces {
            fls = fls.with_hook(self.create_face_indexing_service(db_pool, &blob_handler));
        }
        let file_lifecycle = Arc::new(fls);

        // Empty periodic-job registry; services register themselves
        // downstream during their own creation. `SchedulerEngine::start`
        // fires at the end of `build_app_state` once all registrations
        // have landed.
        let job_registry = Arc::new(JobRegistry::new());

        // Recoverable-run engine's PG provider (`jobs.recoverable_runs`).
        // Runs on the maintenance pool so a long-running scan's cursor
        // updates never contend with the request-path pool. Boot-time
        // crash-recovery sweep fires in `build_app_state` after the
        // provider is placed on `AppState`.
        let job_store_provider = Arc::new(
            crate::infrastructure::scheduler::PgJobStoreProvider::new(maintenance_pool.clone()),
        );

        Ok(CoreServices {
            auth_failure_backoff: Arc::new(
                crate::interfaces::middleware::rate_limit::AuthFailureBackoff::new(
                    self.config.auth.rate_limit.auth_failure_max_requests,
                    self.config.auth.rate_limit.auth_failure_window_secs,
                    100_000,
                ),
            ),
            path_service,
            file_content_cache,
            thumbnail_service,
            file_lifecycle,
            audio_metadata_service,
            media_metadata_service,
            chunked_upload_service,
            image_transcode_service,
            blob_handler,
            zip_service: None, // Placeholder - replaced after app services init
            config: self.config.clone(),
            job_registry,
            job_store_provider,
            blob_backend: blob_backend_for_consistency,
            blob_backend_hot_swap,
            active_backend_name,
            blob_cache: cache_handle,
        })
    }

    /// Initializes the repository services (blob-storage model).
    ///
    /// Requires a PgPool since all metadata lives in PostgreSQL.
    pub fn create_repository_services(
        &self,
        core: &CoreServices,
        db_pool: &Arc<PgPool>,
    ) -> RepositoryServices {
        // Folder repository — PostgreSQL-backed virtual folders
        let folder_repo_concrete = Arc::new(
            FolderDbRepository::new(db_pool.clone())
                .with_links_mode(self.config.features.links_mode),
        );
        let folder_repository: Arc<FolderDbRepository> = folder_repo_concrete.clone();

        // File repositories — PostgreSQL metadata + blob content via BlobHandler
        let file_read_repository: Arc<FileBlobReadRepository> =
            Arc::new(FileBlobReadRepository::new(
                db_pool.clone(),
                core.blob_handler.clone(),
                folder_repo_concrete.clone(),
            ));

        let file_write_repository: Arc<FileBlobWriteRepository> =
            Arc::new(FileBlobWriteRepository::new(
                db_pool.clone(),
                core.blob_handler.clone(),
                // Shared blob-hash cache: the write side invalidates entries
                // on content swaps/deletes so reads never serve stale blobs.
                file_read_repository.blob_hash_cache(),
            ));

        // I18n repository — file-system backed, gated by the locale
        // registry built at factory construction.
        let i18n_repository = Arc::new(FileSystemI18nService::new(
            self.locales_path.clone(),
            self.locale_registry.clone(),
        ));

        // Trash repository — reads soft-delete flags from storage.files/folders
        let trash_repository = if core.config.features.enable_trash {
            Some(Arc::new(TrashDbRepository::new(
                db_pool.clone(),
                core.config.storage.trash_retention_days,
            )) as Arc<TrashDbRepository>)
        } else {
            None
        };

        // File metadata repository — EXIF/media metadata for images
        let file_metadata_repository = Arc::new(FileMetadataRepository::new(db_pool.clone()));

        // Recent-changes reads. Built only when the feature is on; the route
        // is gated on the same flag, so an off deployment has neither.
        let recent_changes_repository = if core.config.features.enable_recent_changes {
            Some(Arc::new(RecentChangesPgRepository::new(db_pool.clone())))
        } else {
            tracing::info!("Recent changes feed is disabled (enable_recent_changes = false)");
            None
        };
        // Sync-collection change log — RFC 6578 incremental WebDAV sync.
        let folder_sync_change_repository = Arc::new(
            crate::infrastructure::repositories::pg::FolderSyncChangePgRepository::new(
                db_pool.clone(),
            ),
        );

        tracing::info!(
            "Repository services initialized with 100% blob storage model (PG metadata + BlobHandler blobs)"
        );

        RepositoryServices {
            folder_repository,
            folder_repo_concrete,
            file_read_repository,
            file_write_repository,
            file_metadata_repository,
            i18n_repository,
            trash_repository,
            recent_changes_repository,
            folder_sync_change_repository,
        }
    }

    /// Initializes the application services
    #[allow(clippy::too_many_arguments)] // DI composition root — params are services, not a smell
    pub fn create_application_services(
        &self,
        core: &CoreServices,
        repos: &RepositoryServices,
        trash_service: Option<Arc<TrashService>>,
        authz: &Arc<PgAclEngine>,
        drive_repo: &Arc<crate::infrastructure::repositories::pg::DrivePgRepository>,
        storage_usage: &Arc<StorageUsageService>,
        content_index: Option<Arc<TantivyContentIndex>>,
        plugin_dispatch: Option<
            Arc<dyn crate::application::ports::plugin_ports::PluginDispatchPort>,
        >,
        mount_router: Arc<crate::application::services::external_mount_router::MountRouter>,
        resource_access_hook: Option<
            Arc<dyn crate::application::ports::resource_access_hook::ResourceAccessHook>,
        >,
        bus: &Arc<crate::infrastructure::services::in_process_message_bus::InProcessMessageBus>,
        share_mount_service: Arc<
            crate::application::services::share_mount_service::ShareMountService,
        >,
    ) -> ApplicationServices {
        // Upcast the concrete bus once — service builders take the
        // trait object so the wire remains stable across future bus
        // impls.
        let bus_trait: Arc<dyn crate::application::ports::message_bus_ports::MessageBus> =
            bus.clone();

        // Main services
        let folder_service = {
            let svc = FolderService::new(
                repos.folder_repository.clone(),
                authz.clone(),
                // Same dispatcher TrashService uses, so the cascade hook in
                // `delete_folder_with_perms` fans out to the same handlers
                // (thumbnails, metadata, …) as a single-file delete.
                core.file_lifecycle.clone(),
                mount_router.clone(),
            )
            // D5 cross-drive move gate reads policies via the same
            // drive repo every other policy uses. Wired here so
            // `move_folder_with_perms` can enforce
            // `forbid_cross_drive_move` without a separate construction path.
            .with_drive_repo(drive_repo.clone())
            // Destination-drive quota pre-check on cross-drive folder
            // MOVE. Reuses the `check_drive_quota` the upload path
            // already runs. Without this, a Move that would push the
            // destination past its cap succeeds silently.
            .with_storage_usage(storage_usage.clone())
            // Bus fan-out on `create_folder_with_perms` — the
            // parent-folder subscribers see new sub-folders live.
            .with_message_bus(bus_trait.clone());
            Arc::new(svc.with_share_mounts(share_mount_service.clone()))
        };

        // Built before the upload/management services so the plugin lifecycle
        // bridge (which looks file metadata up by id) can be wired into the
        // dispatcher they receive. It depends only on repos + core, never on
        // the upload service, so the reorder is safe.
        let file_retrieval_service = {
            let mut svc = FileRetrievalService::new_with_cache(
                repos.file_read_repository.clone(),
                core.file_content_cache.clone(),
                core.image_transcode_service.clone(),
                authz.clone(),
            )
            .with_mount_router(mount_router.clone());
            if let Some(hook) = resource_access_hook.clone() {
                svc = svc.with_resource_access_hook(hook);
            }
            Arc::new(svc)
        };

        // Effective lifecycle dispatcher: the core hooks (thumbnails, metadata)
        // plus, when the plugins feature is enabled, the WASM plugin bridge.
        let file_lifecycle =
            self.effective_file_lifecycle(core, &file_retrieval_service, plugin_dispatch);

        let file_upload_service = Arc::new({
            let mut svc = FileUploadService::new_with_read(
                repos.file_write_repository.clone(),
                repos.file_read_repository.clone(),
            )
            .with_content_cache(core.file_content_cache.clone())
            .with_file_lifecycle_hook(file_lifecycle.clone())
            // `with_storage_usage_service` wires the post-write delta
            // hook (`maybe_update_storage_usage`). Without this the
            // hook is dead code — both per-user and per-drive
            // `used_bytes` deltas would silently no-op and the
            // counters drift until the next reconciliation sweep
            // (default 10 min). `with_instant_upload` below stashes
            // the same service under a different field used only by
            // the dedup-instant-upload check, so they're not
            // interchangeable.
            .with_storage_usage_service(storage_usage.clone())
            .with_instant_upload(
                authz.clone(),
                core.blob_handler.clone(),
                storage_usage.clone(),
            )
            // Bus fan-out — every successful `upload_file_streaming`
            // publishes a `FileCreated` event on the parent folder's
            // topic so open folder views refresh live.
            .with_message_bus(bus_trait.clone());
            if let Some(hook) = resource_access_hook.clone() {
                svc = svc.with_resource_access_hook(hook);
            }
            svc
        });

        // Delta-upload protocol — chunk negotiation over the same dedup
        // store. Bounded by the same whole-file ceiling as byte uploads.
        let delta_upload_service = Arc::new(
            crate::application::services::delta_upload_service::DeltaUploadService::new(
                core.blob_handler.clone(),
                file_upload_service.clone(),
                repos.file_read_repository.clone(),
                storage_usage.clone(),
                authz.clone(),
                self.config.storage.max_upload_size as u64,
                self.config.storage.chunk_max_bytes as u64,
            ),
        );

        // FileManagementService — ref_count handled by PG trigger, no dedup port needed
        let file_management_service = Arc::new({
            let mut svc = FileManagementService::with_trash(
                repos.file_write_repository.clone(),
                trash_service.clone(),
                Some(repos.file_read_repository.clone()),
                Some(repos.folder_repository.clone()),
                Some(core.file_content_cache.clone()),
                authz.clone(),
            )
            .with_file_lifecycle_hook(file_lifecycle.clone())
            .with_mount_router(mount_router.clone())
            // D5 cross-drive move gate reads policies via the same
            // drive repo every other policy uses. Wired here so
            // `move_file_with_perms` can enforce `forbid_cross_drive_move`
            // without a separate construction path.
            .with_drive_repo(drive_repo.clone())
            // Destination-drive quota pre-check on cross-drive file
            // MOVE. Same rationale as the folder side above.
            .with_storage_usage(storage_usage.clone())
            // Bus fan-out on delete / rename / move — each hook
            // publishes on the affected folder topic (move fans out on
            // BOTH source and destination) so folder-view subscribers
            // see the mutation live.
            .with_message_bus(bus_trait.clone());
            if let Some(hook) = resource_access_hook.clone() {
                svc = svc.with_resource_access_hook(hook);
            }
            svc = svc.with_share_mounts(share_mount_service.clone());
            svc
        });

        // Streams uploads to external mount providers (bypasses the CAS).
        let external_upload_service = Arc::new(
            crate::application::services::external_upload_service::ExternalUploadService::new(
                authz.clone(),
            ),
        );

        let file_use_case_factory = Arc::new(AppFileUseCaseFactory::new(
            repos.file_read_repository.clone(),
            repos.file_write_repository.clone(),
            authz.clone(),
        ));

        let i18n_service = Arc::new(I18nApplicationService::new(repos.i18n_repository.clone()));

        // Search service with cache. The optional content index widens the
        // same `/api/search` endpoint to full-text content matches.
        // Gated at the composition root on `features.enable_search`:
        // when the feature is off we return None, which cascades to the
        // routes layer (`routes.rs::search_router` only mounts
        // `/api/search/*` when `search_service.is_some()`) and to the
        // NextCloud + WebDAV REPORT handlers (both degrade to empty
        // results when the Arc is None). An operator setting
        // `OXICLOUD_ENABLE_SEARCH=false` now gets a server with no
        // reachable search endpoints — not just a hidden UI tab.
        let content_index_port: Option<
            Arc<dyn crate::application::ports::content_index_ports::ContentIndexPort>,
        > = content_index.map(|idx| idx as _);
        let search_service: Option<Arc<SearchService>> = if self.config.features.enable_search {
            Some(Arc::new(SearchService::new(
                repos.file_read_repository.clone(),
                repos.folder_repository.clone(),
                content_index_port,
                Some(authz.clone()),
                Some(drive_repo.clone()),
                300, // Cache TTL in seconds (5 minutes)
                // Byte budget for cached result pages (weigher-bounded, 32 MiB
                // default; env OXICLOUD_SEARCH_CACHE_MAX_BYTES). Replaces the old
                // entry-count capacity, which let 500-row pages keyed by
                // user×query×offset×limit pin hundreds of MB for the TTL.
                self.config.search_cache.max_bytes,
            )))
        } else {
            tracing::info!(
                "Search service is disabled in configuration (OXICLOUD_ENABLE_SEARCH=false)"
            );
            None
        };

        let webdav_sync_collection_service = Arc::new(
            crate::application::services::webdav_sync_collection_service::WebdavSyncCollectionService::new(
                repos.folder_sync_change_repository.clone(),
                crate::application::services::webdav_sync_collection_service::PgWebdavMembers::new(
                    repos.folder_repository.clone(),
                    repos.file_read_repository.clone(),
                    folder_service.clone(),
                    file_retrieval_service.clone(),
                ),
                authz.clone(),
            ),
        );

        tracing::info!("Application services initialized");

        ApplicationServices {
            // Concrete types for handlers that need them
            folder_service_concrete: folder_service.clone(),
            // Traits for abstraction
            folder_service,
            file_upload_service,
            delta_upload_service,
            file_retrieval_service,
            file_management_service,
            external_upload_service,
            file_use_case_factory,
            i18n_service,
            trash_service, // Already set via parameter
            search_service,
            share_service: None,     // Configured later with create_share_service
            favorites_service: None, // Configured later with create_favorites_service
            recent_service: None,    // Configured later with create_recent_service
            audio_metadata_service: core.audio_metadata_service.clone(),
            media_metadata_service: core.media_metadata_service.clone(),
            webdav_sync_collection_service,
        }
    }

    /// Builds the file lifecycle dispatcher handed to the upload/management
    /// services. By default this is just the core dispatcher (thumbnails,
    /// metadata). When a plugin dispatch is present, it wraps the core dispatcher
    /// together with the WASM plugin bridge so plugins observe `file.uploaded`
    /// events without any of the core hooks being aware of them.
    fn effective_file_lifecycle(
        &self,
        core: &CoreServices,
        file_retrieval: &Arc<FileRetrievalService>,
        plugin_dispatch: Option<
            Arc<dyn crate::application::ports::plugin_ports::PluginDispatchPort>,
        >,
    ) -> Arc<dyn crate::application::ports::file_lifecycle::FileLifecycleHook> {
        if let Some(dispatch) = plugin_dispatch {
            use crate::application::adapters::plugin_lifecycle_hook::PluginLifecycleHook;

            let bridge = Arc::new(PluginLifecycleHook::new(dispatch, file_retrieval.clone()));
            let composite = FileLifecycleService::new()
                .with_hook(core.file_lifecycle.clone())
                .with_hook(bridge);
            return Arc::new(composite);
        }

        core.file_lifecycle.clone()
    }

    /// The single plugin manager, exposed as the two ports it serves: the
    /// dispatch port (shared by every event bridge — file, user, …) and the
    /// management port (stored on `AppState` for the admin API). Both wrap the
    /// *same* `Arc`, so an install or toggle through the management port takes
    /// effect on the live dispatch path with no restart.
    ///
    /// Returns trait objects so call sites stay feature-agnostic; the
    /// `#[cfg(feature = "plugins")]` is confined to this body. Both are `None`
    /// when the feature is off or `OXICLOUD_ENABLE_PLUGINS` is false.
    #[allow(clippy::type_complexity)]
    fn create_plugin_ports(
        &self,
    ) -> (
        Option<Arc<dyn crate::application::ports::plugin_ports::PluginDispatchPort>>,
        Option<Arc<dyn crate::application::ports::plugin_ports::PluginManagementPort>>,
    ) {
        #[cfg(feature = "plugins")]
        {
            if self.config.plugins.enabled {
                let dir = self
                    .config
                    .plugins
                    .plugins_dir
                    .clone()
                    .unwrap_or_else(|| self.config.storage_path.join(".plugins"));

                // Resolve the log root to a sibling of the plugins dir by default
                // so an uninstall never wipes another plugin's logs, and pass it
                // into the manager via the config it owns.
                let mut plugin_config = self.config.plugins.clone();
                if plugin_config.log_dir.is_none() {
                    plugin_config.log_dir = Some(self.config.storage_path.join(".plugin-logs"));
                }

                let manager = Arc::new(
                    crate::infrastructure::services::plugins::ExtismPluginManager::load_from_dir(
                        plugin_config,
                        &dir,
                    ),
                );
                tracing::info!(
                    target: "oxicloud::plugins",
                    loaded = manager.loaded_count(),
                    "plugin manager initialized"
                );

                let dispatch: Arc<dyn crate::application::ports::plugin_ports::PluginDispatchPort> =
                    manager.clone();
                let management: Arc<
                    dyn crate::application::ports::plugin_ports::PluginManagementPort,
                > = manager.clone();

                // Background maintenance: prune each plugin's rotated log
                // segments by age + aggregate size on a schedule. Depends only on
                // the log store + the management port, so no special ordering.
                crate::infrastructure::services::plugins::PluginLogMaintenanceService::new(
                    manager.log_store(),
                    management.clone(),
                    6, // hours between sweeps
                )
                .start();

                // Periodic idle-eviction of cached compiled modules: frees the
                // memory of plugins not invoked within the configured TTL; the
                // next event recompiles transparently. Cheap, so it ticks often.
                {
                    let evictor = manager.clone();
                    tokio::spawn(async move {
                        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                        loop {
                            tick.tick().await;
                            evictor.evict_idle_compiled();
                        }
                    });
                }

                return (Some(dispatch), Some(management));
            }
        }
        (None, None)
    }

    /// Creates the audio metadata service (extracts ID3 tags from audio files)
    pub fn create_audio_metadata_service(
        &self,
        db_pool: &Arc<PgPool>,
        dedup: &Arc<crate::infrastructure::services::blob_handler::BlobHandler>,
    ) -> Option<Arc<AudioMetadataService>> {
        if !self.config.features.enable_music {
            tracing::info!("Audio metadata service is disabled (music feature disabled)");
            return None;
        }
        Some(Arc::new(AudioMetadataService::new(
            db_pool.clone(),
            dedup.clone(),
            self.config.temp_dir.clone(),
        )))
    }

    /// Creates the image/video capture-metadata service (EXIF + container
    /// creation dates). Always enabled — the Photos timeline relies on it.
    pub fn create_media_metadata_service(
        &self,
        db_pool: &Arc<PgPool>,
        dedup: &Arc<crate::infrastructure::services::blob_handler::BlobHandler>,
    ) -> Arc<MediaMetadataService> {
        Arc::new(MediaMetadataService::new(
            db_pool.clone(),
            dedup.clone(),
            self.config.temp_dir.clone(),
        ))
    }

    /// Creates the trash service
    #[allow(clippy::too_many_arguments)]
    pub async fn create_trash_service(
        &self,
        repos: &RepositoryServices,
        core: &CoreServices,
        authz: &Arc<PgAclEngine>,
        drive_repo: &Arc<crate::infrastructure::repositories::pg::DrivePgRepository>,
        bus: &Arc<crate::infrastructure::services::in_process_message_bus::InProcessMessageBus>,
        storage_usage: &Arc<StorageUsageService>,
        share_mount_service: Arc<
            crate::application::services::share_mount_service::ShareMountService,
        >,
    ) -> Option<Arc<TrashService>> {
        if !self.config.features.enable_trash {
            tracing::info!("Trash service is disabled in configuration");
            return None;
        }

        let trash_repo = repos.trash_repository.as_ref()?;

        // Wire ports directly to TrashService — no adapter layer needed.
        // Bus upcast to the trait object so the service takes the port,
        // not the concrete impl — mirrors the pattern in
        // `create_application_services`.
        let bus_trait: Arc<dyn crate::application::ports::message_bus_ports::MessageBus> =
            bus.clone();
        let service = TrashService::new(
            trash_repo.clone(),
            repos.file_write_repository.clone(),
            repos.folder_repository.clone(),
            core.blob_handler.clone(),
            Some(core.file_content_cache.clone()),
            authz.clone(),
            drive_repo.clone(),
        )
        .with_file_deleted_hook(core.file_lifecycle.clone())
        .with_message_bus(bus_trait)
        .with_storage_usage_service(storage_usage.clone());
        let service = Arc::new(service.with_share_mounts(share_mount_service));

        // Initialize cleanup service (bulk-deletes expired items in 2 SQL
        // queries, then GCs zero-reference blobs — including chunks orphaned
        // by aborted streaming uploads).
        //
        // Registers with the periodic-job scheduler
        // (`docs/plan/job-registry.md` Part 1) instead of spawning its own
        // tokio interval loop. `SchedulerEngine::start` fires the actual
        // supervisor task at the end of `build_app_state`.
        // Self-registering constructor chain — TrashCleanupService owns
        // its interval + timeout shape; DI only supplies deps.
        // `.register(&reg)` fires the uniform `job.registered` log line
        // and panics on wiring error (duplicate name = boot must fail
        // loud). See `docs/plan/job-registry.md` Part 1.
        let _ = Arc::new(TrashCleanupService::new(
            trash_repo.clone(),
            core.blob_handler.clone(),
            24, // Run cleanup every 24 hours
        ))
        .register(&core.job_registry)
        .await;

        Some(service as Arc<TrashService>)
    }

    /// Creates the sharing service. `search_service` is threaded through
    /// so create/delete of a share can flush the caller's cached search
    /// pages (2026-07-26 — per-user is_shared invalidation). `None` when
    /// search is disabled; the flush becomes a no-op.
    pub fn create_share_service(
        &self,
        repos: &RepositoryServices,
        db_pool: &Arc<PgPool>,
        authorization: &Arc<crate::infrastructure::services::pg_acl_engine::PgAclEngine>,
        drive_repo: &Arc<crate::infrastructure::repositories::pg::DrivePgRepository>,
        search_service: Option<Arc<SearchService>>,
        share_mount_service: Arc<
            crate::application::services::share_mount_service::ShareMountService,
        >,
    ) -> Option<Arc<ShareService>> {
        if !self.config.features.enable_file_sharing {
            tracing::info!("File sharing service is disabled in configuration");
            return None;
        }

        let share_repository = Arc::new(SharePgRepository::new(db_pool.clone()));

        // Build a password hasher for share password verification
        let password_hasher: Arc<Argon2PasswordHasher> = Arc::new(
            crate::infrastructure::services::password_hasher::Argon2PasswordHasher::new(
                self.config.auth.hash_memory_cost,
                self.config.auth.hash_time_cost,
                self.config.auth.hash_parallelism,
            ),
        );

        let service = ShareService::new(
            Arc::new(self.config.clone()),
            share_repository,
            repos.file_read_repository.clone(),
            repos.folder_repository.clone(),
            drive_repo.clone(),
            password_hasher,
            authorization.clone(),
            // Optional per-user search-cache invalidator — set here so
            // create/delete of a share drops the sharer's cached search
            // pages (2026-07-26). `None` when search is disabled.
            search_service.clone(),
        );
        let service = Arc::new(service.with_share_mounts(share_mount_service));

        tracing::info!("File sharing service initialized");
        Some(service)
    }

    /// Creates the favorites service (requires database + authz engine
    /// for the Read gate on `add_to_favorites` — see the post-Drive
    /// AuthZ audit). `search_service` is threaded through so add/remove
    /// can flush the caller's cached search pages (2026-07-26 — per-user
    /// is_favorite invalidation). `None` when search is disabled.
    pub fn create_favorites_service(
        &self,
        db_pool: &Arc<PgPool>,
        authorization: &Arc<PgAclEngine>,
        search_service: Option<Arc<SearchService>>,
    ) -> Arc<FavoritesService> {
        let repo = Arc::new(
            crate::infrastructure::repositories::pg::FavoritesPgRepository::new(db_pool.clone()),
        );
        let service = Arc::new(FavoritesService::new(
            repo,
            authorization.clone(),
            search_service,
        ));
        tracing::info!("Favorites service initialized");
        service
    }

    /// Creates the recent items service (requires database + authz
    /// engine for the Read gate on `record_item_access` — see the
    /// post-Drive AuthZ audit).
    pub fn create_recent_service(
        &self,
        db_pool: &Arc<PgPool>,
        authorization: &Arc<PgAclEngine>,
    ) -> Arc<RecentService> {
        let repo = Arc::new(
            crate::infrastructure::repositories::pg::RecentItemsPgRepository::new(db_pool.clone()),
        );
        let service = Arc::new(RecentService::new(
            repo,
            authorization.clone(),
            50, // Maximum recent items per user
        ));
        tracing::info!("Recent items service initialized");
        service
    }

    /// Creates the Places (photo map) service. Reuses the existing file-read
    /// repository — the data is the caller's Photos-scope geotagged photos
    /// (§15: default personal drive + drives with
    /// `include_in_photo_index = true` AND caller has Read).
    /// Group-membership expansion is inline in the SQL via
    /// `storage.caller_group_ids`, so the service needs no AuthZ engine
    /// handle.
    pub fn create_places_service(
        &self,
        file_read: &Arc<FileBlobReadRepository>,
    ) -> Arc<PlacesService> {
        let service = Arc::new(PlacesService::new(file_read.clone()));
        tracing::info!("Places service initialized");
        service
    }

    /// Creates the face-indexing lifecycle hook (People feature). Picks the
    /// real ONNX analyzer when the `faces-onnx` feature is compiled in and the
    /// operator has configured the runtime + models; otherwise the inert no-op
    /// analyzer (see [`Self::build_face_analyzer`]).
    pub fn create_face_indexing_service(
        &self,
        db_pool: &Arc<PgPool>,
        dedup: &Arc<crate::infrastructure::services::blob_handler::BlobHandler>,
    ) -> Arc<crate::infrastructure::services::face_indexing_service::FaceIndexingService> {
        let analyzer = self.build_face_analyzer();
        Arc::new(
            crate::infrastructure::services::face_indexing_service::FaceIndexingService::new(
                db_pool.clone(),
                dedup.clone(),
                analyzer,
            ),
        )
    }

    /// Selects the face analyzer. With the `faces-onnx` feature and a fully
    /// configured runtime + models, loads the real ONNX analyzer; any missing
    /// piece or load failure degrades gracefully to the no-op analyzer (logged)
    /// so startup never fails on biometric configuration.
    fn build_face_analyzer(
        &self,
    ) -> Arc<dyn crate::application::ports::face_ports::FaceAnalyzerPort> {
        #[cfg(feature = "faces-onnx")]
        {
            let f = &self.config.faces;
            if let (Some(dylib), Some(detector), Some(embedder)) = (
                f.ort_dylib.as_ref(),
                f.detector_model.as_ref(),
                f.embedder_model.as_ref(),
            ) {
                use crate::infrastructure::services::onnx_face_analyzer::{
                    OnnxFaceAnalyzer, OnnxLoadConfig,
                };
                let cfg = OnnxLoadConfig {
                    dylib,
                    detector,
                    embedder,
                    det_size: f.det_size,
                    det_threshold: f.det_threshold,
                    nms_threshold: f.nms_threshold,
                    intra_threads: f.intra_threads,
                };
                match OnnxFaceAnalyzer::load(&cfg) {
                    Ok(analyzer) => {
                        tracing::info!("Face analyzer: ONNX models loaded");
                        return Arc::new(analyzer);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Face analyzer: failed to load ONNX models ({e}); \
                             falling back to no-op analyzer"
                        );
                    }
                }
            } else {
                tracing::info!(
                    "Face analyzer: faces-onnx compiled but runtime/models not fully \
                     configured; using no-op analyzer"
                );
            }
        }
        Arc::new(crate::infrastructure::services::noop_face_analyzer::NoopFaceAnalyzer)
    }

    /// Creates the People (faces) read/clustering service.
    pub fn create_people_service(&self, db_pool: &Arc<PgPool>) -> Arc<PeopleService> {
        let repo = Arc::new(
            crate::infrastructure::repositories::pg::FacePgRepository::new(db_pool.clone()),
        );
        let service = Arc::new(PeopleService::new(repo));
        tracing::info!("People service initialized");
        service
    }

    /// Preloads translations for every locale in the registry. Build
    /// the registry at startup via `LocaleRegistry::discover` and pass
    /// the resulting list here.
    pub async fn preload_translations(&self, i18n_service: &I18nApplicationService) {
        let locales = i18n_service.available_locales().await;
        for locale in locales {
            let code = locale.as_str().to_string();
            if let Err(e) = i18n_service.load_translations(locale).await {
                tracing::warn!("Failed to load translations for {}: {}", code, e);
            }
        }
        tracing::info!("Translations preloaded");
    }

    /// Creates the storage usage service (requires database)
    ///
    /// Uses the `maintenance_pool` for batch operations
    /// (`update_all_users_storage_usage`) to avoid starving user requests.
    ///
    /// Note: this is `async` (unlike the pre-migration version) because
    /// registration with `core.job_registry` requires an `await`.
    pub async fn create_storage_usage_service(
        &self,
        _repos: &RepositoryServices,
        db_pool: &Arc<PgPool>,
        maintenance_pool: &Arc<PgPool>,
        drive_repo: Arc<crate::infrastructure::repositories::pg::DrivePgRepository>,
        core: &CoreServices,
    ) -> Arc<StorageUsageService> {
        let user_repository = Arc::new(
            crate::infrastructure::repositories::pg::UserPgRepository::new(db_pool.clone()),
        );
        // The `drive_repo` passed in is the SAME instance held on
        // `AppState`, so its `readable_cache` / `default_drive_cache`
        // are the caches the request path reads from. A separately
        // constructed `DrivePgRepository` would have its OWN caches
        // and invalidation would be a no-op observed by nobody —
        // this is the trap that regressed the used_bytes freshness
        // after perf commit `12dc648c`.
        // Keep cached storage usage fresh off the request path: GET
        // /api/auth/me no longer recomputes the O(N) SUM per call; a
        // periodic sweep does it instead (on the maintenance pool).
        // Self-registering constructor chain — StorageUsageService owns
        // its interval-clamping via `Self::reconciliation_interval`.
        Arc::new(
            crate::application::services::storage_usage_service::StorageUsageService::new(
                maintenance_pool.clone(),
                user_repository,
            )
            .with_drive_repo(
                drive_repo
                    as Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>,
            ),
        )
        .register(&core.job_registry, self.config.storage.usage_reconcile_secs)
        .await
    }

    /// Registers the session-cleanup janitor with the scheduler.
    ///
    /// Purges rows in `auth.sessions` whose `expires_at` is older than
    /// the janitor's retention window (currently 90 days, hardcoded —
    /// see `SessionCleanupService::RETENTION_DAYS`). Runs on the
    /// maintenance pool: the sweep is one bulk-DELETE per tick, but
    /// keeping session-hygiene off the request pool matches every
    /// other janitor in this file and prevents starvation surprises.
    ///
    /// Fills the gap called out in
    /// `[[project_session_janitor_missing]]` — `delete_expired_sessions`
    /// (and its cutoff-taking sibling) existed on the repo but nothing
    /// was scheduling them, so `auth.sessions` bloated forever.
    pub async fn create_session_cleanup_service(
        &self,
        maintenance_pool: &Arc<PgPool>,
        core: &CoreServices,
    ) -> Arc<crate::infrastructure::services::session_cleanup_service::SessionCleanupService> {
        let session_repo = Arc::new(
            crate::infrastructure::repositories::SessionPgRepository::new(maintenance_pool.clone()),
        );
        Arc::new(
            crate::infrastructure::services::session_cleanup_service::SessionCleanupService::new(
                session_repo,
            ),
        )
        .register(&core.job_registry)
        .await
    }

    /// Starts the tree-ETag flush job (requires database).
    ///
    /// The statement triggers on `storage.files`/`storage.folders` only
    /// enqueue bump requests into `storage.tree_etag_dirty` (so user-facing
    /// writes take no folder-row locks); this job is the single drainer that
    /// turns them into `tree_modified_at` updates. It must run whenever the
    /// database is up — the triggers are always installed, and an undrained
    /// queue grows unboundedly while folder ETags freeze. Fire-and-forget on
    /// the maintenance pool, like the trash cleanup job.
    fn start_tree_etag_flush_job(&self, maintenance_pool: &Arc<PgPool>) {
        let service =
            crate::infrastructure::services::tree_etag_flush_service::TreeEtagFlushService::new(
                maintenance_pool.clone(),
                self.config.storage.tree_etag_flush_ms,
            );
        service.start_flush_job();
        tracing::info!("Tree-ETag flush service initialized");
    }

    /// Registers the RFC 6578 `sync-collection` change-log retention sweep
    /// with the periodic-job scheduler (requires database). Always on
    /// (WebDAV isn't an optional feature in this server, so its sync-log
    /// housekeeping isn't either). Uses its own repository instance bound
    /// to `maintenance_pool` so the periodic DELETE never competes with
    /// request-path queries on the primary pool.
    async fn start_sync_log_retention_job(
        &self,
        maintenance_pool: &Arc<PgPool>,
        core: &CoreServices,
    ) {
        let folder_change_log = Arc::new(
            crate::infrastructure::repositories::pg::FolderSyncChangePgRepository::new(
                maintenance_pool.clone(),
            ),
        );
        let calendar_change_log = Arc::new(
            crate::infrastructure::repositories::pg::CalendarSyncChangePgRepository::new(
                maintenance_pool.clone(),
            ),
        );
        let contact_change_log = Arc::new(
            crate::infrastructure::repositories::pg::ContactSyncChangePgRepository::new(
                maintenance_pool.clone(),
            ),
        );
        Arc::new(
            crate::infrastructure::services::sync_log_retention_service::SyncLogRetentionService::new(
                folder_change_log,
                calendar_change_log,
                contact_change_log,
                self.config.storage.sync_log_retention_days,
                self.config.storage.sync_log_retention_sweep_interval_hours,
                self.config.storage.sync_log_max_rows_per_collection,
            ),
        )
        .register(&core.job_registry)
        .await;
        tracing::info!("Sync-log retention service registered");
    }

    /// Start the primary-pool saturation watchdog (Finding #3). Logs a WARN as
    /// the user-facing pool approaches exhaustion — the early signal for raising
    /// `max_connections` or chasing a slow query before tail latency cliffs.
    /// Skipped when `pool_monitor_interval_secs == 0`.
    fn start_db_pool_monitor(&self, primary_pool: &Arc<PgPool>) {
        let interval = self.config.database.pool_monitor_interval_secs;
        if interval == 0 {
            return;
        }
        crate::infrastructure::services::db_pool_monitor::DbPoolMonitor::new(
            primary_pool.as_ref().clone(),
            "primary",
            self.config.database.max_connections,
            interval,
        )
        .start();
    }

    /// Opens (or rebuilds) the embedded Tantivy content index. Returns the
    /// index plus a reseed flag (true when the on-disk index was missing or
    /// version-stale and must be repopulated from `storage.files`). Any
    /// failure degrades to name-only search instead of failing startup.
    fn create_content_index(&self) -> Option<(Arc<TantivyContentIndex>, bool)> {
        // `features.enable_search = false` disables the search feature at
        // its root — the content index is a sub-component (full-text), so
        // when search is off the Tantivy writer, reseeder and background
        // indexer must all stay dormant. Short-circuit here, BEFORE the
        // narrower `content_search.enabled` sub-flag, so an operator who
        // sets only `OXICLOUD_ENABLE_SEARCH=false` doesn't end up with a
        // disabled public API but a still-populating index on disk.
        if !self.config.features.enable_search {
            tracing::info!(
                "Content index skipped — search feature is disabled (OXICLOUD_ENABLE_SEARCH=false)"
            );
            return None;
        }
        if !self.config.content_search.enabled {
            tracing::info!("Content search is disabled in configuration");
            return None;
        }
        let dir = self
            .config
            .content_search
            .index_dir
            .clone()
            .unwrap_or_else(|| self.storage_path.join(".search-index"));

        match TantivyContentIndex::open_or_rebuild(&dir) {
            Ok((index, needs_reseed)) => {
                tracing::info!(
                    "Content index ready at {} ({} doc(s), reseed: {})",
                    dir.display(),
                    index.num_docs(),
                    needs_reseed
                );
                Some((Arc::new(index), needs_reseed))
            }
            Err(e) => {
                tracing::error!("Content index unavailable — search will be name-only: {e}");
                None
            }
        }
    }

    /// Starts the content-index pipeline on the maintenance pool. The
    /// `storage.files` triggers enqueue unconditionally, so when the feature
    /// is off (or the index failed to open) a discard-only janitor keeps the
    /// dirty queue bounded instead.
    fn start_content_index_job(
        &self,
        maintenance_pool: &Arc<PgPool>,
        core: &CoreServices,
        content_index: Option<(Arc<TantivyContentIndex>, bool)>,
    ) {
        match content_index {
            Some((index, needs_reseed)) => {
                ContentIndexWorker::new(
                    maintenance_pool.clone(),
                    core.blob_handler.clone(),
                    index,
                    self.config.content_search.flush_interval_ms,
                    self.config.content_search.max_extract_file_bytes,
                    self.config.content_search.max_text_bytes,
                )
                .start(needs_reseed);
                tracing::info!("Content-index worker initialized");
            }
            None => ContentIndexWorker::start_drain_only_janitor(maintenance_pool.clone()),
        }
    }

    /// Builds the complete AppState using all factory services.
    ///
    /// This is the main entry point that replaces all manual logic in `main.rs`.
    pub async fn build_app_state(
        &self,
        db_pools: Option<DbPools>,
        bootstrap: Bootstrap,
    ) -> Result<AppState, DomainError> {
        // Hoisted so ONE atomic is shared between `AppState` (read by
        // `/api/config` and the register gate) and `AuthApplicationService`
        // (which folds it into `SelfUserDto::is_upgradable`). Built here
        // rather than inline in the `AppState` literal below because the
        // auth factory is constructed first and needs the same handle —
        // two atomics would let the admin toggle move one and not the
        // other, so the SPA would be told it can upgrade while the
        // endpoint refuses. Seeded `true`, then overwritten from
        // `AdminSettingsService::get_registration_enabled()` during
        // startup.
        let registration_enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));

        // Database is REQUIRED in 100% blob storage model
        let pools = db_pools.ok_or_else(|| {
            DomainError::internal_error(
                "Database",
                "PostgreSQL database is required for blob storage model",
            )
        })?;

        let pool = Arc::new(pools.primary);
        let maintenance_pool = Arc::new(pools.maintenance);

        // 1. Core services (PgPool needed for BlobHandler index)
        let core = self.create_core_services(&pool, &maintenance_pool).await?;

        // Register on-demand-only jobs whose owning service lives on
        // CoreServices. Dedup GC has NO periodic tick — trash cleanup's
        // sweep already runs GC as its tail step, so a periodic dedup
        // schedule would double the work. The `register()` method
        // encapsulates the on-demand shape.
        let _ = core.blob_handler.clone().register(&core.job_registry).await;

        // First recoverable-run tenant (`docs/plan/job-registry.md`
        // Part 2). Iterates `storage.drives` and reports each drive
        // whose cached `used_bytes` differs from `SUM(files.size)`.
        // On-demand only — read-only diagnostic, not periodic.
        // Runs on the maintenance pool alongside the other sweeps.
        let job_store_provider_dyn: Arc<dyn crate::infrastructure::scheduler::JobStoreProvider> =
            core.job_store_provider.clone();
        let _ = Arc::new(
            crate::infrastructure::services::drives_consistency_service::DrivesConsistencyCheck::new(
                maintenance_pool.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Policy compliance. Reports drives whose explicit overrides are
        // laxer than their kind's default, and public links that violate the
        // policy of the drive they live in. The second half matters because
        // policy enforcement is creation-time only: tightening
        // `forbid_public_links` never touches links already minted, so this
        // scan is how they become visible. Read-only, like every sibling.
        let _ = Arc::new(
            crate::infrastructure::services::drive_policies_consistency_service::DrivePoliciesConsistencyCheck::new(
                maintenance_pool.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Second recoverable-run tenant. Iterates `storage.folders`
        // and reports each row whose materialised path/lpath or
        // parent-trashed state has drifted from the parent-chain
        // reconstruction — same subject-iteration pattern as drives.
        // On-demand only; findings surface via the
        // `oxicloud::consistency` tracing target until the
        // `jobs.run_findings` table lands.
        let _ = Arc::new(
            crate::infrastructure::services::folders_consistency_service::FoldersConsistencyCheck::new(
                maintenance_pool.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Reconciles `chunk_manifests.ref_count` — the SECOND reference
        // counter, and the one nothing verified before. add_reference bumps
        // it first and only falls back to storage.blobs.ref_count, so every
        // CDC file (and every derived artifact, once those land) counts here
        // rather than at the chunk level. Uses the same registry dedup_gc
        // reaps from, so the two cannot disagree.
        // See docs/plan/derived-blobs.md.
        let _ = Arc::new(
            crate::infrastructure::services::manifests_consistency_service::ManifestsConsistencyCheck::new(
                maintenance_pool.clone(),
                core.blob_handler.reference_registry(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Step 10 migration tenant: backfills `content_derived_blobs` from
        // the on-disk thumbnail sidecars that predate it. Idempotent, so it
        // is safe to trigger repeatedly — Phase 3 (deleting the sidecars) is
        // gated on a run reporting zero imported. Registered unconditionally
        // rather than behind a flag: a migration nobody can find is a
        // migration nobody runs.
        //
        // `.thumbnails` lives under the storage path, matching
        // `ThumbnailService::new(&self.storage_path, …)` above.
        let _ = Arc::new(
            crate::infrastructure::services::thumb_derived_import_service::ThumbDerivedImport::new(
                std::path::Path::new(&self.storage_path).join(".thumbnails"),
                core.blob_handler.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Step 7 migration tenant: drains `.transcoded/` the same way the
        // thumbnail imports drain `.thumbnails/`, with one extra step —
        // the legacy tree is keyed by FILE (`{file_id}.webp`) while the
        // destination is keyed by CONTENT, so every entry is re-keyed
        // through `storage.files` on the way in. Entries naming the same
        // content collapse into one row, which is the saving this migration
        // exists for; a sandbox with five `.skip` markers had three of them
        // describing one image.
        let _ = Arc::new(
            crate::infrastructure::services::transcode_import_service::TranscodeImport::new(
                std::path::Path::new(&self.storage_path).join(".transcoded"),
                core.blob_handler.clone(),
                maintenance_pool.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // §2 of the storage-consistency plan: the other half of the deletion
        // path. `dedup_gc` reaps unreferenced rows and records the deletion
        // intent in `storage.pending_actions` in the same transaction; this job
        // unlinks the objects and clears the rows.
        //
        // Registered WITH an interval, unlike almost everything else here. The
        // drain defers anything enqueued mid-run to the next run, so on-demand
        // only would leave fresh entries waiting for a human — which is precisely
        // how `dedup_gc` came to accumulate 29 unreclaimed blobs on a live
        // instance: registered `None, // on-demand`, and nothing ever triggered
        // it.
        let _ = Arc::new(
            crate::infrastructure::services::backend_reclaim_service::BackendReclaim::new(
                maintenance_pool.clone(),
                core.blob_handler.backend().clone(),
            ),
        )
        .register_recoverable_job(
            &core.job_registry,
            &job_store_provider_dyn,
            Some(crate::infrastructure::services::backend_reclaim_service::RECLAIM_INTERVAL),
        )
        .await;

        // §6: sweep the disk cache for entries whose content is gone.
        //
        // Registered only when a cache exists — Local backends have none, so
        // there is no second copy of anything to go stale. This is about PRIVACY
        // rather than space: the cache sits outside the encryption wrapper, so
        // its entries are plaintext while the remote holds ciphertext, and
        // capacity eviction alone can leave a stale entry indefinitely on a cache
        // that is not full.
        if let Some(cache) = core.blob_cache.clone() {
            let _ = Arc::new(
                crate::infrastructure::services::backend_cache_cleanup_service::BackendCacheCleanup::new(
                    maintenance_pool.clone(),
                    cache,
                ),
            )
            .register_recoverable_job(
                &core.job_registry,
                &job_store_provider_dyn,
                Some(crate::infrastructure::services::backend_cache_cleanup_service::CACHE_CLEANUP_INTERVAL),
            )
            .await;
        }

        // §1 of the storage-consistency plan: the pre-CDC re-chunk migration,
        // promoted from a detached boot task to a job. Registered here rather
        // than only spawned so convergence is observable — the whole point of
        // finishing this migration is being able to DELETE the legacy
        // whole-file read paths, and that decision needs a number an operator
        // can see rather than a grep over boot logs.
        let _ = Arc::new(
            crate::infrastructure::services::backend_rechunk_service::BackendRechunk::new(
                core.blob_handler.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // The alerting chain's own end-to-end check: records one synthetic
        // finding so the transition diff, the severity threshold and every
        // configured channel are all exercised by a real run. Read-only,
        // on-demand only, and registered unconditionally — a CI-only path
        // would not be the path production runs, which is the thing being
        // verified.
        let _ = Arc::new(
            crate::infrastructure::services::notify_selftest_service::NotifySelftestJob::new(),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Both satellite tables, checked for mappings whose Blob is gone.
        // Nothing else can: a row whose SOURCE was reaped still holds a valid
        // reference to a real artifact with a correct refcount, so every
        // other check agrees the system is healthy while the artifact is
        // pinned forever. Read-only unless `?repair=true`, which releases
        // the pinned references through `remove_reference` — hence the
        // dedup service here.
        let _ = Arc::new(
            crate::infrastructure::services::satellites_consistency_service::SatellitesConsistencyCheck::new(
                maintenance_pool.clone(),
                core.blob_handler.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Re-identify stored content from its magic bytes and correct the
        // type (plus the category it sorts and filters under), then
        // re-extract metadata for whatever moved.
        //
        // **Interval `None` — on demand only.** A run can read the head of
        // every distinct content in the corpus, which on a metered backend
        // is a bill. Its name deliberately avoids the `_consistency`
        // suffix for the same reason: `consistency_batch_service`
        // auto-enrols anything ending that way into the weekly sweep.
        //
        // Takes both metadata services and calls their public methods —
        // the job carries no extraction logic of its own. Audio is
        // `Option` because the feature can be off; the job then simply
        // skips the audio arm.
        //
        // The container probe is Option for the same reason video
        // thumbnails are: ffprobe may not be installed. Absent, the four
        // ambiguous container types keep their default reading and a
        // later run corrects them — nothing fails and nothing is
        // guessed.
        let container_probe = {
            let ffprobe_path =
                ContainerProbe::path_from_ffmpeg(&self.config.video_thumbnails.ffmpeg_path);
            if ContainerProbe::is_available(&ffprobe_path) {
                tracing::info!(
                    "🎚️  content_rescan can resolve audio-vs-video containers (ffprobe '{}')",
                    ffprobe_path
                );
                Some(Arc::new(ContainerProbe::new(
                    ffprobe_path,
                    2,
                    std::time::Duration::from_secs(self.config.video_thumbnails.timeout_secs),
                )))
            } else {
                tracing::info!(
                    "🎚️  ffprobe not found at '{}' — content_rescan will leave audio-only \
                     MP4/WebM/Matroska and Theora-in-Ogg at their container default",
                    ffprobe_path
                );
                None
            }
        };

        let _ = Arc::new(
            crate::infrastructure::services::content_rescan_service::ContentRescan::new(
                maintenance_pool.clone(),
                core.blob_handler.clone(),
                core.audio_metadata_service.clone(),
                core.media_metadata_service.clone(),
                container_probe,
                self.config.temp_dir.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Its file-keyed twin: `ext-{file_id}.jpg` previews the user uploaded,
        // which no copy path duplicates today. Separate job, separate keying —
        // routing these into the content-keyed table would share one user's
        // preview onto every file with identical content.
        let _ = Arc::new(
            crate::infrastructure::services::thumb_attached_import_service::ThumbAttachedImport::new(
                std::path::Path::new(&self.storage_path).join(".thumbnails"),
                core.blob_handler.clone(),
                maintenance_pool.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Third recoverable-run tenant. Iterates `storage.files`
        // and reports parent-folder-trashed cascade misses,
        // `missing_blob` (data-loss indicator — file references
        // absent blob row), and `blob_size_mismatch` (denormalised
        // size drift). One SQL round-trip loads folder + blob via
        // two LEFT JOINs; per-row branches key off the join
        // results.
        let _ = Arc::new(
            crate::infrastructure::services::files_consistency_service::FilesConsistencyCheck::new(
                maintenance_pool.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Fourth recoverable-run tenant. Iterates `storage.blobs` and
        // checks the reference-counting invariant `dedup_gc` relies on:
        // `refcount_mismatch` (inconsistent — an under-count lets GC reap
        // a live blob, an over-count pins a dead one), repairable under
        // `?repair=true`.
        //
        // DB-only, and takes no backend. Physical checks — missing bytes,
        // orphaned bytes, bit-rot — all belong to `backend_consistency`,
        // which merge-joins the backend enumeration against this same
        // table in one pass. This tenant used to probe the backend once
        // per row for missing bytes, which found strictly less than the
        // merge-join at N round-trips instead of one enumeration.
        let _ = Arc::new(
            crate::infrastructure::services::blobs_consistency_service::BlobsConsistencyCheck::new(
                maintenance_pool.clone(),
                // Same registry instance GC reaps from — see
                // BlobHandler::reference_registry.
                core.blob_handler.reference_registry(),
                // Job registry, for the `blob_orphan_stalled` grace: the
                // threshold is derived from the live GC cadence, so it
                // must be read after `set_schedule` has applied
                // OXICLOUD_JOBS_SCHEDULED. Held weakly — see the field doc.
                &core.job_registry,
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Fifth recoverable-run tenant. Iterates the storage
        // backend (via `BlobStorageBackend::list_blob_hashes`) and
        // reports every physical blob that has no matching row in
        // `storage.blobs`. Closes the reference graph together with
        // `blobs_consistency`: this tenant walks backend→DB, that
        // one walks DB→backend. Enumeration is backend-specific but
        // the tenant is fully backend-agnostic — each backend owns
        // its own layout knowledge (local walks `.blobs/`, S3 uses
        // ListObjectsV2, migration wrapper refuses mid-migration).
        let _ = Arc::new(
            crate::infrastructure::services::backend_consistency_service::BackendConsistencyCheck::new(
                maintenance_pool.clone(),
                core.blob_backend.clone(),
                core.config.storage_entries.clone(),
                self.storage_path.clone(),
            ),
        )
        .register_recoverable_job(&core.job_registry, &job_store_provider_dyn)
        .await;

        // Retention sweep over the scheduler's OWN tables. Registered
        // here, after the tenants, because it is about their output
        // rather than about storage.
        //
        // Scheduled by default — a weekly `consistency_batch` writes a run
        // row per detector and a finding row per persisting problem, and
        // until now nothing applied the 30-day window the admin purge
        // button has always offered.
        let _ = Arc::new(
            crate::infrastructure::services::job_runs_cleanup_service::JobRunsCleanupService::new(
                job_store_provider_dyn.clone(),
            ),
        )
        .register(&core.job_registry)
        .await;

        // Expired chunked-upload sessions. Was an hourly `tokio::spawn`
        // inside `ChunkedUploadService::new`, which left an operator
        // watching the upload directory fill with no way to ask how many
        // sessions were reaped, how many unlinks failed, or whether the
        // loop was running — the same gap `backend_rechunk` was promoted
        // out of. The session map is shared, not copied, so the job sees
        // sessions created after this point.
        {
            let (sessions, temp_base_dir) = core.chunked_upload_service.cleanup_handles();
            let _ = Arc::new(
                crate::infrastructure::services::uploads_cleanup_service::UploadsCleanup::new(
                    sessions,
                    temp_base_dir,
                ),
            )
            .register(&core.job_registry)
            .await;
        }

        // "Run all consistency checks" coordinator. Plain JobHandler
        // (not RecoverableJobHandler) — it dispatches, doesn't scan.
        // MUST register AFTER every `*_consistency` tenant so the
        // snapshot ordering in `GET /api/admin/jobs` shows children
        // then wrapper; snapshot filtering happens at run time so
        // late registration is fine. Weak<JobRegistry> internally
        // breaks the Arc cycle.
        let _ = Arc::new(
            crate::infrastructure::services::consistency_batch_service::ConsistencyBatch::new(
                &core.job_registry,
            ),
        )
        .register_job(&core.job_registry)
        .await;

        // 2. Repository services (requires PgPool for all metadata)
        let repos = self.create_repository_services(&core, &pool);

        // 3a. Authorization engine — must exist before application services
        // because services hold an Arc<PgAclEngine> for ReBAC checks.
        // SubjectGroupPgRepository is constructed here too so the engine can
        // expand a user's transitive group set on cache misses.
        //
        // Moved above the eager recent-service build so `create_recent_service`
        // can receive an `Arc<PgAclEngine>` — the Read gate on
        // `record_item_access` (post-Drive AuthZ audit fix) needs it.
        let subject_group_repo = Arc::new(
            crate::infrastructure::repositories::pg::SubjectGroupPgRepository::new(pool.clone()),
        );
        // Backend write-lock gate. Typed-reason primitive that
        // supersedes the single-purpose `migration_readonly` atomic
        // of the previous design — one gate, several holders
        // (migration, backup, rotation, operator-driven external).
        // Seeded in order of specificity:
        //   1. the typed holder row carries the full reason across
        //      restart (what, who, when);
        //   2. the legacy `migration_readonly` bool is the fallback
        //      for pre-upgrade state (coarse "Migration(legacy)").
        // The gate exposes an `AtomicBool` handle that the AuthZ
        // engine and the server-status middleware keep reading on
        // the hot path — no `RwLock` on every mutating permission
        // check. Writes to that atomic flow EXCLUSIVELY through the
        // gate's acquire/release methods now; nobody flips it
        // directly any more. The boot clear rule (§Read-only mode)
        // runs after this seeding, after the boot recovery sweep —
        // enough for the runtime state machine to decide whether
        // to keep or clear.
        let legacy_migration_readonly =
            crate::infrastructure::services::entry_backend::load_migration_readonly(&pool).await;
        let typed_holder =
            crate::infrastructure::services::entry_backend::load_backend_write_lock_holder(
                &pool,
                legacy_migration_readonly,
            )
            .await;
        let backend_write_gate = Arc::new(
            crate::application::services::backend_write_gate::BackendWriteGate::new_seeded(
                typed_holder.clone(),
            ),
        );
        // Fast-path handle = the gate's internal atomic. Every reader
        // that previously held `Arc<AtomicBool>` directly (AuthZ,
        // server-status) now holds this handle instead — same type,
        // same `.load(Relaxed)` call, zero behavioural change.
        let migration_readonly = backend_write_gate.fast_path_handle();
        // Ops banner service — seeded from the persisted JSONB row.
        // One banner service per process; `AppState` holds the Arc.
        // Boot-time load is cheap (one SELECT, bounded JSON).
        let initial_banners =
            crate::application::services::ops_banner_service::load_ops_banners(&pool).await;
        let ops_banner_service = Arc::new(
            crate::application::services::ops_banner_service::OpsBannerService::new(
                initial_banners,
                pool.clone(),
            ),
        );

        if backend_write_gate.is_held() {
            let reason = backend_write_gate.held_by();
            tracing::warn!(
                target: "oxicloud::scheduler",
                event = "storage.backend_write_lock.loaded_held_at_boot",
                reason = ?reason.as_ref().map(|r| r.kind()),
                "Server booted with the backend write-lock held — writes will be refused by \
                 AuthZ and backend-writer jobs will defer until the gate is released (either \
                 by the boot-clear rule, by the holding operation completing, or via the admin \
                 storage tab)."
            );
        }

        let authorization = build_authorization_engine(
            pool.clone(),
            repos.folder_repository.clone(),
            repos.file_read_repository.clone(),
            subject_group_repo.clone(),
            migration_readonly.clone(),
            self.config.auth.authz_engine.as_deref(),
        );

        // Recent service + recording hook are built up-front so the
        // hook can be threaded into `create_application_services` below.
        // The file services hold the hook directly so every authorised
        // `_with_perms` read/write fires into `auth.user_recent_files`
        // without per-handler wiring.
        //
        // The back-edge `recent_service_eager.set_resource_access_hook`
        // closes the loop so the clear/remove handlers can drop the
        // hook's in-memory throttle entries — without it a freshly
        // cleared Recent list refuses to re-record the same file for a
        // full TTL window, surfacing as "I cleared, opened the file,
        // and Recent is still empty" (caught by tests/api/recent.hurl
        // step 8).
        let recent_service_eager = self.create_recent_service(&pool, &authorization);
        let resource_access_hook: Arc<
            dyn crate::application::ports::resource_access_hook::ResourceAccessHook,
        > = Arc::new(
            crate::infrastructure::services::recent_recording_hook::RecentRecordingHook::new(
                recent_service_eager.clone(),
            ),
        );
        recent_service_eager.set_resource_access_hook(resource_access_hook.clone());

        // Drive repository — needed both by the lifecycle hook (when auth
        // is enabled) and by `GET /api/drives` on the final `AppState`,
        // so declared at the outer scope.
        let drive_repo =
            Arc::new(crate::infrastructure::repositories::pg::DrivePgRepository::new(pool.clone()));

        // Message bus: constructed BEFORE the trash service so trash-first
        // deletes can publish `FolderDeleted` on the parent folder's
        // topic (folder-view live refresh). Wired with a no-op replicator
        // — multi-instance broker is a follow-up per
        // `docs/architecture/message-bus-and-notifications.md § Roadmap`. Spawns its own GC task in
        // `with_replicator`; no supervisor setup required.
        let bus = crate::infrastructure::services::in_process_message_bus::InProcessMessageBus::with_replicator(
            Arc::new(crate::application::ports::message_bus_ports::NoopReplicator),
        );

        // Wire the bus into the JobRegistry so `dispatch` (both the
        // periodic supervisor and the manual `trigger` paths) can
        // publish `JobRunStarted` / `JobRunEnded` on `Topic::Job(name)`.
        // Set here — after both the bus and the registry are
        // constructed — via `OnceLock`. Silent no-op on subsequent
        // calls; unit tests that build a registry without a bus just
        // skip this.
        let bus_for_jobs: Arc<dyn crate::application::ports::message_bus_ports::MessageBus> =
            bus.clone();
        core.job_registry.set_message_bus(bus_for_jobs);
        core.job_registry
            .set_backend_write_gate(backend_write_gate.clone());

        // WebSocket ticket store — see `rt_ticket_store` module doc for
        // why this exists (DPoP-bound sessions can't be re-proofed on
        // a browser-issued WS upgrade). Reaper task runs for the app
        // lifetime; its handle is dropped intentionally — the task
        // survives on the runtime, and cancellation is handled by
        // graceful shutdown killing the runtime.
        let rt_ticket_store =
            crate::infrastructure::services::rt_ticket_store::RtTicketStore::new();
        let _reaper = Arc::clone(&rt_ticket_store).spawn_reaper();

        // Share mounts (docs/plan/share-mounts.md). Group expansion is
        // attached once the group service exists (OnceLock setter below).
        let share_mount_service: Arc<
            crate::application::services::share_mount_service::ShareMountService,
        > = Arc::new(
            crate::application::services::share_mount_service::ShareMountService::new(
                Arc::new(
                    crate::infrastructure::repositories::pg::ShareMountPgRepository::new(
                        pool.clone(),
                    ),
                ),
                drive_repo.clone(),
                authorization.clone(),
                repos.folder_repository.clone(),
                self.config.features.share_mount_folder.clone(),
                self.config.features.links_mode,
            ),
        );

        // 3b. Storage usage / quota service (needed by the instant-upload
        // path inside the application services, re-exposed on AppState for
        // the handler-side quota checks of the byte-upload paths, AND
        // injected into TrashService below so `restore_item` can run the
        // same envelope + per-drive quota precheck every write path uses).
        let storage_usage = self
            .create_storage_usage_service(
                &repos,
                &pool,
                &maintenance_pool,
                drive_repo.clone(),
                &core,
            )
            .await;

        // 3c. Trash service (needed before application services). Takes
        // `storage_usage` so restore honours quota.
        let trash_service = self
            .create_trash_service(
                &repos,
                &core,
                &authorization,
                &drive_repo,
                &bus,
                &storage_usage,
                share_mount_service.clone(),
            )
            .await;

        // 3d. Content index (embedded Tantivy) — opened before application
        // services so SearchService can hold the query port; the feeding
        // worker starts further down with the maintenance pool.
        let content_index = self.create_content_index();

        // Single plugin manager, surfaced as its two ports: the dispatch port
        // (shared by every event bridge — file uploads here, user logins at the
        // auth-services wiring below) and the management port (stored on
        // AppState for the admin API). Created once so plugins load exactly once
        // regardless of how many events they observe.
        let (plugin_dispatch, plugin_management) = self.create_plugin_ports();

        // 4. Application services (with trash + authz already wired)
        // External mount registry + router. Built before the application
        // services because `FolderService` holds the router to branch listing
        // onto the provider. The router is always present (an empty registry is
        // a cheap no-op); when the feature is enabled we load the configured
        // mounts and build their providers up front. The registry is
        // interior-mutable (arc-swap), so reloading here is visible to every
        // holder of the shared router.
        let mount_registry =
            Arc::new(crate::application::services::mount_registry::MountRegistry::empty());
        if self.config.features.enable_external_mounts {
            let repo = crate::infrastructure::repositories::pg::ExternalMountPgRepository::new(
                pool.clone(),
            );
            let factory =
                crate::infrastructure::services::mount_provider_factory::DefaultMountProviderFactory::new();
            mount_registry.reload(&repo, &factory).await;
        }
        let mount_router = Arc::new(
            crate::application::services::external_mount_router::MountRouter::new(mount_registry),
        );

        let mut apps = self.create_application_services(
            &core,
            &repos,
            trash_service.clone(),
            &authorization,
            &drive_repo,
            &storage_usage,
            content_index.as_ref().map(|(idx, _)| idx.clone()),
            plugin_dispatch.clone(),
            mount_router.clone(),
            Some(resource_access_hook.clone()),
            &bus,
            share_mount_service.clone(),
        );

        // 5. Share service
        let share_service = self.create_share_service(
            &repos,
            &pool,
            &authorization,
            &drive_repo,
            apps.search_service.clone(),
            share_mount_service.clone(),
        );
        apps.share_service = share_service.clone();

        // 6. Database-dependent services (PgPool always available in blob model)
        let favorites_service: Option<Arc<FavoritesService>>;
        let recent_service: Option<Arc<RecentService>>;
        let places_service: Option<Arc<PlacesService>>;
        let people_service: Option<Arc<PeopleService>>;
        let storage_usage_service: Option<Arc<StorageUsageService>>;
        let grant_cleanup_service: Option<
            Arc<crate::infrastructure::services::grant_cleanup_service::GrantCleanupService>,
        >;
        let app_password_cleanup_service: Option<
            Arc<
                crate::infrastructure::services::app_password_cleanup_service::AppPasswordCleanupService,
            >,
        >;
        // Auth services are now always constructed (feat/remove-useless-auth-flag).
        // Kept as Option because downstream code still unwraps / matches,
        // but the inner `None` initialiser is unreachable now that the
        // auth-disabled branch is gone.
        #[allow(unused_assignments)]
        let mut auth_services: Option<crate::common::di::AuthServices> = None;
        let mut nextcloud_services: Option<NextcloudServices> = None;
        // Lifted out of the database-services block so PR 9's invite
        // orchestrator (built at AppState-assembly time below) can share
        // the same lifecycle dispatcher. The inner block at line ~682
        // is unconditional and always assigns; the `#[allow]` silences
        // the rustc warning that the `None` initialiser is never read.
        #[allow(unused_assignments)]
        let mut user_lifecycle_handle: Option<
            Arc<crate::application::services::user_lifecycle_service::UserLifecycleService>,
        > = None;

        {
            let favs =
                self.create_favorites_service(&pool, &authorization, apps.search_service.clone());
            favorites_service = Some(favs.clone());
            apps.favorites_service = Some(favs);

            // Already built up-front so the file services could hold the
            // RecentRecordingHook — reuse the same Arc here so AppState and
            // the recording hook share one service instance.
            recent_service = Some(recent_service_eager.clone());
            apps.recent_service = Some(recent_service_eager.clone());

            // `enable_photos` is the parent gate: Places and People are
            // photo-library sub-features (map tab + People tab), so an
            // operator who disables the photo library at the top level
            // must not get a running sub-service even if the narrower
            // sub-flag is still true. Same shape as the search / content
            // index relationship.
            places_service =
                if core.config.features.enable_photos && core.config.features.enable_places {
                    Some(self.create_places_service(&repos.file_read_repository))
                } else {
                    None
                };

            people_service =
                if core.config.features.enable_photos && core.config.features.enable_faces {
                    Some(self.create_people_service(&pool))
                } else {
                    None
                };

            storage_usage_service = Some(storage_usage.clone());

            self.start_tree_etag_flush_job(&maintenance_pool);

            // Session janitor — bulk-deletes `auth.sessions` rows past
            // the retention window (90 days beyond `expires_at`). Runs
            // once every 24h on the maintenance pool.
            let _ = self
                .create_session_cleanup_service(&maintenance_pool, &core)
                .await;
            self.start_sync_log_retention_job(&maintenance_pool, &core)
                .await;

            self.start_db_pool_monitor(&pool);

            self.start_content_index_job(&maintenance_pool, &core, content_index);

            grant_cleanup_service = if core.config.features.grant_cleanup.enabled {
                // Self-registering constructor chain. Grant-cleanup owns
                // its interval + on `?force=true` handling; DI only decides
                // whether to instantiate at all (feature-gated).
                let svc = Arc::new(
                    crate::infrastructure::services::grant_cleanup_service::GrantCleanupService::new(
                        authorization.clone(),
                        core.config.features.grant_cleanup.grace_days,
                        core.config.features.grant_cleanup.interval_hours,
                    ),
                )
                .register(&core.job_registry)
                .await;
                Some(svc)
            } else {
                tracing::info!(
                    "Grant-cleanup daemon disabled by OXICLOUD_GRANT_CLEANUP_ENABLED=false"
                );
                None
            };

            // App-password janitor. No feature gate, deliberately:
            // credential hygiene is not optional, and the job only
            // DELETES rows — with app passwords unused the table is empty
            // and a sweep is a no-op. An operator who wants it effectively
            // inert widens the windows, which keeps that decision visible
            // in configuration rather than hidden behind a boolean.
            //
            // Maintenance pool, like the other sweepers: a bulk DELETE
            // must not compete with user-facing queries for connections.
            app_password_cleanup_service = {
                let svc = Arc::new(
                    crate::infrastructure::services::app_password_cleanup_service::AppPasswordCleanupService::new(
                        Arc::new(
                            crate::infrastructure::repositories::pg::AppPasswordPgRepository::new(
                                maintenance_pool.clone(),
                            ),
                        ),
                        core.config.features.app_password_lifecycle.idle_policy(),
                        core.config.features.app_password_lifecycle.cleanup_grace_days,
                        core.config
                            .features
                            .app_password_lifecycle
                            .cleanup_interval_hours,
                    ),
                )
                .register(&core.job_registry)
                .await;
                Some(svc)
            };

            let links_job = Arc::new(
                crate::infrastructure::services::links_settle_job::LinksSettleJob::new(
                    share_mount_service.clone(),
                    Arc::new(
                        crate::infrastructure::repositories::pg::ShareMountPgRepository::new(
                            maintenance_pool.clone(),
                        ),
                    ),
                    Arc::new(
                        crate::infrastructure::repositories::pg::LinkEventsPgRepository::new(
                            maintenance_pool.clone(),
                        ),
                    ),
                ),
            );
            core.job_registry
                .register(
                    links_job,
                    Some(std::time::Duration::from_millis(
                        core.config.features.links_settle_interval_ms,
                    )),
                    None,
                )
                .await;
            share_mount_service.set_job_registry(core.job_registry.clone());

            core.job_registry
                .register(
                    Arc::new(
                        crate::infrastructure::services::links_expiry_sweep_job::LinksExpirySweepJob::new(
                            Arc::new(
                                crate::infrastructure::repositories::pg::LinkEventsPgRepository::new(
                                    maintenance_pool.clone(),
                                ),
                            ),
                            Arc::new(
                                crate::infrastructure::repositories::pg::SettingsPgRepository::new(
                                    maintenance_pool.clone(),
                                ),
                            ),
                            Some(share_mount_service.clone()),
                        ),
                    ),
                    Some(std::time::Duration::from_secs(
                        core.config.features.links_expiry_sweep_secs,
                    )),
                    None,
                )
                .await;

            {
                use crate::domain::repositories::settings_repository::SettingsRepository as _;
                use crate::infrastructure::services::links_backfill_job as lb;
                let links_mode = core.config.features.links_mode;
                let settings = Arc::new(
                    crate::infrastructure::repositories::pg::SettingsPgRepository::new(
                        maintenance_pool.clone(),
                    ),
                );
                core.job_registry
                    .register(
                        Arc::new(lb::LinksBackfillJob::new(
                            Arc::new(
                                crate::infrastructure::repositories::pg::LinkEventsPgRepository::new(
                                    maintenance_pool.clone(),
                                ),
                            ),
                            settings.clone(),
                            links_mode,
                            Some(share_mount_service.clone()),
                        )),
                        None,
                        None,
                    )
                    .await;
                core.job_registry
                    .register(
                        Arc::new(lb::LinksDropJob::new(
                            Arc::new(
                                crate::infrastructure::repositories::pg::ShareMountPgRepository::new(
                                    maintenance_pool.clone(),
                                ),
                            ),
                            links_mode,
                        )),
                        None,
                        None,
                    )
                    .await;

                let applied = match settings.get(lb::MODE_APPLIED_KEY).await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::error!(target: "oxicloud::links", error = %e, "cannot read links.mode_applied");
                        None
                    }
                };
                let want = links_mode.as_str();
                if applied.as_deref() != Some(want) {
                    match links_mode {
                        crate::common::config::LinksMode::Auto => {
                            let registry = core.job_registry.clone();
                            tokio::spawn(async move {
                                registry
                                    .trigger(
                                        lb::LINKS_BACKFILL_JOB_NAME,
                                        &crate::infrastructure::scheduler::JobRunArgs::default(),
                                    )
                                    .await;
                            });
                        }
                        crate::common::config::LinksMode::Off => {
                            if let Err(e) = settings
                                .set(lb::MODE_APPLIED_KEY, want, "links", false, None)
                                .await
                            {
                                tracing::error!(target: "oxicloud::links", error = %e, "cannot record links.mode_applied");
                            }
                        }
                    }
                }
            }

            // User-lifecycle dispatcher. Hook order is registration order;
            // document dependencies inline if/when any arise. Today:
            //   1. AuditLifecycleHook             — fires first so the
            //                                       audit event is recorded
            //                                       even if a later hook
            //                                       errors out.
            //   2. PersonalDriveLifecycleHook        — provisions the user's
            //                                       home folder on
            //                                       created/login (no-op
            //                                       for external users).
            //   3. AuthzCacheLifecycleHook        — invalidates the
            //                                       Moka group-expansion
            //                                       cache on logout/delete
            //                                       so a re-login sees fresh
            //                                       membership immediately.
            //   4. SessionRevocationLifecycleHook — explicit per-user
            //                                       session revocation on
            //                                       delete (with audit) —
            //                                       replaces the silent FK
            //                                       CASCADE.
            //   5. ExternalIdentityLifecycleHook  — audit + magic-link
            //                                       token cleanup. Logs an
            //                                       audit event for any
            //                                       external user that gets
            //                                       created or logs in;
            //                                       transactionally clears
            //                                       outstanding magic-link
            //                                       tokens on delete (so a
            //                                       new user reusing the
            //                                       same id can never
            //                                       inherit an old token).
            //                                       Last in the chain so it
            //                                       observes the latest
            //                                       user state before the
            //                                       chain commits.
            let session_repo_for_hook = Arc::new(SessionPgRepository::new(pool.clone()));
            let magic_link_repo: Arc<
                dyn crate::domain::repositories::magic_link_token_repository::MagicLinkTokenRepository,
            > = Arc::new(
                crate::infrastructure::repositories::pg::MagicLinkTokenPgRepository::new(
                    pool.clone(),
                ),
            );

            // CalDAV / CardDAV storage — constructed here (rather than in
            // block #10 below) so the two default-provisioning lifecycle
            // hooks can be wired into `user_lifecycle_builder` with the
            // rest of the chain. The Arcs are cloned into both the hooks
            // and, later, into their respective services — cheap and
            // matches the pattern used for `drive_repo` above.
            let calendar_repo_for_hook: Arc<
                crate::infrastructure::repositories::pg::CalendarPgRepository,
            > = Arc::new(
                crate::infrastructure::repositories::pg::CalendarPgRepository::new(pool.clone()),
            );
            let event_repo_for_hook: Arc<
                crate::infrastructure::repositories::pg::CalendarEventPgRepository,
            > = Arc::new(
                crate::infrastructure::repositories::pg::CalendarEventPgRepository::new(
                    pool.clone(),
                ),
            );
            let todo_repo_for_hook: Arc<
                crate::infrastructure::repositories::pg::CalendarTodoPgRepository,
            > = Arc::new(
                crate::infrastructure::repositories::pg::CalendarTodoPgRepository::new(
                    pool.clone(),
                ),
            );
            let calendar_storage_for_hook = Arc::new(
                crate::infrastructure::adapters::calendar_storage_adapter::CalendarStorageAdapter::new(
                    calendar_repo_for_hook.clone(),
                    event_repo_for_hook.clone(),
                    todo_repo_for_hook.clone(),
                )
            );
            let address_book_repo_for_hook: Arc<AddressBookPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::AddressBookPgRepository::new(pool.clone()),
            );
            let contact_repo_for_hook: Arc<ContactPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::ContactPgRepository::new(pool.clone()),
            );
            let group_repo_for_hook: Arc<ContactGroupPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::ContactGroupPgRepository::new(
                    pool.clone(),
                ),
            );
            let contact_storage_for_hook = Arc::new(
                crate::infrastructure::adapters::contact_storage_adapter::ContactStorageAdapter::new(
                    address_book_repo_for_hook.clone(),
                    contact_repo_for_hook.clone(),
                    group_repo_for_hook.clone(),
                ),
            );

            let mut user_lifecycle_builder =
                crate::application::services::user_lifecycle_service::UserLifecycleService::new()
                    .with_hook(Arc::new(
                        crate::application::services::user_lifecycle_service::AuditLifecycleHook,
                    ))
                    .with_hook(Arc::new(
                        crate::application::services::folder_service::PersonalDriveLifecycleHook::new(
                            drive_repo.clone(),
                            authorization.clone(),
                        ),
                    ))
                    .with_hook(Arc::new(
                        crate::application::services::calendar_service::DefaultCalendarLifecycleHook::new(
                            calendar_storage_for_hook.clone(),
                            authorization.clone(),
                        ),
                    ))
                    .with_hook(Arc::new(
                        crate::application::services::contact_service::DefaultAddressBookLifecycleHook::new(
                            address_book_repo_for_hook.clone(),
                            contact_storage_for_hook.clone(),
                            authorization.clone(),
                        ),
                    ))
                    .with_hook(Arc::new(
                        crate::infrastructure::services::pg_acl_engine::AuthzCacheLifecycleHook::new(
                            authorization.clone(),
                        ),
                    ))
                    .with_hook(Arc::new(
                        crate::application::services::user_lifecycle_service::SessionRevocationLifecycleHook::new(
                            session_repo_for_hook,
                        ),
                    ))
                    .with_hook(Arc::new(
                        crate::application::services::external_identity_service::ExternalIdentityLifecycleHook::new()
                            .with_magic_link_repo(magic_link_repo.clone()),
                    ));

            // Plugin user.login bridge — shares the single plugin dispatch with
            // the file-upload bridge. Registered only when plugins are active;
            // inert until auth is enabled (the dispatcher is never fired otherwise).
            if let Some(dispatch) = &plugin_dispatch {
                user_lifecycle_builder = user_lifecycle_builder.with_hook(Arc::new(
                    crate::application::adapters::plugin_user_lifecycle_hook::PluginUserLifecycleHook::new(
                        dispatch.clone(),
                    ),
                ));
            }
            let user_lifecycle = Arc::new(user_lifecycle_builder);

            // Auth services. Always constructed — authentication is
            // unconditional since feat/remove-useless-auth-flag retired
            // `OXICLOUD_ENABLE_AUTH`. Folder service no longer threaded
            // here — PR 3 moved home-folder provisioning into
            // PersonalDriveLifecycleHook, which already holds an Arc to
            // the folder service via the user_lifecycle dispatcher.
            //
            // OPAQUE repo built here (pre-`create_auth_services`) so
            // the AuthApplicationService gets the Phase 4 gate wired
            // at construction time — before Arc-wrapping locks the
            // shape. Gate fires only when `effective_mode != Off`;
            // an OPAQUE-off deployment gets `None` and legacy login
            // stays open for every user (including anyone with a
            // stale `opaque_migrated_at` from a previous rollout).
            let opaque_repo_for_auth: Option<
                Arc<dyn crate::application::ports::opaque_ports::OpaqueRepositoryPort>,
            > = {
                use crate::infrastructure::services::opaque_service::OpaqueMode;
                if self.config.opaque.effective_mode(&self.config.auth) != OpaqueMode::Off {
                    Some(Arc::new(
                        crate::infrastructure::repositories::pg::OpaquePgRepository::new(
                            pool.clone(),
                        ),
                    ))
                } else {
                    None
                }
            };
            let services = crate::infrastructure::auth_factory::create_auth_services(
                &self.config,
                pool.clone(),
                user_lifecycle.clone(),
                opaque_repo_for_auth,
                registration_enabled.clone(),
            )
            .await
            .map_err(|e| {
                // SECURITY: fail-closed. If auth services cannot be
                // created, propagate the error so the server refuses
                // to start — never degrade to public mode.
                tracing::error!("FATAL: auth services failed to initialize: {}", e);
                DomainError::internal_error(
                    "AuthInit",
                    format!(
                        "Auth services failed: {}. Refusing to start without authentication.",
                        e
                    ),
                )
            })?;

            tracing::info!("Authentication services initialized successfully");
            auth_services = Some(services);

            user_lifecycle_handle = Some(user_lifecycle);
        }

        // OPAQUE aPAKE substrate — construct only when effective_mode != Off.
        // The `effective_mode` helper resolves the cross-check against
        // `OXICLOUD_AUTH_METHODS` (password must be enabled for OPAQUE to
        // have anything to shadow), so OIDC-only / magic-link-only
        // deployments transparently get `opaque_service = None` even if
        // the operator accidentally set `OXICLOUD_AUTH_OPAQUE_MODE=migrate`.
        //
        // Failing here (missing SERVER_SETUP, malformed base64, ciphersuite
        // drift) refuses server boot — same fail-closed posture as the
        // auth-service init above. Better to catch a misconfigured
        // deployment at startup than at first login attempt.
        let opaque_service = {
            use crate::infrastructure::services::opaque_service::{OpaqueMode, OpaqueService};
            let effective = self.config.opaque.effective_mode(&self.config.auth);
            if effective == OpaqueMode::Off {
                None
            } else {
                let svc = OpaqueService::from_config(self.config.opaque.clone()).map_err(|e| {
                    tracing::error!(
                        "FATAL: OPAQUE mode is {:?} but service failed to initialize: {}",
                        effective,
                        e
                    );
                    DomainError::internal_error(
                        "OpaqueInit",
                        format!(
                            "OXICLOUD_AUTH_OPAQUE_MODE={:?} but the OPAQUE service failed: {}. \
                             Persist a valid OXICLOUD_AUTH_OPAQUE_SERVER_SETUP or set \
                             OXICLOUD_AUTH_OPAQUE_MODE=off. Refusing to start.",
                            effective, e
                        ),
                    )
                })?;
                tracing::info!(
                    target: "audit",
                    event = "opaque.service_initialized",
                    mode = ?effective,
                    ciphersuite_version = svc.ciphersuite_version(),
                    "OPAQUE substrate active — endpoints will be wired in a subsequent phase"
                );
                Some(Arc::new(svc))
            }
        };

        // OPAQUE persistence repo — mirrors the service's mode gate so
        // both are `Some`/`None` in lock-step. Kept as
        // `Arc<dyn OpaqueRepositoryPort>` on `AppState` so future
        // handlers can inject the trait instead of the concrete PG
        // type — matches the trait-first convention used by
        // FavoritesRepositoryPort / RecentItemsRepositoryPort.
        let opaque_repo: Option<
            Arc<dyn crate::application::ports::opaque_ports::OpaqueRepositoryPort>,
        > = if opaque_service.is_some() {
            Some(Arc::new(
                crate::infrastructure::repositories::pg::OpaquePgRepository::new(pool.clone()),
            ))
        } else {
            None
        };

        // OPAQUE login-exchange cache — holds ServerLogin state between
        // KE1 and KE3 (~60s TTL). Same lock-step gate as the repo and
        // service. Process-local; single-instance deployments only —
        // multi-instance would need Redis or LB session affinity, but
        // the swap is local to this cache since callers use
        // `store`/`take` opaque handles.
        let opaque_login_exchange = if opaque_service.is_some() {
            Some(Arc::new(
                crate::infrastructure::services::opaque_login_exchange::OpaqueLoginExchange::new(),
            ))
        } else {
            None
        };

        // Shared App Password service — always constructed since
        // auth is unconditional (used by both NC routes and native API).
        let shared_app_pw_svc: Option<Arc<AppPasswordService>> = {
            let app_pw_repo: Arc<AppPasswordPgRepository> =
                Arc::new(AppPasswordPgRepository::new(pool.clone()));
            let hasher: Arc<Argon2PasswordHasher> = Arc::new(
                crate::infrastructure::services::password_hasher::Argon2PasswordHasher::new(
                    self.config.auth.hash_memory_cost,
                    self.config.auth.hash_time_cost,
                    self.config.auth.hash_parallelism,
                ),
            );
            let user_repo: Arc<UserPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::UserPgRepository::new(pool.clone()),
            );
            let svc = Arc::new(AppPasswordService::new(
                app_pw_repo,
                hasher,
                user_repo,
                self.config.base_url(),
                // Every Basic-auth request IS a login, so this door owes
                // the same account checks as the session-minting ones.
                self.config.auth.require_verified_email,
                // Idle expiry is enforced in the Basic-auth queries, so
                // this setting decides which credentials still work — not
                // just which rows the janitor eventually removes.
                self.config.features.app_password_lifecycle.idle_policy(),
            ));
            tracing::info!("App Password service initialized (shared)");
            Some(svc)
        };

        // Nextcloud compatibility services
        if self.config.nextcloud.enabled {
            // NC chunked-upload sessions root. Honour `OXICLOUD_CHUNK_DIR`
            // (same env var that the REST chunked service uses) so a single
            // value covers both surfaces and they stay co-located on one
            // filesystem; fall back to `{storage_path}/.uploads/` to match
            // the legacy layout.
            let chunk_root = self
                .config
                .storage
                .chunk_dir
                .clone()
                .unwrap_or_else(|| self.storage_path.join(".uploads"));
            let chunk_base = chunk_root.join("nextcloud");
            let chunked_uploads = Arc::new(NextcloudChunkedUploadService::new(chunk_base));

            let file_id_repo = Arc::new(
                crate::infrastructure::repositories::pg::NextcloudObjectIdRepository::new(
                    pool.clone(),
                ),
            );
            let file_ids = Arc::new(NextcloudFileIdService::new(
                file_id_repo,
                self.config.nextcloud.instance_id.clone(),
            ));

            nextcloud_services = Some(NextcloudServices {
                login_flow: Arc::new(NextcloudLoginFlowService::new(
                    std::time::Duration::from_secs(self.config.nextcloud.login_flow_ttl_secs),
                )),
                app_passwords: shared_app_pw_svc
                    .clone()
                    .expect("AppPasswordService must be available when NC is enabled"),
                file_ids,
                chunked_uploads,
            });
        }

        // 7. Preload translations
        self.preload_translations(&apps.i18n_service).await;

        // 8. Build the ZipService with real application services
        let zip_service: Arc<ZipService> = Arc::new(
            crate::infrastructure::services::zip_service::ZipService::new(
                apps.file_retrieval_service.clone(),
                apps.folder_service.clone(),
            ),
        );
        let mut core = core;
        core.zip_service = Some(zip_service);

        // Session liveness tracker — spawns its own 30 s flush
        // loop at construction. Only built when auth (and thus
        // sessions) exist; when auth is off this is `None` and
        // the middleware never calls it. Uses the maintenance
        // pool so background flushes don't compete with
        // request-serving connections. See
        // [`LastSeenTracker`](crate::infrastructure::services::last_seen_tracker).
        let last_seen_tracker = if auth_services.is_some() {
            Some(
                crate::infrastructure::services::last_seen_tracker::LastSeenTracker::start(
                    maintenance_pool.clone(),
                ),
            )
        } else {
            None
        };

        // Hand the tracker to the auth service too. The refresh grace asks
        // "did the client ever USE the session this rotation minted?", and
        // the `last_seen_at` COLUMN trails activity by up to one flush —
        // without the in-memory half, a child used a second ago reads as
        // never-used and the grace degrades from "closes on client progress"
        // to "closes on a 60s timer" (`docs/plan/refresh-token-grace.md`).
        // Attached here rather than passed to the factory because the
        // tracker only exists once auth does, which is after that call.
        if let (Some(tracker), Some(auth)) = (last_seen_tracker.as_ref(), auth_services.as_ref()) {
            auth.auth_application_service
                .attach_last_seen_tracker(tracker.clone());
        }

        // Same late-attachment reason as the tracker above: app passwords
        // are built after auth, so this cannot go through the builder.
        //
        // What it enables: a password change now DISABLES every app
        // password the user holds. They were surviving it entirely, so
        // someone changing their password because it leaked kept every
        // credential working — including any an attacker minted with the
        // stolen password.
        //
        // Disable rather than delete, so labels, scopes, expiry and device
        // history survive and the user re-enables what they recognise
        // instead of re-creating and re-scoping each client.
        if let (Some(app_pw), Some(auth)) = (shared_app_pw_svc.as_ref(), auth_services.as_ref()) {
            auth.auth_application_service
                .set_app_passwords(app_pw.clone());
        }

        // Session-liveness Prometheus poller — three COUNT(*) reads
        // every 30 s, publishing `oxicloud_sessions_active`,
        // `_active_users`, `_total_non_revoked`. Only spawned when
        // the Prometheus recorder is installed (i.e.,
        // `OXICLOUD_METRICS_LISTEN` is set) — without the recorder
        // the `metrics::gauge!(...)` calls are no-ops and the
        // periodic PG hits would be pure waste. Requires auth for
        // the same reason as `last_seen_tracker`: no sessions to
        // count without it.
        if auth_services.is_some() && self.config.metrics_listen.is_some() {
            crate::infrastructure::services::session_liveness_gauges::spawn(
                maintenance_pool.clone(),
            );
        }

        let theme_loader = Arc::new(crate::infrastructure::services::theme_loader::ThemeLoader {
            config: self.config.themes.clone(),
        });
        let startup_loader = theme_loader.clone();
        let catalogue = tokio::task::spawn_blocking(move || {
            use crate::application::ports::theme_ports::ThemeCatalogueLoader;
            startup_loader.load()
        })
        .await
        .map_err(|e| DomainError::internal_error("Theme", e.to_string()))??;
        // The one construction-time read that is FATAL, and so the one
        // thing standing between `generate-openapi` and a database. It
        // asks which theme is active, which cannot change the shape of the
        // API — so `SpecOnly` resolves to the default instead of reading.
        let settings_repo_for_theme = Arc::new(
            crate::infrastructure::repositories::pg::SettingsPgRepository::new(pool.clone()),
        );
        let theme = match bootstrap {
            Bootstrap::Serving => {
                crate::application::services::theme_service::ThemeService::new(
                    settings_repo_for_theme,
                    catalogue,
                )
                .await?
            }
            Bootstrap::SpecOnly => {
                crate::application::services::theme_service::ThemeService::without_stored_selection(
                    settings_repo_for_theme,
                    catalogue,
                )?
            }
        };
        let theme_service = Arc::new(
            theme
                .with_loader(theme_loader)
                .with_forced_default(self.config.themes.force_default),
        );

        // 9. Assemble final AppState
        let mut app_state = AppState {
            theme_service,
            core,
            repositories: repos,
            applications: apps,
            locale_registry: self.locale_registry.clone(),
            db_pool: Some(pool.clone()),
            maintenance_pool: Some(maintenance_pool),
            mount_router,
            share_mount_service: share_mount_service.clone(),
            bus,
            rt_ticket_store,
            active_ws_sessions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            auth_service: auth_services,
            opaque_service,
            opaque_repo,
            opaque_login_exchange,
            dpop_nonce_service: Arc::new(
                crate::infrastructure::services::dpop_nonce_service::DpopNonceService::new(),
            ),
            dpop_replay_cache: Arc::new(
                crate::infrastructure::services::dpop_replay_cache::DpopReplayCache::new(),
            ),
            nextcloud: nextcloud_services,
            admin_settings_service: None,
            storage_settings_service: None,
            plugin_management,
            trash_service,
            share_service,
            favorites_service,
            recent_service,
            places_service,
            people_service,
            storage_usage_service,
            grant_cleanup_service,
            app_password_cleanup_service,
            last_seen_tracker,
            calendar_service: None,
            calendar_use_case: None,
            caldav_sync_collection_service: None,
            addressbook_use_case: None,
            contact_use_case: None,
            carddav_sync_collection_service: None,
            music_service: None,
            wopi_token_service: None,
            wopi_lock_service: None,
            wopi_discovery_service: None,
            device_auth_service: None,
            app_password_service: None,
            path_resolver: None,
            shared_roots_repo: None,
            webdav_lock_store:
                crate::infrastructure::services::webdav_lock_service::create_webdav_lock_store(),
            webdav_dead_props:
                crate::infrastructure::services::webdav_dead_property_store::create_dead_property_store(pool.clone()),
            authorization: authorization.clone(),
            migration_readonly: migration_readonly.clone(),
            // Default-on; the seed from AdminSettingsService happens
            // further down once the service exists. Reading `true` in
            // the pre-seed window keeps the register endpoint behaving
            // the same as "no override set" — anything stricter would
            // block registration during the ~ms before the seed runs.
            registration_enabled,
            backend_write_gate: backend_write_gate.clone(),
            ops_banner_service: ops_banner_service.clone(),
            migration_progress: Arc::new(std::sync::RwLock::new(None)),
            rotation_progress: Arc::new(std::sync::RwLock::new(None)),
            drive_repo: drive_repo.clone(),
            drive_management_service: {
                let svc =
                    crate::application::services::drive_management_service::DriveManagementService::new(
                        drive_repo.clone(),
                        authorization.clone(),
                        subject_group_repo.clone(),
                        Arc::new(
                            crate::infrastructure::repositories::pg::UserPgRepository::new(
                                pool.clone(),
                            ),
                        ),
                    )
                    .with_default_shared_drive_quota(self.config.storage.default_quotas.shared_drive_bytes);
                Arc::new(svc.with_share_mounts(share_mount_service.clone()))
            },
            drive_policy_defaults_service: Arc::new(
                crate::application::services::drive_policy_defaults_service::DrivePolicyDefaultsService::new(
                    drive_repo.clone(),
                    authorization.clone(),
                ),
            ),
            subject_group_service: {
                let svc =
                    crate::application::services::subject_group_service::SubjectGroupService::new(
                        subject_group_repo.clone(),
                        pool.clone(),
                        Arc::new(
                            crate::infrastructure::repositories::pg::UserPgRepository::new(
                                pool.clone(),
                            ),
                        ),
                        authorization.clone(),
                        drive_repo.clone(),
                    );
                Some(Arc::new(svc.with_share_mounts(share_mount_service.clone())))
            },
            email_sender: None,                   // populated below
            mock_email_sender: None,              // populated below
            // Filled in below when a database path is configured.
            ip_geolocation: None,
            webhook_sink: None,                   // populated below
            email_alert_sink: None,               // populated below
            magic_link_invite_service: None,      // populated below
            recipient_notification_service: None, // populated below alongside magic_link_invite_service
            notification_service: None,           // populated below (Slice E)
            // Collab session pool — WS binary-frame path keys off
            // `Some(_)` to enable the Yjs routing. Wiring the concrete
            // service (with reader/writer bridges to FileManagementService)
            // is a C7 deliverable; for now the field exists so the WS
            // handler and any admin surfaces can compile against
            // `AppState.collab_session_service`.
            collab_session_service: None,
            // Per-caller limits, configurable since the hardcoded ceilings
            // had no escape hatch for deployments where several actors share
            // one identity — a CI suite running as a single `admin` shares
            // one bucket and trips a limit sized for one human. Defaults
            // match the literals these replaced, so an operator who sets
            // nothing sees no change. `OXICLOUD_RATE_LIMIT_USER_PROFILE_*` /
            // `OXICLOUD_RATE_LIMIT_DELTA_UPLOAD_*`.
            //
            // 50 000 tracked callers caps memory in both cases. The limiter
            // lives in an Arc, so every clone of AppState shares the counts.
            user_profile_rate_limiter: Arc::new(
                crate::interfaces::middleware::rate_limit::RateLimiter::new(
                    self.config.auth.rate_limit.user_profile_max_requests,
                    self.config.auth.rate_limit.user_profile_window_secs,
                    50_000,
                ),
            ),
            delta_upload_rate_limiter: Arc::new(
                crate::interfaces::middleware::rate_limit::RateLimiter::new(
                    self.config.auth.rate_limit.delta_upload_max_requests,
                    self.config.auth.rate_limit.delta_upload_window_secs,
                    50_000,
                ),
            ),
            // PR 12 — per-sharer email-invite ceiling: caller_id-keyed.
            // Defends against a compromised account spamming external
            // invites (each invite mints a new external user + email).
            // Limits come from MagicLinkConfig so tests / operators can
            // tune them via OXICLOUD_MAGIC_LINK_INVITE_PER_CALLER_PER_HOUR.
            email_invite_rate_limiter: Arc::new(
                crate::interfaces::middleware::rate_limit::RateLimiter::new(
                    self.config.magic_link.invite_per_caller_per_hour,
                    3_600,
                    50_000,
                ),
            ),
            // PR 12 — per-target-email send ceiling on
            // /api/auth/magic-link/send. Stops the endpoint from being
            // an email-bombing primitive against a known address.
            magic_link_send_per_email_rate_limiter: Arc::new(
                crate::interfaces::middleware::rate_limit::RateLimiter::new(
                    self.config.magic_link.send_per_email_per_hour,
                    3_600,
                    50_000,
                ),
            ),
            // PR 12 — per-IP backstop on /api/auth/magic-link/send.
            // Bounds the damage if an attacker spreads a low per-email
            // rate across many target addresses.
            magic_link_send_per_ip_rate_limiter: Arc::new(
                crate::interfaces::middleware::rate_limit::RateLimiter::new(
                    self.config.magic_link.send_per_ip_per_hour,
                    3_600,
                    50_000,
                ),
            ),
            // Populated below once every service has finished registering
            // with `core.job_registry`. Starting the engine before all
            // registrations land would race the first tick against
            // late-registered jobs.
            scheduler_engine: None,
        };
        if let Some(sgs) = app_state.subject_group_service.as_ref() {
            app_state.share_mount_service.set_group_service(sgs.clone());
        }
        let email_bundle = build_email_sender(&self.config.smtp);
        app_state.email_sender = email_bundle.sender;
        app_state.mock_email_sender = email_bundle.mock;

        // Outbound webhook, built once and shared by every consumer (today
        // the job notifier and the admin test endpoint).
        //
        // A set-but-unusable URL is fatal rather than a warning: an
        // operator who configured alerting and got a server running
        // without it would believe they are covered, and that belief is
        // the whole point of the feature.
        // IP geolocation. Fatal when configured-but-unusable, for the same
        // reason the webhook below is: an operator who set a path and got a
        // server with no countries cannot tell that from "the database has
        // no entry for this address", so the silence would be a lie. Absent
        // config is simply the feature being off.
        if let Some(path) = self.config.geoip_database_path.clone() {
            // NOT fatal when the file is absent, and that is a correction.
            // It used to panic, which deadlocked the deployment the feature
            // targets: a container cannot start without the database, and
            // `oxicloud geoip update` cannot run without the container —
            // `service "oxicloud" is not running`. `OXICLOUD_STARTUP_JOBS`
            // could not rescue it either, because this runs before any job.
            //
            // `open_or_defer` logs the absence loudly and the staleness
            // check picks the file up once something installs it, with no
            // restart. The "configured but silently useless" case the panic
            // guarded is covered by that warning plus the admin advisory.
            app_state.ip_geolocation = Some(Arc::new(
                crate::infrastructure::services::ip_geolocation_service::IpGeoLocationService::open_or_defer(
                    path.clone(),
                ),
            ));

            // The optional self-update job, registered whenever a path is
            // configured — INCLUDING when no database is there yet, since
            // that is precisely the case `OXICLOUD_JOBS_STARTUP=geoip_update`
            // exists to fix. Registering only on success was the other half
            // of the deadlock.
            //
            // `interval: None`, so it never fires until an operator adds
            // `geoip_update=<interval>` to `OXICLOUD_JOBS_SCHEDULED`: the
            // schedule is the opt-in, and doing nothing leaves an operator's
            // own `geoipupdate` unopposed.
            let _ = Arc::new(
                crate::infrastructure::services::geoip_update_service::GeoipUpdateJob::new(path),
            )
            .register(&app_state.core.job_registry)
            .await;
        }

        if let Some(url) = self.config.webhook.url.clone() {
            match crate::infrastructure::services::webhook_notification_sink::WebhookNotificationSink::new(
                url,
                self.config.webhook.format,
                self.config.webhook.target.clone(),
            ) {
                Ok(sink) => app_state.webhook_sink = Some(Arc::new(sink)),
                Err(e) => panic!("OXICLOUD_WEBHOOK_URL is set but unusable: {e}"),
            }
        }

        // Findings by mail. Fatal for the same reason the webhook is: a
        // recipient was configured, so somebody is relying on being told.
        // Mail alerting needs the SMTP transport, and asking for one
        // without the other is a misconfiguration we can name at boot
        // instead of at the first data-loss finding.
        if !self.config.jobs_notify.email_to.is_empty() {
            let Some(sender) = app_state.email_sender.clone() else {
                panic!(
                    "OXICLOUD_JOBS_NOTIFY_EMAIL_TO is set but SMTP is not \
                     configured — set OXICLOUD_SMTP_HOST, or unset the \
                     recipient list to disable mail alerting"
                );
            };
            match crate::infrastructure::services::email_notification_sink::EmailNotificationSink::new(
                sender,
                self.config.jobs_notify.email_to.clone(),
            ) {
                Ok(sink) => app_state.email_alert_sink = Some(Arc::new(sink)),
                Err(e) => panic!("OXICLOUD_JOBS_NOTIFY_EMAIL_TO is set but unusable: {e}"),
            }
        }

        // Magic-link invite orchestrator: only when SMTP wired AND the
        // user-lifecycle dispatcher exists (i.e. auth is enabled).
        if let (Some(email_sender), Some(lifecycle)) = (
            app_state.email_sender.clone(),
            user_lifecycle_handle.clone(),
        ) {
            let invite_user_storage = Arc::new(
                crate::infrastructure::repositories::pg::UserPgRepository::new(pool.clone()),
            );
            let invite_magic_link_repo: Arc<
                dyn crate::domain::repositories::magic_link_token_repository::MagicLinkTokenRepository,
            > = Arc::new(
                crate::infrastructure::repositories::pg::MagicLinkTokenPgRepository::new(
                    pool.clone(),
                ),
            );
            app_state.magic_link_invite_service = Some(Arc::new(
                crate::application::services::magic_link_invite_service::MagicLinkInviteService::new(
                    invite_user_storage.clone(),
                    invite_magic_link_repo,
                    email_sender.clone(),
                    lifecycle,
                    app_state.applications.i18n_service.clone(),
                    app_state.locale_registry.clone(),
                    self.config.magic_link.clone(),
                    self.config.base_url(),
                ),
            ));

            // Login-side coaching: when `AuthApplicationService::login`
            // refuses a password attempt on an OIDC-federated or
            // passwordless account, dispatch a side-channel coaching
            // email (OIDC) or a real one-click magic-link email
            // (passwordless) naming the correct method. Wired here
            // because the invite service was just constructed and
            // auth_service was already built in the earlier
            // auth-branch — the OnceLocks on
            // `AuthApplicationService` are the one-shot setters.
            //
            // Also share the magic-link-send per-email + per-IP
            // limiters so the login-recovery mint path cannot be used
            // to exceed the quotas the explicit `/api/auth/magic-link/
            // send` handler enforces — a hit on either endpoint burns
            // one unit of the other's budget.
            if let (Some(invite_svc), Some(auth_svc)) = (
                app_state.magic_link_invite_service.clone(),
                app_state.auth_service.as_ref(),
            ) {
                auth_svc
                    .auth_application_service
                    .set_login_coaching_dispatcher(invite_svc);
                auth_svc
                    .auth_application_service
                    .set_login_recovery_rate_limiters(
                        app_state.magic_link_send_per_email_rate_limiter.clone(),
                        app_state.magic_link_send_per_ip_rate_limiter.clone(),
                    );
            }

            // PR N1: wire the unified RecipientNotificationService.
            // Only constructed when MagicLinkInviteService is also
            // available — the magic-link path delegates to it.
            // SubjectGroupService is built earlier in this factory; the
            // notification service needs it for the Group subject arm.
            if let (Some(magic_link_svc), Some(subject_groups)) = (
                app_state.magic_link_invite_service.clone(),
                app_state.subject_group_service.clone(),
            ) {
                app_state.recipient_notification_service = Some(Arc::new(
                    crate::application::services::recipient_notification_service::RecipientNotificationService::new(
                        invite_user_storage,
                        magic_link_svc,
                        email_sender,
                        app_state.applications.i18n_service.clone(),
                        app_state.locale_registry.clone(),
                        subject_groups,
                        app_state.magic_link_send_per_email_rate_limiter.clone(),
                        self.config.magic_link.clone(),
                        self.config.base_url(),
                    ),
                ));
            }
        }

        if app_state.auth_service.is_some() {
            // Persistent in-app notifications (Slice E). Repo + bus are both
            // always available when auth is on, and nothing here sends mail —
            // so this is gated on `auth_service`, not on SMTP. It used to sit
            // inside the magic-link block above, which meant a deployment
            // without SMTP served no `/api/notifications` at all and the SPA's
            // bell polled a 404.
            let notif_repo: Arc<
                dyn crate::domain::repositories::notification_repository::NotificationRepository,
            > = Arc::new(
                crate::infrastructure::repositories::pg::NotificationPgRepository::new(
                    pool.clone(),
                ),
            );
            let notif_bus: Arc<dyn crate::application::ports::message_bus_ports::MessageBus> =
                app_state.bus.clone();
            let notification_service = Arc::new(
            crate::application::services::notification_application_service::NotificationApplicationService::new(
                notif_repo,
                notif_bus,
            ),
        );
            app_state.notification_service = Some(notification_service.clone());
            app_state
                .share_mount_service
                .set_notifications(notification_service.clone());

            // Retention sweep — daily; deletes read notifications
            // older than OXICLOUD_NOTIFICATIONS_RETENTION_DAYS. Same
            // self-registering pattern as `trash_cleanup`.
            let retention_days = app_state.core.config.features.notifications_retention_days;
            let _ = Arc::new(
            crate::infrastructure::services::notifications_cleanup_service::NotificationsCleanupService::new(
                notification_service,
                retention_days,
            ),
        )
        .register(&app_state.core.job_registry)
        .await;
        }

        // Ops banner expiry sweep. Removes banners whose
        // `expires_at` has passed; fires every 10 minutes. Lives
        // outside the notifications gate because banner expiry has
        // no dependency on the notification subsystem — it's an
        // admin-authored feature with its own storage.
        let _ = Arc::new(
            crate::infrastructure::services::ops_banner_expiry_service::OpsBannerExpiryService::new(
                app_state.ops_banner_service.clone(),
            ),
        )
        .register(&app_state.core.job_registry)
        .await;

        // Content-touch retention sweep (`docs/plan/recently-modified.md`
        // §1b). Deletes `storage.file_content_touches` rows older than
        // `OXICLOUD_FILE_TOUCHES_RETENTION_DAYS` (default 120, deliberately
        // wider than the 90-day maximum the query accepts).
        //
        // Registered OUTSIDE the `enable_recent_changes` gate, on purpose:
        // touches are written whether or not the view is exposed — operators
        // may want the record for auditability, and enabling the view later
        // then has history from day one — so gating the sweep would leave a
        // deployment that never enables the feature growing the table
        // forever. Runs on the maintenance pool so a sweep never competes
        // with user requests.
        // The local `maintenance_pool` has already moved into `AppState` by
        // this point, so take the handle back from there. Falling back to the
        // primary pool rather than skipping: a sweep that silently does not
        // run is how an unbounded table goes unnoticed, and sharing the user
        // pool once a day is the lesser cost.
        let touches_pool = app_state
            .maintenance_pool
            .clone()
            .unwrap_or_else(|| pool.clone());
        let _ = Arc::new(
            crate::infrastructure::services::file_touches_cleanup_service::FileTouchesCleanupService::new(
                touches_pool,
                app_state.core.config.features.file_touches_retention_days,
            ),
        )
        .register(&app_state.core.job_registry)
        .await;

        // 9a-collab. Collab-doc session pool (Yjs over the bus).
        // Feature-gated by `OXICLOUD_ENABLE_MARKDOWN_COLLAB` AND
        // `OXICLOUD_MESSAGEBUS_ENABLE` — collab bytes ride the bus WS
        // and would have no transport without it.
        //
        // Reader / writer are STUBS today — the concrete bridges to
        // FileManagementService land in C7 (see
        // `docs/plan/markdown-collab.md § Backend`). Stubs let the
        // sync-step-1/2 path (read-only on server state) work
        // end-to-end for smoke tests; UPDATE frames apply to the
        // in-memory `yrs::Doc` but flush-to-blob is a no-op until
        // the writer bridge lands. NOT for production use in this
        // state — that's why the flag defaults off.
        if app_state.core.config.features.enable_markdown_collab
            && app_state.core.config.features.enable_message_bus
        {
            let repo: Arc<dyn crate::application::ports::collab_ports::DocSessionRepository> =
                Arc::new(
                    crate::infrastructure::repositories::pg::CollabDocSessionPgRepository::new(
                        pool.clone(),
                    ),
                );
            let reader: Arc<dyn crate::application::ports::collab_ports::DocContentReader> =
                Arc::new(FileBlobDocContentReader {
                    file_read: app_state.repositories.file_read_repository.clone(),
                });
            let writer: Arc<dyn crate::application::ports::collab_ports::DocContentWriter> =
                Arc::new(FileBlobDocContentWriter {
                    dedup: app_state.core.blob_handler.clone(),
                    file_write: app_state.repositories.file_write_repository.clone(),
                    file_read: app_state.repositories.file_read_repository.clone(),
                    content_cache: app_state.core.file_content_cache.clone(),
                    lifecycle: app_state.core.file_lifecycle.clone(),
                });
            // Adapter clone: `PgAclEngine` implements the narrow
            // `CollabAuthzGate` trait in `pg_acl_engine.rs`. The
            // engine's decision cache is reused — one hit per keystroke
            // after warm-up — so no per-service cache is needed here.
            let authz: Arc<dyn crate::application::ports::collab_ports::CollabAuthzGate> =
                app_state.authorization.clone();
            // Debouncer knobs: production defaults 15 s idle / 60 s
            // max / 1 s tick. Override via env for the test suite
            // (S21 shrinks these to sub-second scales so api-test
            // doesn't spend a wall-minute per flush assertion). Not
            // fully first-class in AppConfig / KNOWN yet — the flag
            // set is intentionally minimal until the collab feature
            // graduates from dev-only; production operators don't
            // need these knobs today.
            let mut limits =
                crate::application::services::collab_session_service::CollabLimits::default();
            if let Ok(raw) = std::env::var("OXICLOUD_COLLAB_DEBOUNCE_IDLE_MS")
                && let Ok(ms) = raw.parse::<u64>()
            {
                limits.debounce_idle = std::time::Duration::from_millis(ms);
            }
            if let Ok(raw) = std::env::var("OXICLOUD_COLLAB_DEBOUNCE_MAX_MS")
                && let Ok(ms) = raw.parse::<u64>()
            {
                limits.debounce_max = std::time::Duration::from_millis(ms);
            }
            if let Ok(raw) = std::env::var("OXICLOUD_COLLAB_DEBOUNCE_TICK_MS")
                && let Ok(ms) = raw.parse::<u64>()
            {
                limits.debounce_tick = std::time::Duration::from_millis(ms);
            }
            // Doc-size cap for the CRDT — refuses UPDATE frames that
            // would push the actor's running encoded-doc-bytes total
            // over this. Default 10 MB in `CollabLimits`; override
            // for extreme workflows (long-form technical docs) or
            // shrink to test the enforcement path with cheap
            // fixtures.
            if let Ok(raw) = std::env::var("OXICLOUD_COLLAB_MAX_DOC_BYTES")
                && let Ok(bytes) = raw.parse::<usize>()
            {
                limits.max_doc_bytes = bytes;
            }
            let collab = Arc::new(
                crate::application::services::collab_session_service::CollabSessionService::new(
                    repo, reader, writer, authz, limits,
                ),
            );
            app_state.collab_session_service = Some(collab.clone());
            // Cross-service hookup: FileManagementService's delete path
            // fires eviction into the collab service so attached editors
            // see `rt.revoked { reason: "resource_deleted" }` before the
            // storage row goes away. The collab service is built AFTER
            // FileManagementService — the late-bound OnceLock closes
            // that ordering gap without reshuffling the DI graph.
            app_state
                .applications
                .file_management_service
                .set_collab_session_service(collab.clone());
            // Register the external-write eviction hook — an
            // out-of-band write (WebDAV PUT, WOPI PutFile, REST
            // upload replace, chunked-upload finalize) fires
            // `on_file_updated` with `WriteSource::External`; the
            // hook translates that into
            // `evict_sessions_for_file(file_id, "external_write")`.
            // `WriteSource::CollabFlush` short-circuits inside the
            // hook so the flusher's own writes don't tear down the
            // very session that just wrote.
            app_state.core.file_lifecycle.set_collab_evict_hook(Arc::new(
                crate::application::adapters::collab_evict_lifecycle_hook::CollabEvictLifecycleHook::new(
                    collab.clone(),
                ),
            ));
            tracing::info!(
                target: "audit",
                event = "collab.service_enabled",
                debounce_idle_ms = limits.debounce_idle.as_millis() as u64,
                debounce_max_ms = limits.debounce_max.as_millis() as u64,
                "🧵 markdown-collab session service wired (reader: blob-seed, writer: dedup-swap)"
            );

            // Idle-GC job — periodically reaps stale collab.doc_sessions
            // rows. Same env-override pattern as the debouncer:
            // production defaults 30 min TTL / 5 min scan interval;
            // test suite shrinks these so S23 doesn't spend 30 wall-min.
            // TTL resolution: seconds env wins over minutes when both
            // are set (seconds is the test-suite escape hatch; minutes
            // is the prod granularity). Default 30 minutes.
            let default_idle_ttl = std::env::var("OXICLOUD_COLLAB_IDLE_TTL_SECONDS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .map(std::time::Duration::from_secs)
                .or_else(|| {
                    std::env::var("OXICLOUD_COLLAB_IDLE_TTL_MINUTES")
                        .ok()
                        .and_then(|s| s.parse::<u64>().ok())
                        .map(|m| std::time::Duration::from_secs(m.saturating_mul(60)))
                })
                .unwrap_or_else(|| std::time::Duration::from_secs(30 * 60));

            // The TTL must exceed the debounce window, and this is FATAL
            // rather than a warning because the two values contradict each
            // other rather than merely being badly tuned.
            //
            // Idle is measured from `collab.doc_sessions.last_activity_at`,
            // which every debounced flush bumps to `NOW()`. So a TTL at or
            // below the debounce window asks the GC to reap sessions sooner
            // than they are persisted: a row becomes eligible at the very
            // moment something writes to it, and whether the sweep catches
            // it depends on which landed first. The visible symptom is a GC
            // that works intermittently — the hardest kind of bug to chase,
            // which is exactly why this refuses to start instead of warning.
            //
            // Same posture as the `markdown_collab` + `message_bus`
            // cross-check in `config.rs`: a self-contradictory collab
            // configuration stops the boot.
            //
            // The production defaults sit 120× apart (15 s debounce vs
            // 30 min TTL), so only a shrunken TTL can trip this — typically
            // a test suite's, and `tests/common/server.env` is held to the
            // same rule.
            if default_idle_ttl <= limits.debounce_idle {
                panic!(
                    "FATAL: OXICLOUD_COLLAB_IDLE_TTL ({} ms) must be GREATER than \
                     OXICLOUD_COLLAB_DEBOUNCE_IDLE_MS ({} ms). Every debounced flush \
                     bumps the session's last_activity_at, so this configuration reaps \
                     idle sessions sooner than it persists them and the idle-GC sweep \
                     becomes a race. Raise OXICLOUD_COLLAB_IDLE_TTL_MINUTES / \
                     _SECONDS, or lower OXICLOUD_COLLAB_DEBOUNCE_IDLE_MS. Refusing to \
                     start.",
                    default_idle_ttl.as_millis(),
                    limits.debounce_idle.as_millis(),
                );
            }

            let default_batch_limit = std::env::var("OXICLOUD_COLLAB_IDLE_BATCH_LIMIT")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(200);
            let scan_interval = std::env::var("OXICLOUD_COLLAB_IDLE_SCAN_INTERVAL_SECS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .map(std::time::Duration::from_secs)
                .unwrap_or_else(|| std::time::Duration::from_secs(5 * 60));
            Arc::new(
                crate::infrastructure::services::collab_idle_gc_service::CollabIdleGcService::new(
                    collab,
                    default_idle_ttl,
                    default_batch_limit,
                    scan_interval,
                ),
            )
            .register(&app_state.core.job_registry)
            .await;
        }

        // 9b. Wire admin settings service when auth is available
        if let Some(auth_svc) = &app_state.auth_service {
            let settings_repo = Arc::new(
                crate::infrastructure::repositories::pg::SettingsPgRepository::new(pool.clone()),
            );
            let server_base_url = self.config.base_url();

            // Load OIDC config from env vars (the snapshot from startup)
            let env_oidc = crate::common::config::OidcConfig::from_env();

            let admin_svc = Arc::new(AdminSettingsService::new(
                settings_repo.clone(),
                env_oidc,
                auth_svc.auth_application_service.clone(),
                server_base_url,
            ));

            // Hot-reload OIDC from DB settings if configured
            match admin_svc.load_effective_oidc_config().await {
                Ok(eff)
                    if eff.enabled
                        && !eff.issuer_url.is_empty()
                        && !eff.client_id.is_empty()
                        && !eff.client_secret.is_empty() =>
                {
                    // #117: refuse to start on an unparseable redirect list. A
                    // bad entry would otherwise fall back to the primary at
                    // request time and hide the misconfiguration — fail loud.
                    if let Err(msg) = eff.redirects() {
                        return Err(DomainError::new(
                            ErrorKind::InternalError,
                            "OIDC",
                            format!("Invalid OXICLOUD_OIDC_REDIRECT_URI: {msg}"),
                        ));
                    }
                    let oidc_svc = Arc::new(
                        crate::infrastructure::services::oidc_service::OidcService::new(
                            eff.clone(),
                        ),
                    );
                    auth_svc.auth_application_service.reload_oidc(oidc_svc, eff);
                    tracing::info!("OIDC config loaded from admin settings (database)");
                }
                Ok(_) => {
                    tracing::info!(
                        "No active OIDC config in admin settings — using env vars or defaults"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to load OIDC settings from database (table may not exist yet): {}",
                        e
                    );
                }
            }

            app_state.admin_settings_service = Some(admin_svc.clone());

            // Seed the public-registration atomic from the service's
            // effective value (env `OXICLOUD_DISABLE_REGISTRATION`
            // > DB setting > default-true). Admin-UI toggles flip the
            // atomic directly in `set_registration_setting`; this is
            // the one-shot boot seed so `/api/config` reflects the
            // right value from the first request.
            app_state.registration_enabled.store(
                admin_svc.get_registration_enabled().await,
                std::sync::atomic::Ordering::Relaxed,
            );

            // 9b-1b. Wire storage settings service (reuses same settings_repo).
            // Multi-entry view fields (entries + active_entry_name +
            // migration_readonly) are populated from the same sources
            // the migration handler and AuthZ engine read from — one
            // snapshot at DI, shared atomic for the readonly flag so
            // changes are visible without a DB round-trip.
            let storage_settings_svc = Arc::new(StorageSettingsService::new(
                settings_repo.clone(),
                self.config.storage.clone(),
                app_state.core.blob_handler.clone(),
                app_state.core.config.storage_entries.clone(),
                app_state.core.active_backend_name.clone(),
                app_state.migration_readonly.clone(),
                app_state.backend_write_gate.clone(),
            ));
            app_state.storage_settings_service = Some(storage_settings_svc.clone());
            tracing::info!("Storage settings service initialized");

            // 9b-1c. Register the storage-backend migration tenant on
            // the recoverable-run engine. Target is resolved by NAME
            // from `params.target_name` on each run — plumbed from
            // the trigger endpoint. Constructor takes the ambient
            // entries snapshot + active-name + storage_path fallback
            // so no DB read is needed per run for target lookup.
            let job_store_provider_dyn: Arc<
                dyn crate::infrastructure::scheduler::JobStoreProvider,
            > = app_state.core.job_store_provider.clone();
            let _ = Arc::new(
                crate::infrastructure::services::backend_migration_service::BackendMigrationService::new(
                    app_state
                        .maintenance_pool
                        .clone()
                        .expect("maintenance_pool set above"),
                    app_state.core.blob_backend.clone(),
                    app_state.core.active_backend_name.clone(),
                    app_state.core.config.storage_entries.clone(),
                    self.storage_path.clone(),
                    app_state.migration_readonly.clone(),
                    app_state.backend_write_gate.clone(),
                    app_state.core.blob_backend_hot_swap.clone(),
                    app_state.migration_progress.clone(),
                ),
            )
            .register_recoverable_job(&app_state.core.job_registry, &job_store_provider_dyn)
            .await;

            // K3: `backend_rotate` recoverable-job tenant. Same
            // pattern as `backend_migration` but without the
            // cutover/readonly plumbing — rotation writes in place on
            // whichever entry the trigger endpoint names. Target name
            // comes from `params.target_name` per run.
            let _ = Arc::new(
                crate::infrastructure::services::backend_rotate_service::BackendRotateService::new(
                    app_state
                        .maintenance_pool
                        .clone()
                        .expect("maintenance_pool set above"),
                    app_state.core.config.storage_entries.clone(),
                    self.storage_path.clone(),
                    app_state.rotation_progress.clone(),
                ),
            )
            .register_recoverable_job(&app_state.core.job_registry, &job_store_provider_dyn)
            .await;

            // 9b-2. Log whether system needs first-time admin setup
            let initialized = app_state.is_system_initialized().await.unwrap_or_else(|e| {
                tracing::error!("setup status probe failed: {e}");
                // Fail closed: a read error is not proof that no admin exists.
                true
            });
            let password_allowed = app_state
                .auth_service
                .as_ref()
                .is_some_and(|a| a.auth_application_service.is_password_login_allowed());
            if !initialized && !password_allowed {
                tracing::warn!(
                    "SYSTEM NOT INITIALIZED — password login is off, so /api/setup is closed. \
                     Bootstrap the first admin by signing in via OIDC with a group listed in \
                     OXICLOUD_OIDC_ADMIN_GROUPS, or run `oxicloud user promote-to-owner` \
                     for an existing user."
                );
            } else if !initialized {
                tracing::warn!("╔══════════════════════════════════════════════════════════╗");
                tracing::warn!("║  SYSTEM NOT INITIALIZED — first admin setup required     ║");
                tracing::warn!("║                                                          ║");
                tracing::warn!("║  Open the web UI to create the first admin account.      ║");
                tracing::warn!("║  The setup page is available until an admin is created.  ║");
                tracing::warn!("╚══════════════════════════════════════════════════════════╝");
            } else {
                tracing::info!("System already initialized — setup endpoint disabled");
            }

            // 9c. Wire Device Authorization Grant (RFC 8628) service
            {
                let device_code_repo = Arc::new(DeviceCodePgRepository::new(pool.clone()));
                let user_repo: Arc<UserPgRepository> = Arc::new(
                    crate::infrastructure::repositories::UserPgRepository::new(pool.clone()),
                );
                let session_repo: Arc<SessionPgRepository> = Arc::new(
                    crate::infrastructure::repositories::SessionPgRepository::new(pool.clone()),
                );
                let base_url = self.config.base_url();

                let device_auth_svc = Arc::new(DeviceAuthService::new(
                    device_code_repo.clone(),
                    auth_svc.token_service.clone(),
                    user_repo,
                    session_repo,
                    base_url,
                    // Approving a device code mints a session, so this
                    // door owes the same account checks as the password
                    // and OPAQUE ones.
                    self.config.auth.require_verified_email,
                    // Revoking a device revokes its session, and that is
                    // only immediate if the cached flags are dropped —
                    // otherwise the device keeps working until the TTL
                    // rolls. The narrow port, not the whole auth
                    // service: this one revokes, it does not mint.
                    auth_svc.auth_application_service.clone(),
                ));
                app_state.device_auth_service = Some(device_auth_svc);
                tracing::info!("Device Authorization Grant (RFC 8628) service initialized");

                // Expired device-code cleanup — periodic janitor so the
                // `auth.device_codes` table doesn't accumulate pending
                // rows from abandoned `/authorize` ceremonies. Read paths
                // already filter by `expires_at > NOW()` so this is a
                // bloat guard, not a correctness fix; registering as a
                // JobHandler (not a detached task) gives the operator a
                // run history and an admin trigger. See
                // `uploads_cleanup_service` for the same shape.
                let _ = Arc::new(
                    crate::infrastructure::services::device_codes_cleanup_service::DeviceCodesCleanup::new(
                        device_code_repo,
                    ),
                )
                .register(&app_state.core.job_registry)
                .await;
            }

            // 9d. Wire App Password service (reuse shared instance)
            app_state.app_password_service = shared_app_pw_svc.clone();
        }

        // 9e. Wire PathResolver for single-query WebDAV path resolution
        {
            app_state.path_resolver = Some(Arc::new(
                PathResolverService::new(pool.clone())
                    .with_links(app_state.share_mount_service.clone()),
            ));
            tracing::info!("PathResolver service initialized");
            app_state.shared_roots_repo = Some(Arc::new(
                crate::infrastructure::repositories::pg::ShareMountPgRepository::new(pool.clone()),
            ));
        }

        // 10. Wire CalDAV/CardDAV services. Note: the `*_for_hook`
        //     adapters constructed inside the enable-auth block above
        //     are out of scope here (that block ends before AppState
        //     assembly). Re-constructing local adapters over the same
        //     `pool` is cheap — the pool itself is shared via Arc, and
        //     adapters are stateless delegators. Both instances end up
        //     talking to the same rows.
        {
            // CalDAV
            let calendar_repo: Arc<CalendarPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::CalendarPgRepository::new(pool.clone()),
            );
            let event_repo: Arc<CalendarEventPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::CalendarEventPgRepository::new(
                    pool.clone(),
                ),
            );
            let todo_repo: Arc<CalendarTodoPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::CalendarTodoPgRepository::new(
                    pool.clone(),
                ),
            );
            let calendar_storage = Arc::new(
                crate::infrastructure::adapters::calendar_storage_adapter::CalendarStorageAdapter::new(
                    calendar_repo,
                    event_repo,
                    todo_repo,
                )
            );
            let calendar_sync_change_repo = Arc::new(
                crate::infrastructure::repositories::pg::CalendarSyncChangePgRepository::new(
                    pool.clone(),
                ),
            );
            let calendar_service = Arc::new(
                crate::application::services::calendar_service::CalendarService::new(
                    calendar_storage.clone(),
                    authorization.clone(),
                ),
            );
            app_state.calendar_use_case = Some(calendar_service as Arc<CalendarService>);

            // RFC 6578 sync-collection — dedicated service (mirrors
            // CarddavSyncCollectionService below), fixing the previous
            // inconsistency of CalendarService owning this inline.
            app_state.caldav_sync_collection_service = Some(Arc::new(
                crate::application::services::caldav_sync_collection_service::CaldavSyncCollectionService::new(
                    calendar_sync_change_repo,
                    calendar_storage,
                    authorization.clone(),
                ),
            ));

            // CardDAV
            let address_book_repo: Arc<AddressBookPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::AddressBookPgRepository::new(pool.clone()),
            );
            let contact_repo: Arc<ContactPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::ContactPgRepository::new(pool.clone()),
            );
            let group_repo: Arc<ContactGroupPgRepository> = Arc::new(
                crate::infrastructure::repositories::pg::ContactGroupPgRepository::new(
                    pool.clone(),
                ),
            );
            let contact_storage = Arc::new(
                crate::infrastructure::adapters::contact_storage_adapter::ContactStorageAdapter::new(
                    address_book_repo,
                    contact_repo.clone(),
                    group_repo,
                ),
            );
            let contact_service =
                Arc::new(ContactService::new(contact_storage, authorization.clone()));
            app_state.addressbook_use_case = Some(contact_service.clone());
            app_state.contact_use_case = Some(contact_service);

            // RFC 6578 sync-collection — dedicated service (mirrors
            // WebdavSyncCollectionService), holding its own change-log repo
            // plus the raw contact repo for resolving Created/Updated rows.
            let contact_sync_change_repo = Arc::new(
                crate::infrastructure::repositories::pg::ContactSyncChangePgRepository::new(
                    pool.clone(),
                ),
            );
            app_state.carddav_sync_collection_service = Some(Arc::new(
                crate::application::services::carddav_sync_collection_service::CarddavSyncCollectionService::new(
                    contact_sync_change_repo,
                    contact_repo.clone(),
                    authorization.clone(),
                ),
            ));

            tracing::info!("CalDAV and CardDAV services initialized with PostgreSQL repositories");
        }

        // Music service
        {
            let playlist_repo: Arc<PlaylistPgRepository> =
                Arc::new(PlaylistPgRepository::new(pool.clone()));
            let item_repo: Arc<PlaylistItemPgRepository> =
                Arc::new(PlaylistItemPgRepository::new(pool.clone()));
            let audio_metadata_repo: Arc<AudioMetadataPgRepository> =
                Arc::new(AudioMetadataPgRepository::new(pool.clone()));
            let music_storage = Arc::new(
                crate::infrastructure::adapters::music_storage_adapter::MusicStorageAdapter::new(
                    playlist_repo,
                    item_repo,
                    audio_metadata_repo,
                ),
            );
            let music_svc = Arc::new(MusicService::new(music_storage, authorization.clone()));
            app_state.music_service = Some(music_svc);
            tracing::info!("Music service initialized");
        }

        // 11. Wire WOPI services if enabled
        if self.config.wopi.enabled {
            let discovery_url = &self.config.wopi.discovery_url;
            if discovery_url.is_empty() {
                tracing::error!(
                    "WOPI is enabled but WOPI_DISCOVERY_URL is empty — WOPI services will NOT be available"
                );
            } else {
                let wopi_secret = if self.config.wopi.secret.is_empty() {
                    self.config.auth.jwt_secret.clone()
                } else {
                    self.config.wopi.secret.clone()
                };

                let wopi_token_service = Arc::new(WopiTokenService::new(
                    wopi_secret,
                    self.config.wopi.token_ttl_secs,
                ));

                let wopi_lock_service =
                    Arc::new(WopiLockService::new(self.config.wopi.lock_ttl_secs));
                wopi_lock_service.start_cleanup_task();

                let wopi_discovery_service = Arc::new(WopiDiscoveryService::new(
                    discovery_url.clone(),
                    86400, // 24 hour cache TTL
                ));

                app_state.wopi_token_service = Some(wopi_token_service);
                app_state.wopi_lock_service = Some(wopi_lock_service);
                app_state.wopi_discovery_service = Some(wopi_discovery_service);

                tracing::info!("WOPI services initialized (discovery: {})", discovery_url);
            }
        }

        // Recoverable-run engine crash recovery. Any row still marked
        // Running or CancelRequested when the previous process died gets
        // flipped to Paused with `error_message = 'server restart mid-run'`.
        // We do NOT auto-resume — operators explicitly re-trigger via
        // `POST /api/admin/jobs/{name}/trigger`, which resumes from the
        // persisted cursor. Runs BEFORE the scheduler starts so a
        // periodic-triggered recoverable job's first tick sees a clean
        // slate. See `docs/plan/job-registry.md` Part 2.
        use crate::infrastructure::scheduler::JobStoreProvider as _;
        match app_state
            .core
            .job_store_provider
            .boot_recovery_sweep()
            .await
        {
            Ok(0) => tracing::debug!(
                target: "oxicloud::scheduler",
                event = "recoverable.boot_recovery",
                flipped = 0,
                "no orphaned recoverable runs found at boot"
            ),
            Ok(n) => tracing::warn!(
                target: "oxicloud::scheduler",
                event = "recoverable.boot_recovery",
                flipped = n,
                "flipped {n} orphaned recoverable run(s) Running/CancelRequested → Paused (previous process died mid-run)"
            ),
            Err(e) => tracing::error!(
                target: "oxicloud::scheduler",
                event = "recoverable.boot_recovery.failed",
                error = %e,
                "boot recovery sweep failed — orphaned runs may remain in Running state"
            ),
        }

        // Migration-readonly boot-clear rule. See
        // `docs/plan/storage-multi-entry.md` §"Read-only mode".
        //
        // If the flag was set true at boot AND the gate's typed
        // holder is a `Migration` variant (or absent — legacy
        // bool-only pre-upgrade state) AND no backend_migration
        // run is currently non-terminal AND active_backend_name
        // matches the entry the app actually booted onto — that means
        // the cutover completed on a prior boot (the run reached
        // Completed, the pointer flipped, the operator restarted).
        // Safe to clear now: no in-flight migration means no one
        // still needs writes-off, and matching active_backend_name
        // means we're already on the target the run was pointing at.
        //
        // Non-Migration holders (External / Backup / Rotation)
        // are NEVER auto-cleared. An operator who engaged an
        // External lock must release it explicitly — the whole
        // point of that lock is to survive a restart in the middle
        // of an external backup window. Clearing it here would
        // silently resume writes mid-restic-run.
        //
        // If ANY of those conditions fails (flag was false at boot;
        // non-Migration holder; there's still a Paused/Running/
        // CancelRequested run in the way; active doesn't match
        // booted — mismatch means someone manually edited the
        // pointer while readonly was on) we leave the flag alone.
        // Operator has to decide.
        let holder_is_migration_or_absent = matches!(
            app_state.backend_write_gate.held_by(),
            None | Some(
                crate::application::services::backend_write_gate::BackendWriteLockReason::Migration { .. }
            )
        );
        if app_state
            .migration_readonly
            .load(std::sync::atomic::Ordering::Relaxed)
            && holder_is_migration_or_absent
        {
            use crate::infrastructure::services::backend_migration_service::BACKEND_MIGRATION_JOB_NAME;
            let has_in_flight = match app_state
                .core
                .job_store_provider
                .list_runs(BACKEND_MIGRATION_JOB_NAME, 5)
                .await
            {
                Ok(runs) => runs.iter().any(|r| {
                    matches!(
                        r.status,
                        crate::infrastructure::scheduler::RunStatus::Running
                            | crate::infrastructure::scheduler::RunStatus::Paused
                            | crate::infrastructure::scheduler::RunStatus::CancelRequested
                    )
                }),
                Err(e) => {
                    tracing::warn!(
                        target: "oxicloud::scheduler",
                        event = "storage.migration_readonly.clear_check_failed",
                        error = %e,
                        "failed to list backend_migration runs during readonly-clear check; \
                         leaving migration_readonly flag as-is"
                    );
                    // Play it safe: assume in-flight to avoid clearing prematurely.
                    true
                }
            };

            // Look up the DB pointer to compare against the booted
            // active_backend_name. Absence (Unset) is treated as "no
            // mismatch to complain about" — the boot fallback already
            // picked the first entry.
            let booted_active = app_state
                .core
                .active_backend_name
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let db_active_matches = {
                use crate::infrastructure::services::entry_backend::{
                    ActiveEntry, resolve_active_entry,
                };
                match resolve_active_entry(&pool, &app_state.core.config.storage_entries).await {
                    Ok(ActiveEntry::Explicit(e)) => e.name == booted_active,
                    Ok(ActiveEntry::Unset) => true,
                    Err(_) => false,
                }
            };

            if !has_in_flight && db_active_matches {
                use crate::infrastructure::services::entry_backend::{
                    persist_backend_write_lock_holder, persist_migration_readonly,
                };
                match persist_migration_readonly(&pool, false).await {
                    Ok(()) => {
                        // Also clear the typed holder row so atomic +
                        // reason + DB don't drift apart. A persist
                        // failure on this one is non-fatal (next boot
                        // sees `legacy_migration_readonly=false` +
                        // stale typed holder, and the holder's
                        // Migration-ness still passes this gate), but
                        // we log it so operators have a trail.
                        if let Err(e) = persist_backend_write_lock_holder(&pool, None).await {
                            tracing::warn!(
                                target: "oxicloud::scheduler",
                                event = "storage.backend_write_lock.holder_clear_failed",
                                error = %e,
                                "cleared migration_readonly bool but typed holder NULL persist \
                                 failed — stale holder row stays until next successful release"
                            );
                        }
                        // Flip the gate's state in one place; the atomic
                        // is the gate's own fast_path handle, so this
                        // writes BOTH the fast-path atomic and the
                        // reason slot atomically.
                        app_state.backend_write_gate.release();
                        tracing::info!(
                            target: "audit",
                            event = "storage.migration_readonly.cleared_at_boot",
                            active = %booted_active,
                            "🧊 migration_readonly cleared at boot: no in-flight migration + \
                             active_backend_name matches booted entry (cutover complete on prior boot)"
                        );
                    }
                    Err(e) => tracing::warn!(
                        target: "oxicloud::scheduler",
                        event = "storage.migration_readonly.clear_persist_failed",
                        error = %e,
                        "cleared migration_readonly in memory would have been safe, but the DB \
                         write failed — leaving the DB row alone; will re-check next boot"
                    ),
                }
            } else {
                tracing::info!(
                    target: "oxicloud::scheduler",
                    event = "storage.migration_readonly.retained_at_boot",
                    has_in_flight = has_in_flight,
                    db_active_matches = db_active_matches,
                    "migration_readonly retained at boot (in-flight run and/or active-name \
                     mismatch prevents auto-clear)"
                );
            }
        }

        // Start the periodic-job scheduler AFTER every native service has
        // finished registering its jobs on `core.job_registry`. Starting
        // it earlier would race the first tick against late registrations.
        // See `docs/plan/job-registry.md` Part 1.
        let registered = app_state.core.job_registry.len().await;
        let engine = SchedulerEngine::start(app_state.core.job_registry.clone());
        app_state.scheduler_engine = Some(Arc::new(engine));
        tracing::info!(
            target: "oxicloud::scheduler",
            event = "scheduler.ready",
            registered = registered,
            "periodic scheduler ready ({} job(s) registered)",
            registered
        );

        // `OXICLOUD_JOBS_STARTUP` — dispatch each named job once, now.
        //
        // Exists for the migration jobs. Their scheduled ticks import but
        // never delete (`repair` defaults false, per no-silent-auto-repair),
        // so a deployment whose operator never opens the admin panel keeps
        // importing sidecars it already imported and never drains the
        // directory. Naming the job in configuration IS the deliberate
        // consent that rule asks for; it is simply given once, at boot,
        // rather than per run.
        //
        // Validated here, dispatched in the background:
        //
        // * Unknown names **panic**. The registry is fully populated at this
        //   point, so a name that does not resolve is a typo or a rename, and
        //   the failure mode of ignoring it is a migration that silently
        //   never runs. Fail at boot, where the operator is watching.
        // * Dispatch is `tokio::spawn` — readiness must never wait on a job
        //   that walks a filesystem for hours.
        // * Sequential within the task, not concurrent: these jobs contend
        //   for the same directory and DB, and the exclusivity gate would
        //   turn overlap into a skipped run rather than a queued one.
        // * Safe on every boot, including a crash loop: each is idempotent
        //   and resumable, and once drained a run is a `read_dir` that
        //   returns nothing.
        //
        // **Killed mid-run, this resumes from the cursor.** The boot
        // recovery sweep runs earlier in this function and flips every row
        // the dead process abandoned in `Running` to `Paused`, keeping its
        // cursor. `run_or_resume` then picks Resume over a fresh start, so
        // a job interrupted by a restart continues where it stopped rather
        // than rescanning from the beginning — and a long migration
        // completes across however many restarts it takes.
        //
        // That is a deliberate exception to `boot_recovery_sweep`'s "we do
        // not auto-resume; operators trigger the resume explicitly". The
        // rule exists so a restart never silently resumes work nobody
        // asked for. Here somebody did ask, in configuration, and the whole
        // point of the option is not having to ask again. The exception is
        // scoped to the named jobs; every other paused run still waits for
        // an operator.
        //
        // The resumed run keeps the flags it started with — `repair` and
        // `deep` are persisted to the run's `params` on the fresh open and
        // read back on resume — so editing the config mid-migration does
        // not retroactively change a run already in flight.
        // Out-of-band alerting for recoverable runs. Installed on the
        // registry rather than passed to each registration: the adapters
        // hold a shared handle and read it at run time, so this is
        // order-independent with respect to the registrations above.
        {
            // The same `Arc`s the test endpoints use — one configured
            // transport per channel, not two that could disagree about
            // whether it works.
            //
            // Both, when both are configured: a push channel to be told
            // now and mail for the record is the pairing operators
            // actually ask for, and nothing here needs a routing setting
            // to express it — the channel set *is* what is configured.
            let sinks: Vec<
                Arc<dyn crate::application::ports::notification_sink_ports::NotificationSink>,
            > = app_state
                .webhook_sink
                .iter()
                .chain(app_state.email_alert_sink.iter())
                .cloned()
                .collect();
            if !sinks.is_empty() {
                let names: Vec<&str> = sinks.iter().map(|s| s.name()).collect();
                tracing::info!(
                    target: "oxicloud::scheduler",
                    event = "notify.configured",
                    sinks = ?names,
                    min_severity = ?self.config.jobs_notify.min_severity,
                    "job finding alerts enabled via {:?}",
                    names,
                );
                app_state.core.job_registry.set_finding_notifier(Arc::new(
                    crate::infrastructure::scheduler::FindingNotifier::new(
                        sinks,
                        self.config.jobs_notify.min_severity,
                    ),
                ));
            }
        }

        // Apply `OXICLOUD_JOBS_SCHEDULED` over what the registration sites
        // hardcoded. Here, rather than threaded into all 17 of them,
        // because this is the first point at which every job is
        // registered and the declarations are reachable — the same reason
        // the startup-job validation below lives here.
        //
        // Runs before the supervisor starts, so no tick can observe a
        // half-applied schedule.
        for scheduled in &self.config.scheduled_jobs {
            // Unknown name is fatal, matching OXICLOUD_JOBS_STARTUP. A
            // typo'd job that silently never runs is exactly the state
            // this configuration exists to escape, and it would look
            // identical to a correctly disabled one.
            let Some(declared) = app_state
                .core
                .job_registry
                .parameters_of(&scheduled.name)
                .await
            else {
                panic!(
                    "OXICLOUD_JOBS_SCHEDULED names `{}`, which is not a registered job. \
                     Check the spelling against GET /api/admin/jobs.",
                    scheduled.name
                );
            };
            // Typing happens here for the same reason as the startup
            // list: config parsing kept the pairs untyped because the
            // declaration did not exist yet. A `?deap=true` that parsed
            // as nothing would schedule a shallow scan forever while the
            // operator believed they had asked for a deep one.
            let args = crate::infrastructure::scheduler::JobRunArgs::from_declared(
                declared,
                scheduled
                    .raw_params
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            )
            .unwrap_or_else(|e| {
                panic!("OXICLOUD_JOBS_SCHEDULED entry `{}`: {e}", scheduled.name);
            });
            app_state
                .core
                .job_registry
                .set_schedule(&scheduled.name, scheduled.interval, args)
                .await;
            let cadence = match scheduled.interval {
                Some(d) => format!("every {} s", d.as_secs()),
                None => "on-demand".to_string(),
            };
            tracing::info!(
                target: "oxicloud::scheduler",
                event = "job.schedule_overridden",
                job = %scheduled.name,
                cadence = %cadence,
                "job {} scheduled {} by configuration",
                scheduled.name,
                cadence,
            );
        }

        if !self.config.startup_jobs.is_empty() {
            let mut planned = Vec::with_capacity(self.config.startup_jobs.len());
            for job in &self.config.startup_jobs {
                let Some(declared) = app_state.core.job_registry.parameters_of(&job.name).await
                else {
                    panic!(
                        "OXICLOUD_JOBS_STARTUP names `{}`, which is not a registered job. \
                         Check the spelling against GET /api/admin/jobs.",
                        job.name
                    );
                };
                // Same fail-fast rule as the unknown-name panic above, and
                // for the same reason: a typo'd `?repare=true` would leave
                // a migration importing forever in discovery mode while the
                // operator believed the tier was draining. The declaration
                // is only reachable here, after the registry is built —
                // config parsing kept the pairs untyped.
                let args = crate::infrastructure::scheduler::JobRunArgs::from_declared(
                    declared,
                    job.raw_params.iter().map(|(k, v)| (k.as_str(), v.as_str())),
                )
                .unwrap_or_else(|e| {
                    panic!("OXICLOUD_JOBS_STARTUP entry `{}`: {e}", job.name);
                });
                planned.push((job.name.clone(), args));
            }

            let registry = app_state.core.job_registry.clone();
            tokio::spawn(async move {
                for (job_name, args) in planned {
                    // Audited, not merely logged: a startup job may delete
                    // files, and "who asked for this" must be answerable
                    // afterwards. The answer is the configuration, which is
                    // exactly what this line records.
                    //
                    // Rendered from the parsed args rather than naming each
                    // parameter, so a job growing one cannot end up
                    // dispatched with something the audit trail omits.
                    let params_desc = args
                        .iter()
                        .filter_map(|(k, v)| v.to_param_string().map(|s| format!("{k}={s}")))
                        .collect::<Vec<_>>()
                        .join(", ");
                    tracing::info!(
                        target: "audit",
                        event = "job.startup_trigger",
                        job = %job_name,
                        params = %params_desc,
                        "👮🏻‍♂️ dispatching `{job_name}` from OXICLOUD_JOBS_STARTUP ({params_desc})",
                    );
                    match registry.trigger(&job_name, &args).await {
                        // Debug, not info. The engine already logs every
                        // dispatch as `job.run` with the outcome and timing —
                        // that is the point of routing through `trigger`
                        // rather than calling handlers directly. An info line
                        // here made every startup job report completion
                        // twice, from two layers, saying the same thing. The
                        // `job.startup_trigger` audit line above already
                        // records that the startup path was the caller.
                        Some(outcome) => tracing::debug!(
                            target: "oxicloud::scheduler",
                            event = "job.startup_completed",
                            job = %job_name,
                            outcome = outcome.kind(),
                            "startup job `{job_name}` finished ({})",
                            outcome.kind(),
                        ),
                        // Unreachable — the name was resolved above, and
                        // nothing unregisters. Logged rather than panicking
                        // because this is a detached task by then.
                        None => tracing::error!(
                            target: "oxicloud::scheduler",
                            event = "job.startup_vanished",
                            job = %job_name,
                            "startup job `{job_name}` disappeared from the registry between \
                             validation and dispatch",
                        ),
                    }
                }
            });
        }

        Ok(app_state)
    }
}

/// Container for core services
#[derive(Clone)]
pub struct CoreServices {
    /// Backs off any DAV client failing auth in a loop — `/webdav`,
    /// `/caldav`, `/carddav` and `/remote.php/dav` alike. On `core`
    /// rather than beside the NextCloud services because the behaviour is
    /// a property of Basic-auth DAV, not of one protocol, and native DAV
    /// must stay protected when NextCloud is turned off.
    pub auth_failure_backoff: Arc<crate::interfaces::middleware::rate_limit::AuthFailureBackoff>,
    pub path_service: Arc<PathService>,
    pub file_content_cache: Arc<FileContentCache>,
    pub thumbnail_service: Arc<ThumbnailService>,
    /// Composite lifecycle dispatcher — wires thumbnails + audio metadata for all file events.
    pub file_lifecycle: Arc<FileLifecycleService>,
    pub audio_metadata_service: Option<Arc<AudioMetadataService>>,
    /// Image/video capture-metadata extractor (EXIF + container dates).
    pub media_metadata_service: Arc<MediaMetadataService>,
    pub chunked_upload_service: Arc<ChunkedUploadService>,
    pub image_transcode_service: Arc<ImageTranscodeService>,
    pub blob_handler: Arc<BlobHandler>,
    pub zip_service: Option<Arc<ZipService>>,
    pub config: AppConfig,
    /// Periodic-job scheduler registry. Services that satisfy the
    /// migration criterion (`docs/plan/job-registry.md`) `register()`
    /// themselves here during their creation; `SchedulerEngine::start`
    /// spins up the supervisor loop at the end of `build_app_state`.
    pub job_registry: Arc<JobRegistry>,
    /// PG-backed provider for `jobs.recoverable_runs`. Recoverable
    /// tenants (storage migration, content_rescan, consistency checks —
    /// Part 2 of `docs/plan/job-registry.md`) plug into this via
    /// `svc.register_recoverable_job(&registry, &job_store_provider).await`.
    /// Boot-time crash-recovery sweep is run in `build_app_state` right
    /// after this provider is created.
    pub job_store_provider: Arc<crate::infrastructure::scheduler::PgJobStoreProvider>,
    /// Fully-decorated blob backend (retry → encryption → cache
    /// stack applied). Exposed here so tenants outside
    /// `create_core_services` — notably `blobs_consistency` in
    /// `build_app_state` — can probe `blob_exists()` / re-hash bytes
    /// through the same stack BlobHandler uses.
    ///
    /// Concretely this is the hot-swap wrapper coerced to
    /// `Arc<dyn ...>`; a migration cutover replaces the inner
    /// backend via [`Self::blob_backend_hot_swap`] and every future
    /// call through this `blob_backend` sees the new inner.
    pub blob_backend: Arc<dyn BlobStorageBackend>,
    /// Typed handle to the hot-swap wrapper. Distinct from
    /// [`Self::blob_backend`] only in its declared type: the raw
    /// wrapper struct instead of `dyn BlobStorageBackend`. Same
    /// underlying instance, so a call to `.swap(new)` here is
    /// immediately visible through the trait-object handle above.
    /// The migration handler is the only intended caller — it flips
    /// the pointer on `RunOutcome::Completed`, so restart is no
    /// longer required for cutover.
    pub blob_backend_hot_swap:
        Arc<crate::infrastructure::services::swappable_blob_backend::SwappableBlobBackend>,
    /// The disk cache, when one is in the stack (remote backends only).
    ///
    /// Kept as the concrete type because the cache is the one layer with storage
    /// of its own that needs sweeping: `backend_cache_cleanup` walks its directory
    /// and invalidates its index, and neither is reachable through
    /// `dyn BlobStorageBackend`.
    pub blob_cache:
        Option<Arc<crate::infrastructure::services::cached_blob_backend::CachedBlobBackend>>,
    /// Name of the storage entry the LIVE `blob_backend` was built
    /// from. Populated at boot: either from
    /// `admin_settings.storage.active_backend_name` when set, or the
    /// first entry in `OXICLOUD_STORAGE_ENTRIES` when unset. For the
    /// no-entries legacy path this is `"default"` (the synthesized
    /// name) or `"legacy"` (framework-defaults case with zero storage
    /// config at all). Migration handler consumes this to enforce the
    /// "target != active" no-op guard by name; without needing to
    /// re-read DB on every trigger.
    ///
    /// Wrapped in `Arc<RwLock<String>>` so the migration handler can
    /// update it on hot-swap — subsequent name-based guards (a
    /// second migration triggered by the admin after the first cut
    /// over) see the new active without a restart. Read pattern:
    /// acquire the read lock, clone the inner String, release the
    /// lock, use the clone across await points.
    pub active_backend_name: Arc<std::sync::RwLock<String>>,
}

/// Container for repository services
#[derive(Clone)]
pub struct RepositoryServices {
    pub folder_repository: Arc<FolderDbRepository>,
    pub folder_repo_concrete: Arc<FolderDbRepository>,
    pub file_read_repository: Arc<FileBlobReadRepository>,
    pub file_write_repository: Arc<FileBlobWriteRepository>,
    pub file_metadata_repository: Arc<FileMetadataRepository>,
    pub i18n_repository: Arc<FileSystemI18nService>,
    pub trash_repository: Option<Arc<TrashDbRepository>>,
    /// Reads for `GET /api/files/recent-changes`. `None` when
    /// `enable_recent_changes` is off — the route is then not mounted either,
    /// so the handler's `None` arm is unreachable belt-and-braces rather than
    /// the gate itself.
    pub recent_changes_repository: Option<Arc<RecentChangesPgRepository>>,
    /// RFC 6578 `sync-collection` change log for WebDAV files/folders.
    pub folder_sync_change_repository:
        Arc<crate::infrastructure::repositories::pg::FolderSyncChangePgRepository>,
}

/// Container for application services
#[derive(Clone)]
pub struct ApplicationServices {
    // Concrete types for compatibility with existing handlers
    pub folder_service_concrete: Arc<FolderService>,
    // Traits for abstraction
    pub folder_service: Arc<FolderService>,
    pub file_upload_service: Arc<FileUploadService>,
    pub delta_upload_service:
        Arc<crate::application::services::delta_upload_service::DeltaUploadService>,
    pub file_retrieval_service: Arc<FileRetrievalService>,
    pub file_management_service: Arc<FileManagementService>,
    /// Streams uploads straight to an external mount provider (bypasses the CAS).
    pub external_upload_service:
        Arc<crate::application::services::external_upload_service::ExternalUploadService>,
    pub file_use_case_factory: Arc<dyn FileUseCaseFactory>,
    pub i18n_service: Arc<I18nApplicationService>,
    pub trash_service: Option<Arc<TrashService>>,
    pub search_service: Option<Arc<SearchService>>,
    pub share_service: Option<Arc<ShareService>>,
    pub favorites_service: Option<Arc<FavoritesService>>,
    pub recent_service: Option<Arc<RecentService>>,
    pub audio_metadata_service: Option<Arc<AudioMetadataService>>,
    pub media_metadata_service: Arc<MediaMetadataService>,
    /// RFC 6578 `sync-collection` REPORT — real incremental sync for
    /// WebDAV files/folders (plain WebDAV + NextCloud surfaces).
    pub webdav_sync_collection_service: Arc<
        crate::application::services::webdav_sync_collection_service::WebdavSyncCollectionService,
    >,
}

/// Container for authentication services
#[derive(Clone)]
pub struct AuthServices {
    pub token_service: Arc<JwtTokenService>,
    pub auth_application_service: Arc<AuthApplicationService>,
    pub login_lockout:
        Arc<crate::infrastructure::services::login_lockout_service::LoginLockoutService>,
}

/// Container for Nextcloud compatibility services
#[derive(Clone)]
pub struct NextcloudServices {
    pub login_flow: Arc<NextcloudLoginFlowService>,
    pub app_passwords: Arc<AppPasswordService>,
    pub file_ids: Arc<NextcloudFileIdService>,
    pub chunked_uploads: Arc<NextcloudChunkedUploadService>,
}

/// Global application state for dependency injection
#[derive(Clone)]
pub struct AppState {
    pub theme_service: Arc<crate::application::services::theme_service::ThemeService<crate::infrastructure::repositories::pg::SettingsPgRepository>>,
    pub core: CoreServices,
    pub repositories: RepositoryServices,
    pub applications: ApplicationServices,
    /// Validated set of locales the server knows about. Surfaced to
    /// handlers so the `Accept-Language` extractor and any
    /// locale-validation code (OIDC JIT, profile-edit) can consult one
    /// canonical list.
    pub locale_registry: Arc<LocaleRegistry>,
    pub db_pool: Option<Arc<PgPool>>,
    /// Isolated pool for background / batch operations.
    pub maintenance_pool: Option<Arc<PgPool>>,
    /// External-mount classifier + registry. Always present; an empty registry
    /// (feature disabled or no mounts configured) makes `classify` a cheap no-op
    /// that routes every id to native handling. Handlers consult this before
    /// parsing an id as a UUID, then call the matching service-layer mount
    /// method (which still owns the authorization check).
    /// Share-mount links (docs/plan/links.md); `links_enabled()` gates visibility and creation.
    pub share_mount_service:
        Arc<crate::application::services::share_mount_service::ShareMountService>,
    pub mount_router:
        Arc<crate::application::services::external_mount_router::MountRouter>,
    /// Message bus. Always present — an empty bus (no
    /// subscribers, no publishes) costs a single `DashMap` allocation.
    /// The WS handler reads `subscribe`; service publish hooks
    /// (`FolderService::create_folder_with_perms`,
    /// `FileManagementService`'s file-create commit) call `publish`
    /// AFTER their DB transaction commits.
    ///
    /// Stored as the concrete type (not `Arc<dyn MessageBus>`) so the
    /// GC task's `Weak<Self>` lifecycle is legible from di.rs. Consumers
    /// that only need the trait obtain it via
    /// `Arc::clone(&state.bus) as Arc<dyn MessageBus>`.
    pub bus: Arc<
        crate::infrastructure::services::in_process_message_bus::InProcessMessageBus,
    >,
    /// Short-lived tickets that authenticate a WebSocket upgrade
    /// without the browser needing to attach a DPoP proof (which
    /// `new WebSocket()` cannot set — only `Sec-WebSocket-Protocol`
    /// is settable). FE POSTs `/api/rt/ticket` with a normal
    /// DPoP-signed request, receives an opaque one-shot token, and
    /// hands it to the WS upgrade via subprotocol. Always populated;
    /// see `rt_ticket_store` module doc.
    pub rt_ticket_store: Arc<
        crate::infrastructure::services::rt_ticket_store::RtTicketStore,
    >,
    /// Live count of currently-connected message-bus WS sessions.
    /// Incremented on entry to `rt_ws::handle_session`, decremented
    /// via a `Drop` guard on ANY exit (normal close, error, panic
    /// unwind). Surfaced on the admin dashboard's "Live activity"
    /// section so operators can gauge WS pressure at a glance — one
    /// connection per open browser tab that reaches a folder view.
    /// Zero-cost when idle: `Relaxed` atomic load/store on the fd
    /// path, no allocation.
    pub active_ws_sessions: Arc<std::sync::atomic::AtomicUsize>,
    pub auth_service: Option<AuthServices>,
    /// OPAQUE aPAKE substrate (RFC 9807). Populated only when
    /// [`OpaqueConfig::effective_mode`] is not `Off` — that method
    /// cross-checks `OXICLOUD_AUTH_OPAQUE_MODE` against
    /// `OXICLOUD_AUTH_METHODS` so an OIDC-only or magic-link-only
    /// deployment gets `None` here even if `OXICLOUD_AUTH_OPAQUE_MODE` was
    /// set (with an audit-channel INFO explaining why). `None` also
    /// means the future OPAQUE endpoints must 404 — a handler that
    /// unwraps this without a nil check would break the phase gate.
    pub opaque_service: Option<
        Arc<crate::infrastructure::services::opaque_service::OpaqueService>,
    >,
    /// OPAQUE envelope persistence. Populated in lock-step with
    /// [`Self::opaque_service`] — both `Some` or both `None`, gated
    /// on the same `effective_mode` cross-check. Handlers should
    /// consume both together so a partial-`Some` never occurs.
    pub opaque_repo: Option<
        Arc<dyn crate::application::ports::opaque_ports::OpaqueRepositoryPort>,
    >,
    /// OPAQUE login-exchange state cache (KE1 → KE3). Populated in
    /// lock-step with [`Self::opaque_service`] and [`Self::opaque_repo`]
    /// — all three `Some` or all three `None`. Process-local moka;
    /// 60s TTL; atomic single-use `take` prevents replay of an
    /// exchange_id.
    pub opaque_login_exchange: Option<
        Arc<crate::infrastructure::services::opaque_login_exchange::OpaqueLoginExchange>,
    >,
    /// DPoP nonce pool. Always populated (even in `dpop_mode = off`)
    /// so switching mode via env-flip needs no restart-time wiring
    /// change. Cheap-to-construct in-memory moka cache; unused paths
    /// pay only allocation cost at boot.
    pub dpop_nonce_service:
        Arc<crate::infrastructure::services::dpop_nonce_service::DpopNonceService>,
    /// DPoP replay cache — nonce-scoped `jti` dedup. Same lifecycle
    /// as `dpop_nonce_service` (always populated, cheap at boot).
    pub dpop_replay_cache:
        Arc<crate::infrastructure::services::dpop_replay_cache::DpopReplayCache>,
    pub nextcloud: Option<NextcloudServices>,
    pub admin_settings_service: Option<Arc<AdminSettingsService>>,
    /// WASM plugin management (list/install/toggle/remove), backing the admin
    /// Plugins tab. `None` when the `plugins` feature is compiled out or
    /// `OXICLOUD_ENABLE_PLUGINS` is false — the admin endpoints return 503 then.
    pub plugin_management:
        Option<Arc<dyn crate::application::ports::plugin_ports::PluginManagementPort>>,
    pub storage_settings_service: Option<Arc<StorageSettingsService>>,
    pub trash_service: Option<Arc<TrashService>>,
    pub share_service: Option<Arc<ShareService>>,
    pub favorites_service: Option<Arc<FavoritesService>>,
    pub recent_service: Option<Arc<RecentService>>,
    pub places_service: Option<Arc<PlacesService>>,
    pub people_service: Option<Arc<PeopleService>>,
    pub storage_usage_service: Option<Arc<StorageUsageService>>,
    /// Handle to the service that purges expired `storage.role_grants`
    /// rows. Registered with the periodic-job scheduler on the
    /// configured cadence; `None` when disabled via
    /// `OXICLOUD_GRANT_CLEANUP_ENABLED=false`. Exposed on `AppState`
    /// so the admin trigger endpoint can invoke `purge(Some(0))` for
    /// the `?force=true` grace-override path.
    pub grant_cleanup_service: Option<
        Arc<crate::infrastructure::services::grant_cleanup_service::GrantCleanupService>,
    >,
    /// App-password janitor, registered on its configured cadence
    /// (daily by default). Exposed on `AppState` for the same reason
    /// as `grant_cleanup_service`: the admin trigger endpoint invokes
    /// `sweep(Some(0))` for the `?force=true` grace-override path, which
    /// is also how an integration test reaches a credential without
    /// waiting the grace out.
    ///
    /// Always `Some`: unlike the grant purge there is no enable switch,
    /// because the job only deletes rows and an empty table makes it a
    /// no-op. Widening the windows is how an operator makes it inert.
    pub app_password_cleanup_service: Option<
        Arc<
            crate::infrastructure::services::app_password_cleanup_service::AppPasswordCleanupService,
        >,
    >,
    /// Per-session liveness tracker — the auth middleware calls
    /// `stamp(session_id)` after every successful token validation,
    /// and a background loop flushes the DashMap to `auth.sessions.
    /// last_seen_at` every 30 s (batched UNNEST UPDATE). `None`
    /// when auth is disabled — nothing to track. See
    /// [`LastSeenTracker`](crate::infrastructure::services::last_seen_tracker)
    /// for the contract and `docs/plan/sessions.md` for the design.
    pub last_seen_tracker: Option<
        Arc<crate::infrastructure::services::last_seen_tracker::LastSeenTracker>,
    >,
    pub calendar_service: Option<Arc<CalendarService>>,
    pub calendar_use_case: Option<Arc<CalendarService>>,
    /// RFC 6578 `sync-collection` REPORT — real incremental sync for
    /// CalDAV events. Separate service (mirrors
    /// `carddav_sync_collection_service`) rather than folded into
    /// `CalendarService` — see `CaldavSyncCollectionService`'s doc comment.
    pub caldav_sync_collection_service:
        Option<Arc<crate::application::services::caldav_sync_collection_service::CaldavSyncCollectionService>>,
    pub addressbook_use_case: Option<Arc<ContactService>>,
    pub contact_use_case: Option<Arc<ContactService>>,
    /// RFC 6578 `sync-collection` REPORT — real incremental sync for
    /// CardDAV contacts. Separate service (mirrors
    /// `webdav_sync_collection_service`) rather than folded into
    /// `ContactService` — see `CarddavSyncCollectionService`'s doc comment.
    pub carddav_sync_collection_service:
        Option<Arc<crate::application::services::carddav_sync_collection_service::CarddavSyncCollectionService>>,
    pub music_service: Option<Arc<MusicService>>,
    pub wopi_token_service:
        Option<Arc<crate::application::services::wopi_token_service::WopiTokenService>>,
    pub wopi_lock_service:
        Option<Arc<crate::application::services::wopi_lock_service::WopiLockService>>,
    pub wopi_discovery_service:
        Option<Arc<crate::infrastructure::services::wopi_discovery_service::WopiDiscoveryService>>,
    pub device_auth_service:
        Option<Arc<crate::application::services::device_auth_service::DeviceAuthService>>,
    pub app_password_service:
        Option<Arc<crate::application::services::app_password_service::AppPasswordService>>,
    pub path_resolver:
        Option<Arc<crate::infrastructure::services::path_resolver_service::PathResolverService>>,
    /// Backs the `/webdav/@shared/` listing.
    pub shared_roots_repo:
        Option<Arc<crate::infrastructure::repositories::pg::ShareMountPgRepository>>,
    pub webdav_lock_store:
        Arc<crate::infrastructure::services::webdav_lock_service::WebDavLockStore>,
    pub webdav_dead_props:
        Arc<crate::infrastructure::services::webdav_dead_property_store::DeadPropertyStore>,
    /// ReBAC authorization engine — all service-layer permission checks go
    /// through this. Concrete type today is `PgAclEngine`; the
    /// `AuthorizationEngine` trait describes the contract. When alternate
    /// implementations land (OpenFGA, cached decorator), swap this field for
    /// an enum dispatcher or `Arc<dyn AuthorizationEngine>` (with
    /// `async_trait` boxing).
    pub authorization: Arc<crate::infrastructure::services::pg_acl_engine::PgAclEngine>,
    /// Global "server is in migration read-only mode" flag, shared
    /// with [`Self::authorization`] so it can short-circuit write
    /// permissions. Historically the single source of truth; today
    /// this is the fast-path atomic exposed by
    /// [`Self::backend_write_gate`] — same `AtomicBool`, same reader
    /// contract (load Relaxed, true = refuse writes), but writes
    /// flow exclusively through the gate's `try_acquire` / `release`
    /// methods. Keep reading this on the AuthZ hot path; call the
    /// gate when you need the WHY. See
    /// `docs/plan/storage-multi-entry.md` §"Read-only mode".
    pub migration_readonly: Arc<std::sync::atomic::AtomicBool>,

    /// Cached "public self-registration is enabled" flag, kept as an
    /// atomic so `GET /api/config` can read it without a DB round-trip
    /// on every request. Seeded at boot from
    /// [`AdminSettingsService::get_registration_enabled`] (env
    /// `OXICLOUD_DISABLE_REGISTRATION` > DB `registration_enabled` >
    /// default `true`), flipped at admin-write time in
    /// `admin_handler::set_registration_setting`. The handler folds
    /// this into [`compute_server_status_version`]'s hash input so a
    /// toggle fires a real version diff and every connected FE
    /// refetches `/api/config` to pick it up.
    pub registration_enabled: Arc<std::sync::atomic::AtomicBool>,

    /// Operator-driven banner messages. The admin UI CRUDs on this
    /// via `/api/admin/banners`; the `X-Server-Status` middleware
    /// reads the version hash on every response; `/api/config` body
    /// surfaces the public-filtered list for boot hydration. See
    /// `application::services::ops_banner_service` for the design.
    pub ops_banner_service:
        Arc<crate::application::services::ops_banner_service::OpsBannerService>,

    /// Typed-reason backend write-lock gate. One holder at a time;
    /// variants cover migration, backup, rotation, and the
    /// operator-driven External lock exposed by `/api/admin/storage`.
    /// Flipped by:
    ///   - `backend_migration_service` on engage / terminal-cancel /
    ///     success-swap
    ///   - admin API `/api/admin/storage/write-lock` + `/release`
    ///   - the boot-clear rule in this file
    ///
    /// Backend-writer jobs (`backend_reclaim`, `backend_rechunk`,
    /// `backend_rotate`, `*_import`, `satellites_consistency`) check
    /// `is_held()` in the scheduler prologue and defer their tick
    /// instead of running when the gate is held.
    pub backend_write_gate:
        Arc<crate::application::services::backend_write_gate::BackendWriteGate>,
    /// Live progress snapshot for the storage-migration handler.
    /// `Some(_)` while a migration is running; `None` otherwise.
    /// Updated by the handler on every batch checkpoint (cheap
    /// in-memory write, no DB read on the request path). The
    /// server-status header middleware reads it to inform every
    /// user's session banner about maintenance progress without
    /// polling. See `MigrationProgress` for the field shape.
    pub migration_progress: Arc<std::sync::RwLock<Option<crate::common::migration_progress::MigrationProgress>>>,
    /// Live progress snapshot for the storage-rotate handler
    /// (`backend_rotate` — K3 of the storage-key-rotation plan).
    /// `Some(_)` while a rotation is running; `None` otherwise.
    /// Held separately from `migration_progress` so the
    /// server-status header can broadcast the two states
    /// independently: migration engages readonly mode, rotation
    /// does not. Same `MigrationProgress` type — both are "walk
    /// progress" fundamentally.
    pub rotation_progress: Arc<std::sync::RwLock<Option<crate::common::migration_progress::MigrationProgress>>>,
    /// Drive entity repository — `GET /api/drives`, the personal-drive
    /// lifecycle hook, and (post-D2) shared-drive creation flow all read
    /// through this. Backing table is `storage.drives`; membership is
    /// resolved through `role_grants` not a separate `drive_members`
    /// table (see `docs/plan/drive.md` §3).
    pub drive_repo: Arc<crate::infrastructure::repositories::pg::DrivePgRepository>,
    /// D2 — drive membership management service. Translates the membership
    /// API (`POST/PATCH/DELETE /api/drives/{id}/members`) into role-grant
    /// writes on `resource_type='drive'`, with the personal-drive guard
    /// and shared-drive last-owner protection layered in.
    pub drive_management_service: Arc<
        crate::application::services::drive_management_service::DriveManagementService,
    >,
    /// Per-drive-kind default policies. New drives inherit these; existing
    /// drives resolve every knob they have not explicitly overridden
    /// through them. See `docs/plan/drive-default-policies.md`.
    pub drive_policy_defaults_service: Arc<
        crate::application::services::drive_policy_defaults_service::DrivePolicyDefaultsService,
    >,
    /// ReBAC subject-group management (CRUD + membership). `None` when the
    /// auth subsystem is not configured.
    pub subject_group_service:
        Option<Arc<crate::application::services::subject_group_service::SubjectGroupService>>,
    /// Outbound transactional email — `None` when `OXICLOUD_SMTP_HOST` is
    /// empty. Endpoints that need email (magic-link invite, login-via-email)
    /// must return 503 when this is `None` rather than silently dropping
    /// the message.
    pub email_sender: Option<Arc<dyn crate::application::ports::email_sender::EmailSender>>,
    /// Outbound webhook, when `OXICLOUD_WEBHOOK_URL` is set. `None` means
    /// no webhook is configured and `POST /api/admin/webhook/test` returns
    /// 503, the same contract `email_sender` has.
    ///
    /// Held here rather than only inside the job notifier because a
    /// webhook is a transport, not a jobs feature: the next thing that
    /// wants to post somewhere should reuse this rather than configure a
    /// second URL.
    /// Resolves an IP address to a country, when an operator configured a
    /// database. `None` leaves every `IpGeoLocDto.country` absent, which is
    /// indistinguishable on the wire from "no entry for this address" — by
    /// design, since neither is a fact about the address.
    pub ip_geolocation: Option<
        Arc<crate::infrastructure::services::ip_geolocation_service::IpGeoLocationService>,
    >,
    pub webhook_sink:
        Option<Arc<dyn crate::application::ports::notification_sink_ports::NotificationSink>>,
    /// Job findings by mail, when `OXICLOUD_JOBS_NOTIFY_EMAIL_TO` names at
    /// least one recipient. `None` means mail alerting is off.
    ///
    /// Distinct from `email_sender`, which is the transport: this is the
    /// configured *alerting* channel. Held here rather than only inside
    /// the notifier so `GET /api/admin/notify/info` can report the
    /// channel that was actually built, not the setting that asked for
    /// one — the same call `/webhook/info` makes.
    pub email_alert_sink:
        Option<Arc<dyn crate::application::ports::notification_sink_ports::NotificationSink>>,
    /// Set alongside `email_sender` when the test harness flag
    /// `OXICLOUD_SMTP_MOCK=true` is on. Used by the
    /// `GET /api/admin/smtp/test/captured` test-only endpoint to look up
    /// recently captured messages. Always `None` in production.
    pub mock_email_sender:
        Option<Arc<crate::infrastructure::services::mock_email_sender::MockEmailSender>>,
    /// Invite-by-email orchestrator — `None` when SMTP isn't configured
    /// (no `email_sender`). `POST /api/grants` with `subject.type=email`
    /// returns 503 when this is `None`.
    pub magic_link_invite_service: Option<
        Arc<crate::application::services::magic_link_invite_service::MagicLinkInviteService>,
    >,
    /// Unified share-notification dispatcher (PR N1) — used by both
    /// `create_grant` and the future `POST /api/grants/{id}/notify` to
    /// route share emails through coalesce + rate-limit + per-recipient
    /// dispatch. `None` when SMTP / magic-link / subject-group services
    /// aren't all configured; callers degrade to silent no-op in that
    /// case (no mail sent, grant still created).
    pub recipient_notification_service: Option<
        Arc<crate::application::services::recipient_notification_service::RecipientNotificationService>,
    >,
    /// Persistent in-app notifications — bell UI, retention job, four
    /// initial ingesters (share-granted, new-login-from-new-device,
    /// job-completed-for-you, storage-quota-threshold). Always
    /// populated when auth is enabled (bell requires an authenticated
    /// caller). Wraps a PG repo + the message bus; `create()` writes
    /// the row AND publishes on `user:{u}:notifications` in one call.
    /// See `docs/architecture/message-bus-and-notifications.md § Slice E`.
    pub notification_service: Option<
        Arc<crate::application::services::notification_application_service::NotificationApplicationService>,
    >,
    /// Collab-doc session registry — the actor pool that hosts one
    /// `yrs::Doc` per open collaborative file (`.md` / `.txt`). Only
    /// populated when the collab feature is enabled in the DI factory;
    /// the WS handler's binary-frame branch keys off `is_some()` to
    /// decide whether to parse and route Yjs frames or leave them
    /// inert. See `docs/plan/markdown-collab.md § Backend` and
    /// `docs/architecture/message-bus-and-notifications.md` for the
    /// wire and AuthZ story.
    pub collab_session_service: Option<
        Arc<crate::application::services::collab_session_service::CollabSessionService>,
    >,
    /// Per-caller sliding-window limiter for `GET /api/users/{id}`. The
    /// endpoint's primary defense is the visibility check, but a stale
    /// JWT could in theory iterate UUIDs against the related-by-grant
    /// branch of that check. 60 lookups per minute keyed on the
    /// authenticated caller covers any legitimate UI rendering while
    /// throttling enumeration.
    pub user_profile_rate_limiter: Arc<crate::interfaces::middleware::rate_limit::RateLimiter>,
    /// Per-caller flood guard for the delta-upload endpoints
    /// (negotiate / chunks / commit share one budget).
    pub delta_upload_rate_limiter: Arc<crate::interfaces::middleware::rate_limit::RateLimiter>,
    /// Per-sharer ceiling on `POST /api/grants` invitations whose
    /// subject is `{ type: "email" }`. 50 per hour keyed on
    /// `caller_id`. Anonymous attackers can't reach this code path
    /// (the route is auth-protected); this defends against a
    /// compromised internal account or a malicious admin.
    pub email_invite_rate_limiter: Arc<crate::interfaces::middleware::rate_limit::RateLimiter>,
    /// Per-target-email ceiling on `POST /api/auth/magic-link/send`. 5
    /// per hour keyed on the **normalised** target email. Exceeding
    /// the cap is silently absorbed: the handler still returns the
    /// uniform 200 anti-enumeration response, but no new mail is
    /// dispatched. Authenticated callers bypass this limit.
    pub magic_link_send_per_email_rate_limiter:
        Arc<crate::interfaces::middleware::rate_limit::RateLimiter>,
    /// Per-source-IP backstop on `POST /api/auth/magic-link/send`. 200
    /// per hour keyed on the trusted client IP (respects
    /// `OXICLOUD_TRUST_PROXY_CIDR`). Bounds the cost of a single
    /// attacker spreading 5/hr requests over a wide email list.
    /// Authenticated callers bypass this limit.
    pub magic_link_send_per_ip_rate_limiter:
        Arc<crate::interfaces::middleware::rate_limit::RateLimiter>,
    /// Handle to the periodic-job scheduler's supervisor task, spawned
    /// at the end of `build_app_state` after every native service has
    /// registered its jobs on `core.job_registry`. `Option` because
    /// tests that assemble a partial `AppState` (no full DI) skip the
    /// scheduler; production always populates it. Held here purely so
    /// the tokio task isn't dropped — the supervisor loop runs off its
    /// internal `JoinHandle`, not off this reference.
    pub scheduler_engine: Option<Arc<SchedulerEngine>>,
}

// All AppState construction is done via struct literal in build_app_state().

impl AppState {
    /// True once a first admin exists. The flag is set by `/api/setup`; an
    /// admin or owner bootstrapped another way (OIDC admin group, CLI) counts
    /// too and pins the flag, so removing every admin later can't reopen
    /// `/api/setup` (#112).
    pub async fn is_system_initialized(&self) -> Result<bool, DomainError> {
        if let Some(admin_svc) = &self.admin_settings_service
            && admin_svc.is_system_initialized().await
        {
            return Ok(true);
        }
        let has_admin = match &self.auth_service {
            Some(auth) => auth.auth_application_service.count_admin_users().await? > 0,
            None => false,
        };
        if has_admin && let Some(admin_svc) = &self.admin_settings_service {
            admin_svc.try_claim_initialization(Uuid::nil()).await?;
        }
        Ok(has_admin)
    }

    /// NC drive picker and `user~<drive>` logins; links replace them in `auto` mode.
    pub fn nc_drive_markers(&self) -> bool {
        self.core.config.features.links_mode == crate::common::config::LinksMode::Off
    }

    /// Drive-aware RFC 4331 quota resolution — shared by the native and
    /// NextCloud-compatible WebDAV PROPFIND handlers so both surfaces
    /// report the same numbers for the same drive.
    ///
    /// - `drive_id == Uuid::nil()`: synthetic drive-listing pseudo-root —
    ///   no single drive, so the account envelope is the only defensible
    ///   answer.
    /// - Personal drives carry no quota of their own (`Drive::quota_bytes`
    ///   is NULL post-migration) — the account envelope in `auth.users`
    ///   caps them.
    /// - Shared drives carry their own finite quota on `storage.drives` —
    ///   report that, not the owner's unrelated personal envelope.
    ///
    /// `available` is `None` for unlimited accounts/drives (quota <= 0 or
    /// unset) — RFC 4331 §3 lets a server omit `quota-available-bytes`
    /// rather than disclose a made-up value. Any lookup failure (quota
    /// subsystem disabled, drive gone) is treated the same way: quota is
    /// silently omitted rather than failing the whole PROPFIND.
    pub async fn resolve_webdav_quota(
        &self,
        user_id: Uuid,
        drive_id: Uuid,
    ) -> Option<(i64, Option<i64>)> {
        let storage_svc = self.storage_usage_service.as_ref()?;

        if drive_id.is_nil() {
            let (used, quota) = storage_svc.get_user_storage_info(user_id).await.ok()?;
            return Some((used, (quota > 0).then(|| (quota - used).max(0))));
        }

        let drive = self.drive_repo.get_by_id(drive_id).await.ok()?.drive;
        match drive.kind {
            DriveKind::Personal => {
                let (used, quota) = storage_svc.get_user_storage_info(user_id).await.ok()?;
                Some((used, (quota > 0).then(|| (quota - used).max(0))))
            }
            DriveKind::Shared => {
                let used = drive.used_bytes;
                Some((used, drive.quota_bytes.map(|q| (q - used).max(0))))
            }
        }
    }
}

/// Builds the authorization engine. Today this only constructs `PgAclEngine`;
/// the `OXICLOUD_AUTHZ_ENGINE` env var is reserved for future alternate
/// implementations (e.g. `openfga`).
fn build_authorization_engine(
    pool: Arc<PgPool>,
    folder_repo: Arc<
        crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository,
    >,
    file_repo: Arc<
        crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository,
    >,
    group_repo: Arc<crate::infrastructure::repositories::pg::SubjectGroupPgRepository>,
    migration_readonly: Arc<std::sync::atomic::AtomicBool>,
    authz_engine: Option<&str>,
) -> Arc<crate::infrastructure::services::pg_acl_engine::PgAclEngine> {
    use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

    if let Some(other) = authz_engine
        && other != "postgres"
        && !other.is_empty()
    {
        panic!(
            "OXICLOUD_AUTHZ_ENGINE={other:?} is not yet supported. Only 'postgres' is implemented; leave the variable unset to use the default."
        );
    }
    Arc::new(PgAclEngine::new(
        pool,
        folder_repo,
        file_repo,
        group_repo,
        migration_readonly,
    ))
}

/// Pair returned by [`build_email_sender`] when wiring DI: the
/// `EmailSender` trait object used by the rest of the application, plus
/// (in mock mode only) a typed handle to the same `MockEmailSender` so
/// the test-only capture endpoint can introspect it without downcasting.
struct EmailSenderBundle {
    sender: Option<Arc<dyn crate::application::ports::email_sender::EmailSender>>,
    mock: Option<Arc<crate::infrastructure::services::mock_email_sender::MockEmailSender>>,
}

/// Construct the SMTP email sender from config, or return `None` when
/// SMTP is disabled (`OXICLOUD_SMTP_HOST` empty). Construction errors
/// (unparseable `From:` mailbox, bad TLS settings) downgrade to `None`
/// with a `WARN` log — the server still starts, but every magic-link
/// endpoint will return 503 until the operator fixes the config.
///
/// When `OXICLOUD_SMTP_MOCK=true` (test harness only — never in
/// production), construction returns an in-process `MockEmailSender`
/// that captures every message instead of sending it. The harness
/// retrieves captured messages via `GET /api/admin/smtp/test/captured`.
fn build_email_sender(cfg: &crate::common::config::SmtpConfig) -> EmailSenderBundle {
    if cfg.mock {
        tracing::warn!(
            target: "oxicloud",
            event = "smtp.mock_enabled",
            "OXICLOUD_SMTP_MOCK=true — outbound mail is being captured in-process. \
             Test harness only; never set this in production.",
        );
        let mock =
            Arc::new(crate::infrastructure::services::mock_email_sender::MockEmailSender::new());
        return EmailSenderBundle {
            sender: Some(mock.clone()),
            mock: Some(mock),
        };
    }

    if !cfg.is_enabled() {
        tracing::info!(
            "SMTP disabled (OXICLOUD_SMTP_HOST empty); magic-link endpoints will return 503"
        );
        return EmailSenderBundle {
            sender: None,
            mock: None,
        };
    }
    match crate::infrastructure::services::smtp_email_sender::SmtpEmailSender::new(cfg) {
        Ok(sender) => {
            tracing::info!(
                target: "oxicloud",
                event = "smtp.configured",
                host = %cfg.host,
                port = cfg.port,
                tls = ?cfg.tls,
                from = %cfg.from,
                user = if cfg.user.is_empty() { "<anon>" } else { "<set>" },
                "SMTP sender configured",
            );
            EmailSenderBundle {
                sender: Some(Arc::new(sender)),
                mock: None,
            }
        }
        Err(e) => {
            tracing::warn!(
                target: "oxicloud",
                event = "smtp.config_invalid",
                error = %e,
                "SMTP configuration is invalid; magic-link endpoints will return 503",
            );
            EmailSenderBundle {
                sender: None,
                mock: None,
            }
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Collab reader / writer bridges
// ════════════════════════════════════════════════════════════════════════════
//
// **Reader — `FileBlobDocContentReader` — shipped.** Streams the file's
// current blob via `FileBlobReadRepository::get_file_stream` and hands
// the bytes to `CollabSessionService::attach_file` for the first-attach
// UTF-8 seed. Kept inline here (rather than in `application/services/`)
// because the collab feature is currently the only consumer; if a
// second consumer wants "read file content as bytes with an already-
// gated AuthZ" this graduates to a proper adapter file.
//
// **Writer — `NoopWriter` — still stubbed.** Flush-to-blob wiring is
// the remaining C7 work (see `docs/plan/markdown-collab.md § Backend
// step 4 — Debounced flush-to-blob`). The full pipeline needs:
//   1. Compute BLAKE3 hash of the CRDT text.
//   2. Ingest into the content-addressable chunk store (dedup).
//   3. Call `FileBlobWriteRepository::update_file_content_with_blob`
//      to swap the file's blob reference atomically.
//   4. Fire the FileLifecycleHook so thumbnails / search index /
//      content_cache invalidate.
// `CollabSessionService` doesn't call `write_content` on the current
// hot path — the debounced flush task that would call it hasn't been
// wired either — so this stub's error path never fires today. When
// the flush cadence lands, the real writer replaces this and the
// error message becomes a canary for an unwired branch.

/// C7 slice 1: seed a fresh CRDT doc from the file's current blob
/// content on first attach. Streams the blob via
/// `FileBlobReadRepository::get_file_stream` (the standard 64 KB
/// chunked read path used by downloads), collects into memory, and
/// hands the bytes to the actor's `load_or_seed` — which parses them
/// as UTF-8 for the initial `Y.Text` insert.
///
/// **AuthZ is intentionally not repeated here.** The caller has
/// already cleared the subscribe-time `Read` gate on
/// `Topic::Collab(file_id)` AND, if the trigger was a SYNC or UPDATE
/// binary frame, the per-frame gate too — see
/// `CollabSessionService::handle_binary_frame`. Double-checking here
/// would re-hit the AuthorizationEngine on a code path the collab
/// service has already gated.
///
/// **Size not gated here** either. The plan's `max_doc_bytes` guard
/// (default 1 MiB, refuse-to-open beyond) is enforced at
/// `attach_file` — this reader is a pure byte source. If the file
/// is not UTF-8, the actor's `load_or_seed` surfaces
/// `DomainError::InvalidInput`, which the WS handler maps to a
/// `collab.protocol_violation` audit line + close.
struct FileBlobDocContentReader {
    file_read: Arc<
        crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository,
    >,
}

#[async_trait::async_trait]
impl crate::application::ports::collab_ports::DocContentReader for FileBlobDocContentReader {
    async fn read_content(
        &self,
        _caller_id: uuid::Uuid,
        file_id: uuid::Uuid,
    ) -> Result<Vec<u8>, crate::common::errors::DomainError> {
        use crate::application::ports::storage_ports::FileReadPort;
        use futures::StreamExt;
        let stream = self.file_read.get_file_stream(&file_id.to_string()).await?;
        let mut stream = Box::into_pin(stream);
        let mut out: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| {
                crate::common::errors::DomainError::internal_error(
                    "CollabDocContentReader",
                    format!("stream read failed: {e}"),
                )
            })?;
            out.extend_from_slice(&bytes);
        }
        Ok(out)
    }

    async fn current_blob_hash(
        &self,
        _caller_id: uuid::Uuid,
        file_id: uuid::Uuid,
    ) -> Result<Option<String>, crate::common::errors::DomainError> {
        use crate::application::ports::storage_ports::FileReadPort;
        // Row read only — the blob itself is not touched. This is the
        // baseline the actor's first flush compares against, so it must
        // be observed at seed time, not later.
        let file = self.file_read.get_file(&file_id.to_string()).await?;
        let hash = file.content_hash();
        Ok(if hash.is_empty() {
            None
        } else {
            Some(hash.to_owned())
        })
    }
}

/// C7 slice 2: flush the CRDT text back to the file's blob. The
/// collab session actor calls this via the debouncer (15 s idle /
/// 60 s max age) with the last human writer's `caller_id` — that
/// stamps §14 provenance on the resulting `update_file_content_with_blob`
/// call.
///
/// **AuthZ is intentionally not repeated here.** The frame-level
/// `Permission::Update` gate in `CollabSessionService::handle_binary_frame`
/// already refused any UPDATE from a caller without the right; if we
/// reached the flush path, every applied update passed that gate.
/// Re-checking here would either re-litigate (needless engine hop)
/// or introduce a race with grant revocation (the last writer might
/// have lost Update between the write and the flush — but the update
/// already went into the CRDT with authorization at write time).
///
/// **Pipeline** (same shape the upload path uses):
///   1. `BlobHandler::store_from_stream(bytes)` → blob hash + size
///      (dedup ref-counted; identical content is a no-op on disk).
///   2. `FileBlobWriteRepository::update_file_content_with_blob(
///        file_id, hash, size, None, caller_id, None)` → atomic swap;
///      the file's blob reference moves to the new hash, the old
///      blob's ref_count decrements (GC by the normal blob trigger).
///   3. `FileContentCache::invalidate(file_id)` — kill any cached
///      response body so subsequent downloads see the new content.
///   4. `FileLifecycleHook::on_file_updated(...)` — thumbnails,
///      search index, everything else that reacts to blob changes.
struct FileBlobDocContentWriter {
    dedup: Arc<crate::infrastructure::services::blob_handler::BlobHandler>,
    file_write: Arc<
        crate::infrastructure::repositories::pg::file_blob_write_repository::FileBlobWriteRepository,
    >,
    file_read: Arc<
        crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository,
    >,
    content_cache: Arc<crate::infrastructure::services::file_content_cache::FileContentCache>,
    lifecycle: Arc<crate::application::services::file_lifecycle_service::FileLifecycleService>,
}

#[async_trait::async_trait]
impl crate::application::ports::collab_ports::DocContentWriter for FileBlobDocContentWriter {
    async fn write_content(
        &self,
        caller_id: uuid::Uuid,
        file_id: uuid::Uuid,
        content: Vec<u8>,
        expected_blob_hash: Option<String>,
    ) -> Result<String, crate::common::errors::DomainError> {
        use crate::application::ports::file_lifecycle::FileLifecycleHook;
        use crate::application::ports::storage_ports::{FileReadPort, FileWritePort};
        use axum::body::Bytes;

        let size = content.len() as u64;
        let file_id_str = file_id.to_string();

        // 1. Ingest bytes into the chunk store. Single-chunk stream
        //    since the CRDT text is already in memory (bounded by
        //    max_doc_bytes, default 1 MiB). Text/markdown content
        //    type — the file's actual MIME lives on `storage.files`
        //    and doesn't change on content swap.
        let source =
            futures::stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(content)) });
        let dedup_result = self
            .dedup
            .store_from_stream(source, Some("text/markdown".to_string()))
            .await?;
        let blob_hash = dedup_result.hash().to_string();

        // 2. Swap the file's blob reference. `None` for `modified_at`
        //    lets the repo stamp `NOW()`.
        //
        //    `expected_blob_hash` makes this a compare-and-swap. It
        //    used to be hardcoded `None` on the grounds that collab is
        //    the only writer while a session is live, because an
        //    external write evicts the session. That holds eventually,
        //    not immediately: `CollabEvictLifecycleHook` dispatches via
        //    `tokio::spawn`, so the external write returns while the
        //    eviction is still queued, and the actor's debounce tick
        //    can fire inside that gap — overwriting the new blob with
        //    CRDT text derived from the old one, silently. Passing the
        //    hash the actor last saw turns that race into a
        //    `PreconditionFailed` the caller can act on.
        let (new_hash, _updated_at) = self
            .file_write
            .update_file_content_with_blob(
                &file_id_str,
                &blob_hash,
                size,
                None,
                caller_id,
                expected_blob_hash.as_deref(),
            )
            .await?;

        // 3. Blow the download cache so a subsequent GET doesn't
        //    serve the previous blob's cached body.
        self.content_cache.invalidate(&file_id_str).await;

        // 4. Fire the lifecycle hook so thumbnails / search /
        //    everything reactive sees the update. Pull the MIME
        //    from the file row — the hook needs it to route (a
        //    `.md` file skips thumbnail regeneration; a media
        //    file wouldn't).
        if let Ok(file) = self.file_read.get_file(&file_id_str).await {
            let mime = file.into_parts().mime_type;
            self.lifecycle.on_file_updated(
                &file_id_str,
                &new_hash,
                &mime,
                // The collab flusher IS this write's origin — any
                // hook that reacts to external writes (notably the
                // eviction hook wired in when collab is enabled)
                // must skip this path, otherwise every keystroke's
                // debounced flush would tear down its own session.
                crate::application::ports::file_lifecycle::WriteSource::CollabFlush,
            );
        }

        Ok(new_hash)
    }
}
