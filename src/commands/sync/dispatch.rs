//! Shared sync context and the cloud/studio/debug dispatch + upload-collection machinery
//! used by every `process_*` routine.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use bytes::Bytes;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::api::sync::debug::DebugSync;
use crate::api::sync::roblox::Creator;
use crate::api::sync::studio::{StudioSync, hashed_path};
use crate::api::upload::{RobloxClient, UploadParams};
use crate::core::assets::asset::AssetKind;
use crate::core::postsync::codegen::{self, CodegenEntry};
use crate::core::postsync::lockfile::Lockfile;
use crate::log;
use crate::utils::logger::{clear_progress_line, progress};

use super::Target;

/// Resolved `[codegen]` settings, computed once per run so the per-input
/// processors don't repeat the Option-unwrapping boilerplate.
#[derive(Clone)]
pub struct ResolvedCodegen {
    pub style: String,
    pub strip_extension: bool,
    pub ts_declaration: bool,
    pub strip_whitespace: bool,
}

/// Shared mutable state for one input's sync pass.
///
/// Constructed once per input in `sync::run` and threaded through the
/// processors as `&mut`, so they don't repeat a dozen shared values in their
/// signatures. `errors` accumulates per-asset failures; `run` folds it into
/// the run-level total after each input.
pub struct SyncContext<'a> {
    pub input_name: &'a str,
    /// Glob base directory for this input; asset names are relative to it.
    pub base_path: &'a str,
    /// Output path for this input's generated Luau module.
    pub output_path: &'a str,
    pub target: Target,
    pub dry_run: bool,
    pub creator: Creator,
    pub client: Option<Arc<RobloxClient>>,
    pub studio_sync: Option<Arc<StudioSync>>,
    pub debug_sync: Option<Arc<DebugSync>>,
    pub lockfile: &'a mut Lockfile,
    pub semaphore: Arc<Semaphore>,
    pub codegen: ResolvedCodegen,
    /// Explicit asset-type override for this input (None = derive from kind).
    pub asset_type_override: Option<String>,
    /// Per-asset failures accumulated during this input's pass.
    pub errors: u32,
}

impl<'a> SyncContext<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        input_name: &'a str,
        base_path: &'a str,
        output_path: &'a str,
        target: Target,
        dry_run: bool,
        creator: &Creator,
        client: &Option<Arc<RobloxClient>>,
        studio_sync: &Option<Arc<StudioSync>>,
        debug_sync: &Option<Arc<DebugSync>>,
        lockfile: &'a mut Lockfile,
        max_concurrent_uploads: usize,
        codegen: ResolvedCodegen,
        asset_type_override: Option<String>,
    ) -> Self {
        Self {
            input_name,
            base_path,
            output_path,
            target,
            dry_run,
            creator: creator.clone(),
            client: client.clone(),
            studio_sync: studio_sync.clone(),
            debug_sync: debug_sync.clone(),
            lockfile,
            semaphore: Arc::new(Semaphore::new(max_concurrent_uploads.max(1))),
            codegen,
            asset_type_override,
            errors: 0,
        }
    }
}

/// Transient state for a dispatch phase: one upload `JoinSet` plus progress
/// counters over `total` assets. Created by each processor for the assets it
/// dispatches; shared values live on [`SyncContext`].
pub struct DispatchPhase<'a, 'ctx> {
    pub ctx: &'a mut SyncContext<'ctx>,
    pub upload_tasks: JoinSet<Result<UploadedAsset>>,
    pub total: usize,
    pub dispatched: usize,
    /// Uploaded assets whose source is unchanged but which would now be
    /// processed differently. They keep their ID.
    pub outdated: Vec<String>,
}

impl<'a, 'ctx> DispatchPhase<'a, 'ctx> {
    pub fn new(ctx: &'a mut SyncContext<'ctx>, total: usize) -> Self {
        Self {
            ctx,
            upload_tasks: JoinSet::new(),
            total,
            dispatched: 0,
            outdated: Vec::new(),
        }
    }
}

/// Copy an asset into the Studio sync folder under a name that includes
/// `hash`. Returns the `rbxasset://` URI.
pub fn copy_to_studio(
    ctx: &mut SyncContext,
    rel: &str,
    hash: &str,
    bytes: &[u8],
) -> Result<String> {
    let Some(ss) = &ctx.studio_sync else {
        return Ok(String::new());
    };
    let uri = ss.copy_asset(&hashed_path(rel, hash), bytes)?;
    crate::utils::trace::mark_first_write();
    Ok(uri)
}

/// Copy an asset into the debug sync folder (`.tungsten_debug/`).
pub fn copy_to_debug(ctx: &mut SyncContext, rel: &str, bytes: &[u8]) -> Result<()> {
    if let Some(ds) = &ctx.debug_sync {
        ds.copy_asset(rel, bytes)?;
        crate::utils::trace::mark_first_write();
    }
    Ok(())
}

/// Save finished uploads right away, so an interrupted sync doesn't upload
/// them again. The save at the end of the run retries and counts failures.
pub fn save_uploads(ctx: &mut SyncContext) {
    if let Err(e) = ctx.lockfile.save() {
        clear_progress_line();
        log!(warn, "Failed to save lockfile: {}", e);
    }
}

/// A fully-prepared asset ready for the target dispatch step. Each sync mode
/// (`individual`, `raw`) is only responsible for building these; the unified
/// dispatcher below handles dry-run, cache checks, Studio/Debug copies and
/// cloud uploads identically for every mode.
pub struct PendingAsset {
    pub name: String,
    pub path: PathBuf,
    pub bytes: Bytes,
    /// sha256 of the raw source bytes (pre-processing).
    pub source_hash: String,
    /// sha256 of the processed/uploaded bytes.
    pub hash: String,
    pub kind: AssetKind,
    pub display_name: String,
    pub description: String,
    /// Cloud asset-type override sent to the API (None lets it derive from kind).
    pub asset_type_override: Option<String>,
    /// Cloud upload file name. Defaults to `path.file_name()` — set this when
    /// the uploaded bytes are a derived artifact (e.g. an audio file transcoded
    /// from WAV to OGG) whose name differs from the source on disk.
    pub upload_name: Option<String>,
    /// Studio copy destination relative path (unused when `studio_needs_upload`).
    pub studio_rel: String,
    /// Debug copy destination relative path.
    pub debug_rel: String,
    /// Models/animations cannot be copied to Studio without a prior upload;
    /// dispatch resolves the cached `rbxassetid` URI instead.
    pub studio_needs_upload: bool,
}

/// A finished cloud upload: what the lockfile and codegen need to record it.
pub struct UploadedAsset {
    name: String,
    mime: &'static str,
    source_hash: String,
    hash: String,
    id: u64,
}

/// Spawn a concurrent cloud upload task for a prepared asset.
///
/// The task resolves to an [`UploadedAsset`] so the caller can update the
/// lockfile and push a codegen entry once the upload completes. `Bytes` clone
/// is a reference-count bump, so the payload is not copied for the task.
pub fn spawn_cloud_upload(
    phase: &mut DispatchPhase<'_, '_>,
    asset: &PendingAsset,
    client: &Arc<RobloxClient>,
) {
    let file_name = match &asset.upload_name {
        Some(name) => name.clone(),
        None => asset
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    };
    let client = client.clone();
    let creator = phase.ctx.creator.clone();
    let semaphore = phase.ctx.semaphore.clone();
    let display_name = asset.display_name.clone();
    let description = asset.description.clone();
    let bytes = asset.bytes.clone();
    let kind = asset.kind;
    let asset_type_override = asset.asset_type_override.clone();
    let name = asset.name.clone();
    let source_hash = asset.source_hash.clone();
    let hash = asset.hash.clone();
    phase.upload_tasks.spawn(async move {
        let _permit = semaphore.acquire_owned().await;
        let id = client
            .upload(UploadParams {
                file_name,
                display_name,
                description,
                data: bytes,
                kind,
                asset_type_override,
                creator,
            })
            .await
            .with_context(|| format!("Failed to upload \"{}\"", name))?;
        Ok(UploadedAsset {
            name,
            mime: kind.mime(),
            source_hash,
            hash,
            id,
        })
    });
}

/// Drain an upload `JoinSet`, updating the lockfile, progress bar and codegen
/// entries. Failures are counted on `phase.ctx.errors`. Ends the phase by
/// reporting its outdated assets.
pub async fn collect_upload_results(
    phase: &mut DispatchPhase<'_, '_>,
    codegen_entries: &mut Vec<CodegenEntry>,
) {
    let mut completed = 0usize;
    while let Some(res) = phase.upload_tasks.join_next().await {
        completed += 1;
        match res {
            Ok(Ok(asset)) => {
                let ctx = &mut phase.ctx;
                let input = ctx.input_name;
                ctx.lockfile.upsert_plain(
                    input,
                    &asset.name,
                    asset.mime,
                    &asset.source_hash,
                    &asset.hash,
                    asset.id,
                );
                save_uploads(ctx);
                progress(
                    "Uploading",
                    phase.dispatched + completed,
                    phase.total,
                    &asset.name,
                );
                codegen_entries.push(CodegenEntry::asset_id(asset.name, asset.id));
            }
            Ok(Err(e)) => {
                clear_progress_line();
                log!(warn, "{}", e);
                phase.ctx.errors += 1;
            }
            Err(e) => {
                clear_progress_line();
                log!(warn, "Upload task panicked: {}", e);
                phase.ctx.errors += 1;
            }
        }
    }

    if !phase.outdated.is_empty() {
        phase.outdated.sort_unstable();
        clear_progress_line();
        log!(
            warn,
            "{} asset(s) in \"{}\" were uploaded with different processing settings and keep their old version: {}\n  \
             To upload one again, delete its `id` line from tungsten.lock",
            phase.outdated.len(),
            phase.ctx.input_name,
            phase.outdated.join(", ")
        );
    }
}

/// Centralized target dispatch for a single prepared asset: handles dry-run,
/// Studio/Debug copies, lockfile cache hits and cloud upload spawning. Pushes
/// the resulting codegen entry (or, for cloud uploads, defers it until the
/// upload completes and `collect_upload_results` runs).
///
/// Only the cloud target writes to the lockfile, and only once an asset has an
/// ID for its current source.
pub fn dispatch_asset(
    asset: PendingAsset,
    phase: &mut DispatchPhase<'_, '_>,
    codegen_entries: &mut Vec<CodegenEntry>,
) {
    if phase.ctx.dry_run {
        phase.dispatched += 1;
        progress(
            "Uploading",
            phase.dispatched,
            phase.total,
            asset.name.as_str(),
        );
        codegen_entries.push(CodegenEntry::asset_id(asset.name, 0));
        return;
    }

    match phase.ctx.target {
        Target::Studio => {
            phase.dispatched += 1;

            if asset.studio_needs_upload {
                // Models and Animations cannot be synced to Studio without
                // having been uploaded first.
                let entry = phase.ctx.lockfile.entry(phase.ctx.input_name, &asset.name);
                let uri = match entry.and_then(|e| e.id) {
                    Some(id) => {
                        if entry.is_some_and(|e| e.source_hash != asset.source_hash) {
                            clear_progress_line();
                            log!(
                                warn,
                                "\"{}\" changed since it was uploaded, so Studio will show the old version until you run `tungsten sync cloud`",
                                asset.name
                            );
                        }
                        format!("rbxassetid://{id}")
                    }
                    None => {
                        clear_progress_line();
                        log!(
                            warn,
                            "Models and Animations cannot be synced to Studio without having been uploaded first: \"{}\"",
                            asset.name
                        );
                        phase.ctx.errors += 1;
                        return;
                    }
                };
                progress(
                    "Copying",
                    phase.dispatched,
                    phase.total,
                    asset.name.as_str(),
                );
                codegen_entries.push(CodegenEntry::asset(asset.name, codegen::AssetRef::Uri(uri)));
                return;
            }

            let uri = match copy_to_studio(phase.ctx, &asset.studio_rel, &asset.hash, &asset.bytes)
            {
                Ok(u) => u,
                Err(e) => {
                    clear_progress_line();
                    log!(warn, "Studio copy failed for \"{}\": {}", asset.name, e);
                    phase.ctx.errors += 1;
                    return;
                }
            };
            progress(
                "Copying",
                phase.dispatched,
                phase.total,
                asset.name.as_str(),
            );
            codegen_entries.push(CodegenEntry::asset(asset.name, codegen::AssetRef::Uri(uri)));
        }
        Target::Debug => {
            phase.dispatched += 1;

            if let Err(e) = copy_to_debug(phase.ctx, &asset.debug_rel, &asset.bytes) {
                clear_progress_line();
                log!(warn, "Debug copy failed for \"{}\": {}", asset.name, e);
                phase.ctx.errors += 1;
                return;
            }
            let fallback = phase
                .ctx
                .lockfile
                .entry(phase.ctx.input_name, &asset.name)
                .and_then(|e| e.id)
                .unwrap_or(0);
            progress(
                "Copying",
                phase.dispatched,
                phase.total,
                asset.name.as_str(),
            );
            codegen_entries.push(CodegenEntry::asset_id(asset.name, fallback));
        }
        Target::Cloud => {
            let cached_id = phase.ctx.lockfile.cached_plain_id(
                phase.ctx.input_name,
                &asset.name,
                &asset.source_hash,
            );
            if let Some(cached_id) = cached_id {
                // The stored hash stays that of the uploaded version, so this
                // is reported on every sync until the asset is uploaded again.
                let uploaded = phase.ctx.lockfile.entry(phase.ctx.input_name, &asset.name);
                if uploaded.is_some_and(|e| e.hash.as_deref() != Some(asset.hash.as_str())) {
                    phase.outdated.push(asset.name.clone());
                }
                clear_progress_line();
                log!(
                    debug,
                    "{}: unchanged, skipping (cached asset {})",
                    asset.name,
                    cached_id
                );
                phase.dispatched += 1;
                progress(
                    "Uploading",
                    phase.dispatched,
                    phase.total,
                    asset.name.as_str(),
                );
                codegen_entries.push(CodegenEntry::asset_id(asset.name, cached_id));
                return;
            }
            let client = match &phase.ctx.client {
                Some(c) => c.clone(),
                None => {
                    codegen_entries.push(CodegenEntry::asset_id(asset.name, 0));
                    return;
                }
            };
            spawn_cloud_upload(phase, &asset, &client);
        }
    }
}

// Tests

#[cfg(test)]
/// Build a `SyncContext` with the minimal setup for unit tests: no clients,
/// a debug-sized semaphore, and default "flat" codegen settings. Tests can
/// override `debug_sync`/`studio_sync`/`client` after construction.
pub fn test_context<'a>(
    input_name: &'a str,
    target: Target,
    dry_run: bool,
    lockfile: &'a mut Lockfile,
) -> SyncContext<'a> {
    use crate::api::sync::roblox::UserCreator;
    SyncContext {
        input_name,
        base_path: "",
        output_path: "",
        target,
        dry_run,
        creator: Creator::User(UserCreator {
            user_id: "0".to_string(),
        }),
        client: None,
        studio_sync: None,
        debug_sync: None,
        lockfile,
        semaphore: Arc::new(Semaphore::new(4)),
        codegen: ResolvedCodegen {
            style: "flat".to_string(),
            strip_extension: true,
            ts_declaration: false,
            strip_whitespace: false,
        },
        asset_type_override: None,
        errors: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::assets::asset::ImageFormat;

    fn icon(source_hash: &str) -> PendingAsset {
        PendingAsset {
            name: "icon".into(),
            path: "icon.png".into(),
            bytes: Bytes::from_static(b"png"),
            source_hash: source_hash.into(),
            hash: format!("processed-{source_hash}"),
            kind: AssetKind::Image(ImageFormat::Png),
            display_name: "icon".into(),
            description: String::new(),
            asset_type_override: None,
            upload_name: None,
            studio_rel: "icon.png".into(),
            debug_rel: "icon.png".into(),
            studio_needs_upload: false,
        }
    }

    /// Dispatches `asset` against a lockfile where `icon` was uploaded from
    /// source "old" as ID 111. Returns the lockfile and the generated ref.
    fn dispatch(target: Target, asset: PendingAsset) -> (Lockfile, codegen::AssetRef) {
        let mut lockfile = Lockfile::default();
        lockfile.upsert_plain("icons", "icon", "image/png", "old", "processed-old", 111);
        let mut entries = Vec::new();
        let mut ctx = test_context("icons", target, false, &mut lockfile);
        dispatch_asset(asset, &mut DispatchPhase::new(&mut ctx, 1), &mut entries);
        (lockfile, entries.remove(0).asset_ref)
    }

    #[test]
    fn unchanged_asset_reuses_its_cloud_id() {
        let (_, asset_ref) = dispatch(Target::Cloud, icon("old"));
        assert_eq!(asset_ref, codegen::AssetRef::Id(111));
    }

    /// Changed settings keep the ID, but are reported on every sync.
    #[test]
    fn reprocessed_asset_keeps_its_id_and_is_reported() {
        let mut lockfile = Lockfile::default();
        lockfile.upsert_plain("icons", "icon", "image/png", "old", "other settings", 111);
        lockfile.upsert_plain("icons", "same", "image/png", "old", "processed-old", 112);
        let mut ctx = test_context("icons", Target::Cloud, false, &mut lockfile);
        for _ in 0..2 {
            let mut entries = Vec::new();
            let mut phase = DispatchPhase::new(&mut ctx, 2);
            dispatch_asset(icon("old"), &mut phase, &mut entries);
            let same = PendingAsset {
                name: "same".into(),
                ..icon("old")
            };
            dispatch_asset(same, &mut phase, &mut entries);
            assert_eq!(phase.outdated, ["icon"]);
            assert_eq!(entries[0].asset_ref, codegen::AssetRef::Id(111));
        }
    }

    /// Regression: the new hash used to be stored before the cache check, so
    /// edited assets were never uploaded again. Without a client, an asset
    /// that needs uploading resolves to 0.
    #[test]
    fn edited_asset_is_uploaded_again() {
        let (lockfile, asset_ref) = dispatch(Target::Cloud, icon("new"));
        assert_eq!(asset_ref, codegen::AssetRef::Id(0));
        assert_eq!(lockfile.entry("icons", "icon").unwrap().source_hash, "old");
    }

    #[test]
    fn local_targets_leave_the_lockfile_alone() {
        for target in [Target::Studio, Target::Debug] {
            let (lockfile, _) = dispatch(target, icon("new"));
            let entry = lockfile.entry("icons", "icon").unwrap();
            assert_eq!(entry.source_hash, "old");
            assert_eq!(entry.hash.as_deref(), Some("processed-old"));
        }
    }

    /// Regression: the lockfile used to be saved only after every input, so
    /// interrupting a sync lost the IDs of finished uploads.
    #[test]
    #[serial_test::serial]
    fn finished_uploads_are_saved_right_away() {
        let dir = tempfile::tempdir().unwrap();
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();

        let mut lockfile = Lockfile::default();
        let mut ctx = test_context("icons", Target::Cloud, false, &mut lockfile);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut phase = DispatchPhase::new(&mut ctx, 1);
            phase.upload_tasks.spawn(async {
                Ok(UploadedAsset {
                    name: "icon".into(),
                    mime: "image/png",
                    source_hash: "source".into(),
                    hash: "hash".into(),
                    id: 7,
                })
            });
            collect_upload_results(&mut phase, &mut Vec::new()).await;
        });
        let saved = Lockfile::load();
        std::env::set_current_dir(prev).unwrap();

        assert_eq!(saved.unwrap().entry("icons", "icon").unwrap().id, Some(7));
    }
}
