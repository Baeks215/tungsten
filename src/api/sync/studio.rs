//! Studio sync backend: copies assets into Roblox Studio's content folder with `rbxasset://` URIs.
//!
//! Every checkout gets its own folder, `content/.tungsten/<project>_<path hash>/`,
//! so parallel worktrees never touch each other's files.

use anyhow::{Context, Result};
use rbx_install::RobloxStudio;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use crate::core::postsync::lockfile::hash_bytes;
use crate::log;
use crate::utils::config::StudioConfig;

/// Folder under Studio's content folder that holds every checkout's folder.
const ROOT_DIR: &str = ".tungsten";
/// Written on every sync: its modified time is when the checkout last synced,
/// its content is the checkout's path.
const STAMP_FILE: &str = ".last_sync";
/// Folders of checkouts that haven't synced for this long are removed.
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A handle to this checkout's folder in Roblox Studio's content folder.
pub struct StudioSync {
    /// `content/.tungsten`, shared with every other checkout.
    root: PathBuf,
    /// This checkout's folder name, e.g. `my-project_1a2b3c4d`.
    folder: String,
    /// Absolute path to the folder we copy into.
    sync_path: PathBuf,
    /// Directories already ensured to exist, so we skip the `create_dir_all`
    /// syscall for subsequent assets in the same folder.
    created_dirs: Mutex<HashSet<PathBuf>>,
}

impl StudioSync {
    /// Fetches the latest Roblox Studio version from the setup endpoint.
    /// Cached after the first fetch so watch-mode re-syncs don't hit the network
    /// on every cycle.
    async fn fetch_latest_version() -> Result<String> {
        // Static cache: once fetched and stored as Ok, returned directly.
        // On error we don't cache so the next attempt can retry.
        static VERSION: OnceLock<String> = OnceLock::new();
        if let Some(cached) = VERSION.get() {
            return Ok(cached.clone());
        }
        let version = reqwest::get("https://setup.roblox.com/versionQTStudio")
            .await
            .context("Failed to fetch latest Roblox Studio version")?
            .text()
            .await
            .context("Failed to read version response")?
            .trim()
            .to_string();
        let version_clone = version.clone();
        VERSION.set(version_clone).ok();
        Ok(version)
    }

    /// Locate Studio's content folder.
    /// `studio_path` overrides the detected installation; `auto_route_version`
    /// appends the latest version from https://setup.roblox.com/versionQTStudio.
    async fn content_path(config: Option<&StudioConfig>) -> Result<PathBuf> {
        let base_path = match config.and_then(|c| c.studio_path.as_deref()) {
            Some(path) => PathBuf::from(path),
            None => RobloxStudio::locate()
                .context("Could not locate Roblox Studio installation")?
                .content_path()
                .to_path_buf(),
        };
        if !config.is_some_and(|c| c.auto_route_version) {
            return Ok(base_path);
        }

        let version = Self::fetch_latest_version().await?;
        // "Versions" on Windows, "versions" on Linux/Wine.
        let path = base_path.join("Versions").join(&version);
        Ok(if path.exists() {
            path
        } else {
            base_path.join("versions").join(&version)
        })
    }

    /// Resolve this checkout's folder without creating it.
    pub async fn locate(config: Option<&StudioConfig>) -> Result<Self> {
        let content_path = Self::content_path(config).await?;
        let cwd = std::env::current_dir().context("Could not get current directory")?;
        Self::for_checkout(&content_path, &cwd)
    }

    fn for_checkout(content_path: &Path, checkout: &Path) -> Result<Self> {
        let root = content_path.join(ROOT_DIR);
        let folder = checkout_folder(checkout)?;
        Ok(Self {
            sync_path: root.join(&folder),
            root,
            folder,
            created_dirs: Mutex::new(HashSet::new()),
        })
    }

    /// Create this checkout's folder and record that it is in use.
    pub fn prepare(&self) -> Result<()> {
        fs::create_dir_all(&self.sync_path).with_context(|| {
            format!(
                "Failed to create Studio sync folder \"{}\"",
                self.sync_path.display()
            )
        })?;
        let checkout = std::env::current_dir().unwrap_or_default();
        let stamp = self.sync_path.join(STAMP_FILE);
        fs::write(&stamp, checkout.to_string_lossy().as_bytes())
            .with_context(|| format!("Failed to write \"{}\"", stamp.display()))
    }

    /// Copy an asset into this checkout's folder. `relative_path` must come
    /// from [`hashed_path`], so a file that already exists is up to date.
    ///
    /// Returns the `rbxasset://` URI that scripts should use to reference it.
    pub fn copy_asset(&self, relative_path: &str, data: &[u8]) -> Result<String> {
        // Build the target path by pushing each component, avoiding the
        // intermediate String allocation a separator replace would need.
        let mut target_path = self.sync_path.clone();
        for part in relative_path.split('/') {
            target_path.push(part);
        }
        let uri = format!("rbxasset://{ROOT_DIR}/{}/{relative_path}", self.folder);

        // The length check replaces a copy that was cut short.
        if fs::metadata(&target_path).is_ok_and(|m| m.is_file() && m.len() == data.len() as u64) {
            return Ok(uri);
        }

        if let Some(parent) = target_path.parent() {
            let mut created = self.created_dirs.lock().unwrap();
            if !created.contains(parent) {
                fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "Failed to create directory for \"{}\"",
                        target_path.display()
                    )
                })?;
                created.insert(parent.to_path_buf());
            }
        }

        fs::write(&target_path, data)
            .with_context(|| format!("Failed to write asset to \"{}\"", target_path.display()))?;

        Ok(uri)
    }

    /// Remove files in this checkout's folder that none of the generated
    /// `modules` refer to. Going by what is on disk keeps the files of inputs
    /// whose module wasn't rewritten, e.g. because nothing matched their path.
    pub fn remove_stale_files(&self, modules: &[String]) {
        let mut keep = HashSet::from([STAMP_FILE.to_string()]);
        for module in modules {
            match fs::read_to_string(module) {
                Ok(content) => keep.extend(self.referenced_files(&content)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    log!(
                        warn,
                        "Skipped Studio cleanup, could not read \"{}\": {}",
                        module,
                        e
                    );
                    return;
                }
            }
        }
        remove_stale_in(&self.sync_path, "", &keep);
    }

    /// Paths of this checkout's files in a generated module, relative to its
    /// folder. Lowercase: Windows keeps the old casing when a file is
    /// rewritten under a new one, so they are compared case-insensitively.
    fn referenced_files(&self, module: &str) -> Vec<String> {
        let prefix = format!("\"rbxasset://{ROOT_DIR}/{}/", self.folder);
        module
            .split(&prefix)
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .map(str::to_lowercase)
            .collect()
    }

    /// Remove the folders of other checkouts that haven't synced for 7 days.
    /// Folders without a stamp file are left alone.
    pub fn remove_expired_checkouts(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path == self.sync_path {
                continue;
            }
            let expired = fs::metadata(path.join(STAMP_FILE))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|synced| SystemTime::now().duration_since(synced).ok())
                .is_some_and(|age| age > MAX_AGE);
            if !expired {
                continue;
            }
            match fs::remove_dir_all(&path) {
                Ok(()) => log!(debug, "Removed unused Studio folder {}", path.display()),
                Err(e) => log!(
                    warn,
                    "Failed to remove unused Studio folder \"{}\": {}",
                    path.display(),
                    e
                ),
            }
        }
    }

    /// `content/.tungsten`, which holds every checkout's folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn sync_path(&self) -> &Path {
        &self.sync_path
    }
}

/// `<project>_<hash of the checkout's full path>`.
fn checkout_folder(checkout: &Path) -> Result<String> {
    // Canonical, so the same checkout always hashes the same however it was
    // reached (casing, symlinks).
    let path = checkout
        .canonicalize()
        .with_context(|| format!("Could not resolve \"{}\"", checkout.display()))?;
    let project = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("Could not determine project name from current directory")?
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let hash = hash_bytes(path.to_string_lossy().as_bytes());
    Ok(format!("{project}_{}", &hash[..8]))
}

/// Put an asset's hash in its file name: `icons/arrow.png` becomes
/// `icons/arrow.3fb33af75c.png`. Studio caches assets by path, so an edited
/// asset needs a new one to show up.
pub fn hashed_path(relative_path: &str, hash: &str) -> String {
    let path = relative_path.replace('\\', "/");
    let hash = &hash[..hash.len().min(10)];
    let name_start = path.rfind('/').map_or(0, |i| i + 1);
    match path[name_start..].rfind('.') {
        Some(dot) => {
            let (stem, ext) = path.split_at(name_start + dot);
            format!("{stem}.{hash}{ext}")
        }
        None => format!("{path}.{hash}"),
    }
}

/// Recursive part of [`StudioSync::remove_stale_files`]. `prefix` is `dir`'s
/// path relative to the sync folder, ending in `/` unless empty.
fn remove_stale_in(dir: &Path, prefix: &str, keep: &HashSet<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            log!(warn, "Failed to read \"{}\": {}", dir.display(), e);
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_stale_in(&path, &format!("{rel}/"), keep);
            // Only succeeds once the folder is empty.
            let _ = fs::remove_dir(&path);
        } else if !keep.contains(&rel.to_lowercase())
            && let Err(e) = fs::remove_file(&path)
        {
            log!(
                warn,
                "Failed to remove stale Studio file \"{}\": {}",
                path.display(),
                e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(content: &Path, parent: &str) -> StudioSync {
        let dir = content.join(parent).join("My Game");
        fs::create_dir_all(&dir).unwrap();
        let sync = StudioSync::for_checkout(content, &dir).unwrap();
        sync.prepare().unwrap();
        sync
    }

    fn set_age(sync: &StudioSync, age: Duration) {
        fs::File::options()
            .write(true)
            .open(sync.sync_path.join(STAMP_FILE))
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    #[test]
    fn hash_goes_before_the_extension() {
        let hash = "0123456789abcdef";
        assert_eq!(hashed_path("a.b\\c.png", hash), "a.b/c.0123456789.png");
        assert_eq!(hashed_path("a.b/c", hash), "a.b/c.0123456789");
        assert_eq!(hashed_path("c@2x.png", hash), "c@2x.0123456789.png");
    }

    #[test]
    fn checkouts_with_the_same_name_get_their_own_folder() {
        let content = tempfile::tempdir().unwrap();
        let a = checkout(content.path(), "a");
        let b = checkout(content.path(), "b");
        assert!(a.folder.starts_with("my-game_"));
        assert_ne!(a.folder, b.folder);
        assert_eq!(a.folder, checkout(content.path(), "a").folder);

        let uri = a.copy_asset("icons/x.123.png", b"a").unwrap();
        assert_eq!(
            uri,
            format!("rbxasset://.tungsten/{}/icons/x.123.png", a.folder)
        );
        b.remove_stale_files(&[]);
        assert!(a.sync_path.join("icons/x.123.png").exists());
    }

    #[test]
    fn incomplete_copy_is_replaced() {
        let content = tempfile::tempdir().unwrap();
        let sync = checkout(content.path(), "a");
        fs::write(sync.sync_path.join("x.png"), b"da").unwrap();
        sync.copy_asset("x.png", b"data").unwrap();
        assert_eq!(fs::read(sync.sync_path.join("x.png")).unwrap(), b"data");
    }

    #[test]
    fn stale_files_are_removed_from_subfolders() {
        let content = tempfile::tempdir().unwrap();
        let sync = checkout(content.path(), "a");
        for path in ["keep/Icon.png", "keep/old.png", "gone/old.png"] {
            sync.copy_asset(path, b"x").unwrap();
        }
        let uri = sync.copy_asset("keep/icon.png", b"x").unwrap();
        let module = content.path().join("icons.luau");
        fs::write(&module, format!("return {{ icon = \"{uri}\" }}")).unwrap();
        sync.remove_stale_files(&[
            module.to_string_lossy().into_owned(),
            "not generated yet.luau".to_string(),
        ]);

        assert!(sync.sync_path.join("keep/icon.png").exists());
        assert!(!sync.sync_path.join("keep/old.png").exists());
        assert!(!sync.sync_path.join("gone").exists());
        assert!(sync.sync_path.join(STAMP_FILE).exists());
    }

    #[test]
    fn only_expired_checkouts_are_removed() {
        let content = tempfile::tempdir().unwrap();
        let current = checkout(content.path(), "current");
        let recent = checkout(content.path(), "recent");
        let expired = checkout(content.path(), "expired");
        let unknown = current.root.join("unknown");
        fs::create_dir(&unknown).unwrap();
        set_age(&current, MAX_AGE * 2);
        set_age(&recent, MAX_AGE / 2);
        set_age(&expired, MAX_AGE * 2);

        current.remove_expired_checkouts();

        assert!(current.sync_path.exists());
        assert!(recent.sync_path.exists());
        assert!(unknown.exists());
        assert!(!expired.sync_path.exists());
    }
}
