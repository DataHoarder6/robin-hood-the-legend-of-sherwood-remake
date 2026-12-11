//! Atomic publication for small native user archives, not server deployment data.
//!
//! An error before replacement leaves the previous archive untouched. An error
//! after replacement means the new archive is visible but durability is unknown.
//! In either case callers must retain their desired snapshot and may retry it;
//! this helper never marks application state clean or rolls back a published file.
//! Unix synchronizes the containing directory and, when publication creates
//! missing ancestors, the owner of each new directory as it is created.
//! Other native platforms provide atomic replacement and file synchronization,
//! without a directory durability guarantee. This is not a multi-file
//! transaction or a concurrent-writer lock.

use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PublicationStage {
    Prepare,
    Write,
    SyncFile,
    Replace,
    SyncDirectory,
}

/// Available by downcasting the inner error of the returned `io::Error`.
#[derive(Debug, Serialize, Deserialize)]
pub struct PublicationFailure {
    pub stage: PublicationStage,
    pub detail: String,
}

impl PublicationFailure {
    pub fn published(&self) -> bool {
        self.stage == PublicationStage::SyncDirectory
    }
}

impl std::fmt::Display for PublicationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "archive {:?} failed (published={}): {}",
            self.stage,
            self.published(),
            self.detail
        )
    }
}

impl std::error::Error for PublicationFailure {}

fn failure(stage: PublicationStage, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        PublicationFailure {
            stage,
            detail: error.to_string(),
        },
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Create `parent` and every missing ancestor, fsyncing the owner of each
/// newly created directory in it, shallowest first, before descending
/// through that entry — so the whole new chain is durable before anything
/// is written through it. The chain is anchored at the deepest
/// pre-existing ancestor: no directory above it is touched, and the
/// deepest new directory's own entry is covered by the rename stage's
/// directory sync. `sync` is the fsync operation; tests inject failures
/// through it. Off Unix this is plain `create_dir_all`.
#[cfg(not(target_arch = "wasm32"))]
fn create_and_sync_ancestors(
    parent: &Path,
    sync: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut missing: Vec<&Path> = Vec::new();
        let mut current = Some(parent);
        while let Some(dir) = current {
            match fs::metadata(dir) {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    missing.push(dir);
                    current = dir.parent().filter(|p| !p.as_os_str().is_empty());
                }
                Err(error) => return Err(error),
            }
        }
        // `missing` is deepest-first; create shallowest-first. A level a
        // concurrent creator already made is not an error.
        for dir in missing.iter().rev() {
            if let Err(error) = fs::create_dir(dir) {
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            let owner = dir
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            sync(owner)?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = &sync;
        fs::create_dir_all(parent)
    }
}

/// Atomically publish an already encoded archive using the same durability and
/// failure-stage contract as [`write_json`].
pub fn write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    publish(
        path,
        PublicationOptions::default(),
        |file| file.write_all(bytes),
        |_| Ok(()),
    )
}

/// Publish a complete new archive without replacing any existing destination.
pub fn write_new_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    publish(
        path,
        PublicationOptions {
            mode: PublicationMode::CreateNew,
            ..PublicationOptions::default()
        },
        |file| file.write_all(bytes),
        |_| Ok(()),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PublicationMode {
    Replace,
    CreateNew,
}

/// Staging name of the default replaceable user archive.
pub const DEFAULT_STAGING_PREFIX: &str = ".robin-user-store-staging-";

/// Staging choices for stores with their own on-disk conventions. Every
/// publication still goes through the same staged write, file sync, atomic
/// rename and directory sync.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PublicationOptions<'a> {
    pub mode: PublicationMode,
    /// Same-directory staging file name prefix. Some directories recognise
    /// their own prefix when sweeping interrupted publications on restart.
    pub staging_prefix: &'a str,
    pub staging_suffix: &'a str,
    /// Restrict the staged file to owner read/write (`0o600` on Unix) before
    /// anything is written, so the published file never carries wider bits.
    pub private: bool,
}

impl Default for PublicationOptions<'_> {
    fn default() -> Self {
        Self {
            mode: PublicationMode::Replace,
            staging_prefix: DEFAULT_STAGING_PREFIX,
            staging_suffix: "",
            private: false,
        }
    }
}

pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    publish(
        path,
        PublicationOptions::default(),
        |file| serde_json::to_writer_pretty(file, value).map_err(io::Error::other),
        |_| Ok(()),
    )
}

/// Stream `input` into the staged file and publish it with explicit options.
/// `before` runs ahead of every stage and may veto it: stores use it to
/// re-validate the destination immediately before the rename, tests use it
/// for fault injection.
pub fn publish_reader(
    path: &Path,
    options: PublicationOptions<'_>,
    mut input: impl io::Read,
    before: impl FnMut(PublicationStage) -> io::Result<()>,
) -> io::Result<()> {
    publish(
        path,
        options,
        |file| io::copy(&mut input, file).map(|_| ()),
        before,
    )
}

/// Owner-only permission bits for private stores; a no-op off Unix.
pub(crate) fn restrict_to_owner(file: &fs::File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
    Ok(())
}

fn publish(
    path: &Path,
    options: PublicationOptions<'_>,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    mut before: impl FnMut(PublicationStage) -> io::Result<()>,
) -> io::Result<()> {
    use PublicationStage::*;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    before(Prepare).map_err(|error| failure(Prepare, error))?;
    #[cfg(not(target_arch = "wasm32"))]
    create_and_sync_ancestors(parent, sync_directory).map_err(|error| failure(Prepare, error))?;
    #[cfg(target_arch = "wasm32")]
    fs::create_dir_all(parent).map_err(|error| failure(Prepare, error))?;
    let mut temporary = tempfile::Builder::new()
        .prefix(options.staging_prefix)
        .suffix(options.staging_suffix)
        .tempfile_in(parent)
        .map_err(|error| failure(Prepare, error))?;
    if options.private {
        restrict_to_owner(temporary.as_file()).map_err(|error| failure(Prepare, error))?;
    }
    before(Write)
        .and_then(|()| write(temporary.as_file_mut()))
        .map_err(|error| failure(Write, error))?;
    before(SyncFile).map_err(|error| failure(SyncFile, error))?;
    // The browser (emscripten MEMFS/IDBFS) filesystem has no durable fsync;
    // wasm persistence is flushed by the host, matching the previous
    // `save_file::atomic_write` behaviour.
    #[cfg(not(target_arch = "wasm32"))]
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| failure(SyncFile, error))?;
    before(Replace).map_err(|error| failure(Replace, error))?;
    let published = match options.mode {
        PublicationMode::Replace => temporary.persist(path),
        PublicationMode::CreateNew => temporary.persist_noclobber(path),
    };
    published.map_err(|error| failure(Replace, error.error))?;
    before(SyncDirectory).map_err(|error| failure(SyncDirectory, error))?;
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    sync_directory(parent).map_err(|error| failure(SyncDirectory, error))?;
    Ok(())
}

#[cfg(test)]
mod tests;
