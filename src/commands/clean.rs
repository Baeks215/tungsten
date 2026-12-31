//! `tungsten clean` — removes Tungsten's asset copies from Studio's content folder.

use anyhow::{Context, Result};

use crate::api::sync::studio::StudioSync;
use crate::log;
use crate::utils::config::Config;

/// Removes this checkout's Studio folder, or every checkout's with `all`.
pub async fn run(config: &Config, all: bool) -> Result<()> {
    let studio = StudioSync::locate(config.studio.as_ref()).await?;
    let path = if all {
        studio.root()
    } else {
        studio.sync_path()
    };

    if !path.exists() {
        log!(info, "Nothing to clean at \"{}\"", path.display());
        return Ok(());
    }
    std::fs::remove_dir_all(path)
        .with_context(|| format!("Failed to remove \"{}\"", path.display()))?;
    log!(success, "Removed \"{}\"", path.display());
    Ok(())
}
