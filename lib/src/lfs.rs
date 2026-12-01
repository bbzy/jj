// Copyright 2026 The kk Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Local Git LFS conversions. Stored Git blobs always remain pointers.

use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::RwLock;

use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use futures::io::AllowStdIo;
use jj_core::lfs_pointer::POINTER_LIMIT;
use tempfile::NamedTempFile;

use crate::backend::TreeValue;
use crate::commit::Commit;
use crate::file_util;
use crate::git::GitSubprocessCallback;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::git_backend::GitBackend;
use crate::git_subprocess::GitSubprocessContext;
use crate::git_subprocess::wait_with_progress;
use crate::lfs_manifest::Manifest;
use crate::matchers::EverythingMatcher;
use crate::matchers::FilesMatcher;
use crate::matchers::Matcher;
use crate::merge::Merge;
use crate::merged_tree::MergedTree;
use crate::merged_tree_builder::MergedTreeBuilder;
use crate::object_id::ObjectId as _;
use crate::ref_name::RemoteName;
use crate::repo::Repo;
use crate::repo_attributes::AttributeSource;
use crate::repo_attributes::DirectoryRules;
use crate::repo_attributes::PathAttributes;
use crate::repo_attributes::RepositoryAttributes;
use crate::repo_path::RepoPath;
use crate::repo_path::RepoPathBuf;
use crate::store::Store;
use crate::tree::TreeMergeExt as _;

#[cfg(test)]
const VERSION: &str = "https://git-lfs.github.com/spec/v1";

pub use jj_core::lfs_pointer::Pointer;

mod gc;
mod push;
mod push_context;
pub use gc::RetainedObjects;
pub(crate) use jj_git_backend::lfs_state as state;
pub use push::PushObjects;
pub use push::PushScanner;

/// The payload cache shared with the external git-lfs client.
#[derive(Clone, Debug)]
pub struct Cache {
    root: PathBuf,
}

impl Cache {
    /// Resolves `lfs.storage` relative to the actual backing Git repository.
    pub fn from_backend(backend: &GitBackend) -> io::Result<Self> {
        let repo = backend.git_repo();
        let storage = repo.config_snapshot().string("lfs.storage");
        let root = match storage {
            Some(value) => backend
                .git_repo_path()
                .join(file_util::path_from_bytes(&value).map_err(io::Error::other)?),
            None => backend.git_repo_path().join("lfs"),
        };
        Ok(Self { root })
    }

    /// Storage dependency used before retiring a containing native repository.
    pub(crate) fn storage_directory(&self) -> &Path {
        &self.root
    }

    /// Returns the git-lfs-compatible sharded path for a payload.
    pub fn object_path(&self, pointer: &Pointer) -> PathBuf {
        let hex = pointer.oid.to_string();
        self.root
            .join("objects")
            .join(&hex[..2])
            .join(&hex[2..4])
            .join(hex)
    }

    /// Opens and verifies a cached payload. Missing payloads remain pointers.
    pub fn open(&self, pointer: &Pointer) -> io::Result<Option<File>> {
        self.open_cancellable(pointer, || Ok(()))
    }

    pub(crate) fn open_cancellable(
        &self,
        pointer: &Pointer,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<Option<File>> {
        check()?;
        if !pointer.can_materialize() {
            return Ok(None);
        }

        let path = self.object_path(pointer);
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if !metadata.is_file() || metadata.len() != pointer.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Invalid LFS object at {}: expected {} bytes",
                    path.display(),
                    pointer.size
                ),
            ));
        }

        let mut file = File::open(&path)?;
        let mut hash = gix::hash::hasher(gix::hash::Kind::Sha256);
        let mut buffer = [0; 65536];
        let mut size = 0;
        loop {
            check()?;
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }

            hash.update(&buffer[..count]);
            size += count as u64;
        }

        if size != pointer.size || hash.try_finalize().map_err(io::Error::other)? != pointer.oid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("LFS object failed SHA-256 verification: {}", path.display()),
            ));
        }

        file.rewind()?;
        Ok(Some(file))
    }

    /// Streams contents into the payload cache and returns the stored pointer.
    /// Existing pointers are preserved byte-for-byte, including unknown keys.
    pub async fn clean(
        &self,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> io::Result<Vec<u8>> {
        let mut prefix = Vec::with_capacity(POINTER_LIMIT as usize);
        contents
            .take(POINTER_LIMIT)
            .read_to_end(&mut prefix)
            .await?;
        if prefix.is_empty() || Pointer::parse(&prefix).is_some() {
            return Ok(prefix);
        }

        let temporary_dir = self.root.join("tmp");
        fs::create_dir_all(&temporary_dir)?;
        let mut temporary = NamedTempFile::new_in(temporary_dir)?;
        let mut hash = gix::hash::hasher(gix::hash::Kind::Sha256);
        hash.update(&prefix);
        temporary.write_all(&prefix)?;
        let mut size = prefix.len() as u64;
        let mut buffer = [0; 65536];
        loop {
            let count = contents.read(&mut buffer).await?;
            if count == 0 {
                break;
            }

            hash.update(&buffer[..count]);
            temporary.write_all(&buffer[..count])?;
            size += count as u64;
        }

        let pointer = Pointer::new(hash.try_finalize().map_err(io::Error::other)?, size);
        let path = self.object_path(&pointer);
        if self.open(&pointer)?.is_some() {
            return Ok(pointer.encode());
        }

        fs::create_dir_all(path.parent().expect("object path has parent shards"))?;
        temporary.as_file_mut().sync_all()?;
        match temporary.persist_noclobber(&path) {
            Ok(_) => {}
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                self.open(&pointer)?;
            }
            Err(err) => return Err(err.error),
        }

        Ok(pointer.encode())
    }

    /// Converts a pointer reader into a verified cached payload reader.
    /// Non-pointer contents and unavailable objects pass through unchanged.
    pub async fn smudge(
        &self,
        mut contents: Pin<Box<dyn AsyncRead + Send>>,
    ) -> io::Result<Pin<Box<dyn AsyncRead + Send>>> {
        let mut prefix = Vec::new();
        (&mut contents)
            .take(POINTER_LIMIT)
            .read_to_end(&mut prefix)
            .await?;
        if let Some(pointer) = Pointer::parse(&prefix)
            && let Some(file) = self.open(&pointer)?
        {
            return Ok(Box::pin(AllowStdIo::new(file)));
        }

        Ok(Box::pin(futures::io::Cursor::new(prefix).chain(contents)))
    }
}

/// Shared attribute and LFS cache state for one working-copy operation.
pub(crate) struct WorkingCopyConversion {
    pub(crate) cache: Cache,
    pub(crate) attributes: Arc<RepositoryAttributes>,
    manifest: Manifest,
    added_files: OnceLock<RwLock<BTreeSet<RepoPathBuf>>>,
    snapshot_manifest: Option<(MergedTree, BTreeSet<RepoPathBuf>, bool)>,
}

impl WorkingCopyConversion {
    pub(crate) fn from_attributes(
        store: &Store,
        attributes: Arc<RepositoryAttributes>,
        manifest: Manifest,
    ) -> io::Result<Self> {
        let cache = Cache::from_backend(get_git_backend(store).map_err(io::Error::other)?)?;
        Ok(Self {
            cache,
            attributes,
            manifest,
            added_files: OnceLock::new(),
            snapshot_manifest: None,
        })
    }

    pub(crate) async fn new(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
        source: AttributeSource,
    ) -> io::Result<Option<Self>> {
        if get_git_backend(store).is_err() {
            return Ok(None);
        }
        let attributes =
            Arc::new(RepositoryAttributes::load(root, tree, source, &EverythingMatcher).await?);
        Self::with_attributes(store, tree, attributes).await
    }

    pub(crate) async fn with_attributes(
        store: &Store,
        tree: &MergedTree,
        attributes: Arc<RepositoryAttributes>,
    ) -> io::Result<Option<Self>> {
        if get_git_backend(store).is_err() {
            return Ok(None);
        }
        let manifest = Manifest::load(tree).await?;
        Ok(Some(Self::from_attributes(store, attributes, manifest)?))
    }

    pub(crate) async fn for_snapshot(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
        attributes: Arc<RepositoryAttributes>,
        preserved: Option<BTreeSet<RepoPathBuf>>,
        rules_unchanged: bool,
    ) -> io::Result<Self> {
        let mut manifest = Manifest::load_worktree(root, tree).await?;
        let mut recorded = Manifest::load(tree).await?;
        manifest.files.append(&mut recorded.files);
        manifest.reconcile(root, tree).await?;
        let reconciled_files = manifest.files.clone();
        // Keep the recorded representation when shared rules are removed,
        // including pointers whose payloads are absent or have become small.
        let empty = BTreeSet::new();
        let preserved = match preserved {
            Some(paths) => Some(paths),
            None => state::policy_paths(tree, b"preserved", &empty)?,
        };
        if let Some(mut paths) = preserved {
            manifest.files.append(&mut paths);
            let mut conversion = Self::from_attributes(store, attributes, manifest)?;
            conversion.snapshot_manifest = Some((tree.clone(), reconciled_files, rules_unchanged));
            return Ok(conversion);
        }
        let previous = Self::new(store, root, tree, AttributeSource::Revision)
            .await?
            .expect("Git attributes require a Git backend");
        let mut preserved = BTreeSet::new();
        for path in state::candidates(tree)?.into_keys() {
            if !previous.matches(&path)? {
                continue;
            }
            // A resolved tree's candidate paths already prove the blob is an
            // empty file or a pointer. Merged sides still need resolution below.
            if tree.tree_ids().is_resolved() {
                preserved.insert(path);
                continue;
            }
            let value = tree.path_value(&path).await.map_err(io::Error::other)?;
            for value in value.adds().flatten() {
                if let TreeValue::File { id, .. } = value
                    && state::small_contents(store, id)?.is_some()
                {
                    preserved.insert(path.clone());
                    break;
                }
            }
        }
        state::remember_policy(tree, b"preserved", &empty, &preserved)?;
        manifest.files.append(&mut preserved);
        let mut conversion = Self::from_attributes(store, attributes, manifest)?;
        conversion.snapshot_manifest = Some((tree.clone(), reconciled_files, rules_unchanged));
        Ok(conversion)
    }

    pub(crate) fn filter(&self, path: &RepoPath) -> io::Result<Option<bool>> {
        Self::filter_with_attributes(path, || self.attributes.at_path(path))
    }

    fn filter_with_attributes(
        path: &RepoPath,
        attributes: impl FnOnce() -> io::Result<PathAttributes>,
    ) -> io::Result<Option<bool>> {
        if crate::lfs_manifest::is_control_file(path) {
            return Ok(Some(false));
        }
        Ok(attributes()?.lfs)
    }

    pub(crate) fn matches(&self, path: &RepoPath) -> io::Result<bool> {
        Ok(self.filter(path)?.unwrap_or_else(|| self.is_recorded(path)))
    }

    pub(crate) fn is_recorded(&self, path: &RepoPath) -> bool {
        self.manifest.files.contains(path)
            || self
                .added_files
                .get()
                .is_some_and(|files| files.read().unwrap().contains(path))
    }

    pub(crate) fn track_file(
        &self,
        path: &RepoPath,
        attributes: PathAttributes,
        size: u64,
        limit: u64,
        is_new_file: bool,
    ) -> (bool, bool) {
        if crate::lfs_manifest::is_control_file(path) {
            return (false, self.is_recorded(path));
        }
        let filter = attributes.lfs;
        let recorded = self.is_recorded(path);
        if filter == Some(false) {
            return (false, recorded);
        }

        let track = filter == Some(true) || (is_new_file && size > limit);
        if track && !recorded {
            self.added_files
                .get_or_init(Default::default)
                .write()
                .unwrap()
                .insert(path.to_owned());
        }

        (recorded || track, recorded)
    }

    pub(crate) async fn into_snapshot_manifest(
        self,
        root: &Path,
        tree: &MergedTree,
        only_ordinary_file_edits: bool,
    ) -> io::Result<Manifest> {
        let mut manifest = self.manifest;
        let added = self.added_files.into_inner();
        if added.is_none()
            && let Some((original, files, rules_unchanged)) = self.snapshot_manifest
            && (original.tree_ids_and_labels() == tree.tree_ids_and_labels()
                || ((rules_unchanged || only_ordinary_file_edits) && files.is_empty()))
        {
            // Unchanged rules cannot create a manifest record if there were no
            // records or new LFS associations before this scan.
            manifest.files = files;
            return Ok(manifest);
        }
        if let Some(files) = added {
            manifest.files.append(&mut files.into_inner().unwrap());
        }
        manifest.reconcile(root, tree).await?;
        Ok(manifest)
    }

    /// Applies explicit ordinary-storage rules even to sparse-excluded pointers.
    pub(crate) async fn restore_ordinary_files(
        &self,
        tree: &MergedTree,
        eol: Option<&crate::eol::EolRules>,
        fallback: &crate::eol::TargetEolStrategy,
    ) -> io::Result<MergedTree> {
        let mut builder = None;
        let mut directory_rules: Option<(RepoPathBuf, Arc<DirectoryRules>)> = None;
        let mut directory_tree = None;
        let mut outcome = gix_attributes::search::Outcome::default();
        let mut bytes = Vec::new();
        let added_files = self
            .added_files
            .get()
            .map(|files| files.read().unwrap().clone())
            .unwrap_or_default();
        for path in self.manifest.files.union(&added_files) {
            let directory = path.parent().unwrap_or(RepoPath::root());
            if directory_rules
                .as_ref()
                .is_none_or(|(current, _)| &**current != directory)
            {
                directory_rules = Some((
                    directory.to_owned(),
                    self.attributes.directory_rules(directory)?,
                ));
                directory_tree = None;
                outcome = gix_attributes::search::Outcome::default();
            }
            let (_, rules) = directory_rules.as_ref().unwrap();
            if !rules.may_disable_lfs() || rules.at_path(path, &mut outcome).lfs != Some(false) {
                continue;
            }
            let path_value;
            let values = if let Some((_, basename)) = path.split() {
                if directory_tree.is_none() {
                    directory_tree = Some(
                        tree.trees()
                            .await
                            .map_err(io::Error::other)?
                            .sub_tree_recursive(directory)
                            .await
                            .map_err(io::Error::other)?,
                    );
                }
                directory_tree
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .map_or_else(Merge::absent, |trees| trees.value(basename))
            } else {
                path_value = tree.path_value(path).await.map_err(io::Error::other)?;
                path_value.map(Option::as_ref)
            };
            let Some(value) = values.as_resolved() else {
                return Err(io::Error::other(format!(
                    "Resolve the LFS conflict at {path:?} before disabling LFS"
                )));
            };
            let Some(TreeValue::File {
                id,
                executable,
                copy_id,
            }) = value
            else {
                continue;
            };

            bytes.clear();
            tree.store()
                .read_file(path, id)
                .await
                .map_err(io::Error::other)?
                .take(POINTER_LIMIT)
                .read_to_end(&mut bytes)
                .await?;
            let Some(pointer) = Pointer::parse(&bytes) else {
                continue;
            };
            let payload = self.cache.open(&pointer)?.ok_or_else(|| {
                io::Error::other(format!(
                    "LFS content for {path:?} is unavailable; fetch it before disabling LFS"
                ))
            })?;
            let contents = AllowStdIo::new(payload);
            let mut ordinary = if let Some(rules) = eol {
                rules.policy(path)?.clean(contents, tree, path).await?
            } else {
                fallback.convert_eol_for_snapshot(contents).await?
            };
            let new_id = tree
                .store()
                .write_file(path, &mut ordinary)
                .await
                .map_err(io::Error::other)?;
            if new_id != *id {
                let restored = Merge::normal(TreeValue::File {
                    id: new_id,
                    executable: *executable,
                    copy_id: copy_id.clone(),
                });
                builder
                    .get_or_insert_with(|| MergedTreeBuilder::new(tree.clone()))
                    .set_or_remove_merge(path.clone(), restored)
                    .map_err(io::Error::other)?;
            }
        }

        match builder {
            Some(builder) => builder.write_tree().await.map_err(io::Error::other),
            None => Ok(tree.clone()),
        }
    }
}

/// An LFS pointer recorded at a path in a revision.
#[derive(Clone, Debug)]
pub struct ListEntry {
    /// Path of the tracked file, including paths outside the sparse working copy.
    pub path: RepoPathBuf,
    /// Content address and size of the recorded payload.
    pub pointer: Pointer,
    /// Whether the cache object path exists. Its contents are not verified.
    pub cached: bool,
    /// Whether the pointer is one of the alternatives in a file conflict.
    pub conflicted: bool,
}

/// Lists recorded LFS pointers using revision attributes.
///
/// Does not read working files, verify cached payloads, or transfer objects.
/// Conflicted paths
/// have one entry per distinct pointer on the added sides of the conflict.
pub async fn list_files(
    store: &Store,
    root: &Path,
    tree: &MergedTree,
) -> io::Result<Vec<ListEntry>> {
    list_files_cancellable(store, root, tree, || Ok(())).await
}

pub(crate) async fn list_files_cancellable(
    store: &Store,
    root: &Path,
    tree: &MergedTree,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<Vec<ListEntry>> {
    check()?;
    get_git_backend(store).map_err(io::Error::other)?;
    let lfs = WorkingCopyConversion::new(store, root, tree, AttributeSource::Revision)
        .await?
        .expect("Git backend was checked above");
    let mut entries = Vec::new();
    let mut tree_entries = tree.entries_matching(&EverythingMatcher);
    let mut directory_context: Option<(
        RepoPathBuf,
        Arc<DirectoryRules>,
        gix_attributes::search::Outcome,
    )> = None;
    while let Some((path, value)) = tree_entries.next().await {
        check()?;
        let value = value.map_err(io::Error::other)?;
        let filter = WorkingCopyConversion::filter_with_attributes(&path, || {
            let directory = path.parent().unwrap_or(RepoPath::root());
            if directory_context
                .as_ref()
                .is_none_or(|(loaded, _, _)| &**loaded != directory)
            {
                directory_context = Some((
                    directory.to_owned(),
                    lfs.attributes.directory_rules(directory)?,
                    gix_attributes::search::Outcome::default(),
                ));
            }
            let (_, rules, outcome) = directory_context.as_mut().unwrap();
            Ok(rules.at_path(&path, outcome))
        })?;
        if !filter.unwrap_or_else(|| lfs.is_recorded(&path)) {
            continue;
        }

        let mut pointers = Vec::new();
        for value in value.adds().flatten() {
            let TreeValue::File { id, .. } = value else {
                continue;
            };
            let reader = store.read_file(&path, id).await.map_err(io::Error::other)?;
            let mut bytes = Vec::new();
            reader.take(POINTER_LIMIT).read_to_end(&mut bytes).await?;
            if let Some(pointer) = Pointer::parse(&bytes)
                && !pointers.contains(&pointer)
            {
                pointers.push(pointer);
            }
        }

        for pointer in pointers {
            entries.push(ListEntry {
                cached: lfs.cache.object_path(&pointer).try_exists()?,
                path: path.clone(),
                pointer,
                conflicted: !value.is_resolved(),
            });
        }
    }

    Ok(entries)
}

/// Removes obsolete generated LFS records after explicit tree edits.
pub async fn reconcile_manifest(root: &Path, tree: &MergedTree) -> io::Result<MergedTree> {
    let mut manifest = Manifest::load(tree).await?;
    manifest.reconcile(root, tree).await?;
    manifest.write_tree(tree).await
}

/// Payload transfers performed by LFS downloads and ordinary pushes.
#[derive(Clone, Copy, Debug)]
pub enum Transfer<'a> {
    /// Download current-revision payloads for the given files, or all if empty.
    Fetch(&'a [RepoPathBuf]),
    /// Upload newly published history between the supplied reference endpoints.
    Push(
        &'a RemoteName,
        &'a str,
        Option<&'a crate::backend::CommitId>,
    ),
}

/// Checks the selected Git history for pointers without requiring git-lfs.
///
/// Uses the same blob-based scope as git-lfs push, stopping at shallow boundaries
/// and never following gitlinks. Large blobs are skipped without reading contents.
pub fn has_push_objects(repo: &dyn Repo, commit: &Commit) -> io::Result<bool> {
    if commit.id() == repo.store().root_commit_id() {
        return Ok(false);
    }
    let backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
    if let Some(value) = state::get(backend, commit.id().as_bytes()) {
        return Ok(value);
    }
    let value = state::discover(backend, commit.id().as_bytes())?;
    state::flush(backend);
    Ok(value)
}

/// Runs git-lfs with the selected revision configuration and shared payload cache.
/// Pushes use a bounded reference view built from kk state; the backing
/// repository references and working files are not changed by the transfer.
pub async fn transfer(
    repo: &dyn Repo,
    root: &Path,
    commit: &Commit,
    operation: Transfer<'_>,
    options: GitSubprocessOptions,
    callback: &mut dyn GitSubprocessCallback,
) -> io::Result<()> {
    if commit.id() == repo.store().root_commit_id()
        && !matches!(operation, Transfer::Fetch(paths) if !paths.is_empty())
    {
        return Ok(());
    }

    let backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
    let git_repo = backend.git_repo();
    let config = git_repo.config_snapshot();
    let remote = match operation {
        Transfer::Fetch(_) => config.string("remote.lfsdefault"),
        Transfer::Push(remote, _, _) => Some(remote.as_str().into()),
    };
    let remote = match remote {
        Some(name) => String::from_utf8(name.into()).map_err(io::Error::other)?,
        None => {
            let remotes =
                crate::git::get_all_remote_names(repo.store()).map_err(io::Error::other)?;
            if remotes.len() == 1 {
                remotes[0].as_str().to_owned()
            } else {
                "origin".to_owned()
            }
        }
    };
    let tree = commit.tree();
    let target = match operation {
        Transfer::Push(_, _, _) => commit.id().hex(),
        Transfer::Fetch(paths) => {
            let lfs =
                WorkingCopyConversion::new(repo.store(), root, &tree, AttributeSource::Revision)
                    .await?
                    .expect("Git backend was checked above");
            let mut manifest = MergedTreeBuilder::new(repo.store().empty_merged_tree());
            let mut count = 0;
            let mut unmatched: BTreeSet<&RepoPath> = paths.iter().map(AsRef::as_ref).collect();
            let files_matcher = FilesMatcher::new(paths);
            let matcher: &dyn Matcher = if paths.is_empty() {
                &EverythingMatcher
            } else {
                &files_matcher
            };
            let mut tree_entries = tree.entries_matching(matcher);
            while let Some((path, value)) = tree_entries.next().await {
                let value = value.map_err(io::Error::other)?;
                let Some(value @ TreeValue::File { .. }) = value.as_normal() else {
                    continue;
                };
                if !lfs.matches(&path)? {
                    continue;
                }

                let TreeValue::File { id, .. } = value else {
                    unreachable!("regular file was matched above");
                };
                let reader = repo
                    .store()
                    .read_file(&path, id)
                    .await
                    .map_err(io::Error::other)?;
                let mut bytes = Vec::new();
                reader.take(POINTER_LIMIT).read_to_end(&mut bytes).await?;
                if Pointer::parse(&bytes).is_some() {
                    unmatched.remove(path.as_ref());
                    manifest.set_or_remove(path, Some(value.clone()));
                    count += 1;
                }
            }

            if let Some(path) = unmatched.first() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "No unconflicted LFS file at {:?} in the recorded current revision",
                        path.as_internal_file_string()
                    ),
                ));
            }
            if count == 0 {
                return Ok(());
            }

            // git-lfs fetch accepts tree IDs. This limits its scan to actual
            // LFS paths without adding a synthetic revision or changing refs.
            manifest
                .write_tree()
                .await
                .map_err(io::Error::other)?
                .tree_ids()
                .as_resolved()
                .expect("manifest contains resolved files")
                .hex()
        }
    };
    let temporary_root = std::env::var_os("TEMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let context_directory = tempfile::Builder::new()
        .prefix("kk-lfs-config-")
        .tempdir_in(temporary_root)?;
    let config_path =
        RepoPath::from_internal_string(".lfsconfig").expect("literal repo path is valid");
    let value = tree
        .path_value(config_path)
        .await
        .map_err(io::Error::other)?;
    let mut lfs_config = Vec::new();
    if let Some(TreeValue::File { id, .. }) = value.as_normal() {
        repo.store()
            .read_file(config_path, id)
            .await
            .map_err(io::Error::other)?
            .read_to_end(&mut lfs_config)
            .await?;
    } else if !value.is_resolved() {
        return Err(io::Error::other(
            "Resolve the .lfsconfig conflict before transferring LFS objects",
        ));
    }

    fs::write(context_directory.path().join(".lfsconfig"), lfs_config)?;
    let context = GitSubprocessContext::from_git_backend(backend, options);
    let context = if let Transfer::Push(_, _, before) = operation {
        push_context::prepare(
            &context,
            backend,
            context_directory.path(),
            before,
            repo,
            RemoteName::new(&remote),
        )?
    } else {
        context
    };
    let mut command = context.create_command();
    command
        .arg("--work-tree")
        .arg(context_directory.path())
        .args(["-c", "core.bare=false", "-c", "lfs.fetchrecentalways=false"]);
    if matches!(operation, Transfer::Push(_, _, _)) {
        command.args(["-c", "lfs.allowincompletepush=false"]);
    }
    match operation {
        Transfer::Fetch(paths) => {
            command.args(["lfs", "fetch"]);
            if !paths.is_empty() {
                // The manifest already contains exactly the requested files.
                command.args(["--include=", "--exclude="]);
            }
            command.args([&remote, &target]);
        }
        Transfer::Push(_, _, _) => {
            command.args(["lfs", "pre-push", &remote]);
            command.env_remove("GIT_LFS_SKIP_PUSH");
            // Effective original config was materialized in the bounded view.
            command
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    context_directory.path().join("empty-gitconfig"),
                )
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS");
            command.stdin(Stdio::piped());
        }
    }
    command
        .current_dir(context_directory.path())
        .stdout(Stdio::piped());
    let mut child = context.spawn_cmd(command).map_err(io::Error::other)?;
    if let Transfer::Push(_, reference, before) = operation {
        let before = before
            .map(|id| id.hex())
            .unwrap_or_else(|| "0".repeat(target.len()));
        let input = format!("{reference} {target} {reference} {before}\n");
        let result = child
            .stdin
            .take()
            .expect("push stdin is piped")
            .write_all(input.as_bytes());
        if let Err(err) = result {
            drop(child.kill());
            drop(child.wait());
            return Err(err);
        }
    }
    let output = wait_with_progress(child, callback).map_err(io::Error::other)?;
    if !output.status.success() {
        let diagnostic = if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        return Err(io::Error::other(format!(
            "git-lfs failed ({}):\n{}",
            output.status,
            String::from_utf8_lossy(diagnostic)
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use pollster::FutureExt as _;

    use super::*;
    use crate::backend::CopyId;
    use crate::config::StackedConfig;
    use crate::eol::CheckoutEol;
    use crate::eol::EolConversionMode;
    use crate::eol::TargetEolStrategy;
    use crate::settings::UserSettings;

    const ABC_OID: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn unchanged_lfs_updates_preserve_unrelated_merge() -> crate::tests::TestResult {
        for has_manifest in [false, true] {
            let root = crate::tests::new_temp_dir();
            let settings =
                UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None)?;
            let backend_path = root.path().join("store");
            fs::create_dir(&backend_path)?;
            let store = Store::new(
                Box::new(GitBackend::init_internal(
                    &settings.git_backend_settings()?,
                    &backend_path,
                    gix::hash::Kind::Sha1,
                )?),
                crate::signing_factory::signer_from_settings(&settings)?,
                settings.merge_options()?,
            );
            let mut manifest = Manifest::default();
            if has_manifest {
                manifest
                    .files
                    .insert(RepoPathBuf::from_internal_string("asset.bin")?);
            }
            let encoded = manifest.encode()?;
            let file_path = RepoPath::from_internal_string("file")?;
            let make_tree = |contents: &str| -> crate::backend::BackendResult<MergedTree> {
                let mut builder = MergedTreeBuilder::new(store.empty_merged_tree());
                let mut entries = vec![(file_path, contents.as_bytes())];
                if let Some(bytes) = &encoded {
                    entries.push((crate::lfs_manifest::path(), bytes));
                }
                for (path, mut bytes) in entries {
                    let id = store.write_file(path, &mut bytes).block_on()?;
                    builder.set_or_remove(
                        path.to_owned(),
                        Some(TreeValue::File {
                            id,
                            executable: false,
                            copy_id: CopyId::placeholder(),
                        }),
                    );
                }
                builder.write_tree().block_on()
            };
            let tree = MergedTree::merge_no_resolve(Merge::from_removes_adds(
                vec![(make_tree("a\nb\nc\n")?, "base".to_owned())],
                vec![
                    (make_tree("A\nb\nc\n")?, "left".to_owned()),
                    (make_tree("a\nb\nC\n")?, "right".to_owned()),
                ],
            ));
            // This merge can resolve, but an unchanged LFS operation must leave
            // unrelated tree values and their conflict labels alone.
            assert!(tree.clone().resolve().block_on()?.tree_ids().is_resolved());
            let conversion =
                WorkingCopyConversion::new(&store, root.path(), &tree, AttributeSource::Revision)
                    .block_on()?
                    .unwrap();
            let restored = conversion
                .restore_ordinary_files(
                    &tree,
                    None,
                    &TargetEolStrategy::new(EolConversionMode::None, CheckoutEol::Lf),
                )
                .block_on()?;
            assert_eq!(restored.tree_ids_and_labels(), tree.tree_ids_and_labels());
            let written = manifest.write_tree(&tree).block_on()?;
            assert_eq!(written.tree_ids_and_labels(), tree.tree_ids_and_labels());
        }
        Ok(())
    }

    #[test]
    fn pointer_validation_and_extensions() {
        let bytes = format!("version {VERSION}\noid sha256:{ABC_OID}\nsize 3\n");
        let pointer = Pointer::parse(bytes.as_bytes()).unwrap();
        assert_eq!(pointer.size, 3);
        assert_eq!(pointer.encode(), bytes.as_bytes());
        for invalid in [
            bytes.replace("sha256:", "sha1:"),
            bytes.replace("size 3", "size -1"),
            bytes.replace("size 3", "size 18446744073709551616"),
            bytes.replace("oid sha256:", "oid  sha256:"),
            format!("{bytes}size 3\n"),
            bytes.replace(VERSION, "https://example.com/spec/v1"),
        ] {
            assert!(Pointer::parse(invalid.as_bytes()).is_none(), "{invalid}");
        }

        let extended = bytes.replace(
            "oid sha256:",
            &format!("ext-0-transform sha256:{ABC_OID}\nmetadata retained\noid sha256:"),
        );
        let pointer = Pointer::parse(extended.as_bytes()).unwrap();
        assert!(!pointer.can_materialize());
        assert_eq!(pointer.encode(), extended.as_bytes());
        assert!(
            Pointer::parse(
                bytes
                    .replace(VERSION, "https://hawser.github.com/spec/v1")
                    .as_bytes()
            )
            .is_some()
        );
        assert!(
            Pointer::parse(bytes.replace(VERSION, "http://git-media.io/v/2").as_bytes()).is_some()
        );
        assert!(
            Pointer::parse(
                bytes
                    .replace(VERSION, "https://git-lfs.github.com/spec/v1/")
                    .as_bytes()
            )
            .is_none()
        );
    }

    #[test]
    fn cache_hashing_preservation_and_corruption() -> crate::tests::TestResult {
        let directory = crate::tests::new_temp_dir();
        let cache = Cache {
            root: directory.path().join("lfs"),
        };
        let encoded = cache.clean(&mut b"abc".as_slice()).block_on()?;
        let pointer = Pointer::parse(&encoded).unwrap();
        assert_eq!(pointer.oid.to_string(), ABC_OID);
        assert_eq!(
            cache.object_path(&pointer),
            cache.root.join("objects/ba/78").join(ABC_OID)
        );
        assert_eq!(cache.clean(&mut encoded.as_slice()).block_on()?, encoded);
        assert_eq!(cache.clean(&mut b"abc".as_slice()).block_on()?, encoded);
        let mut restored = Vec::new();
        cache
            .smudge(Box::pin(futures::io::Cursor::new(encoded.clone())))
            .block_on()?
            .read_to_end(&mut restored)
            .block_on()?;
        assert_eq!(restored, b"abc");
        let extension = String::from_utf8(encoded.clone())?.replace(
            "oid sha256:",
            &format!("ext-0-transform sha256:{ABC_OID}\noid sha256:"),
        );
        assert_eq!(
            cache.clean(&mut extension.as_bytes()).block_on()?,
            extension.as_bytes()
        );

        fs::write(cache.object_path(&pointer), b"xyz")?;
        assert_eq!(
            cache.open(&pointer).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(cache.clean(&mut b"abc".as_slice()).block_on().is_err());
        fs::remove_file(cache.object_path(&pointer))?;
        let mut missing = Vec::new();
        cache
            .smudge(Box::pin(futures::io::Cursor::new(encoded.clone())))
            .block_on()?
            .read_to_end(&mut missing)
            .block_on()?;
        assert_eq!(missing, encoded);
        assert!(cache.clean(&mut b"".as_slice()).block_on()?.is_empty());
        Ok(())
    }

    #[test]
    fn large_content_is_streamed_without_eol_conversion() -> crate::tests::TestResult {
        let directory = crate::tests::new_temp_dir();
        let cache = Cache {
            root: directory.path().join("lfs"),
        };
        let bytes = b"one\r\ntwo\r\n\0".repeat(100000);
        let encoded = cache.clean(&mut bytes.as_slice()).block_on()?;
        assert!(encoded.len() < POINTER_LIMIT as usize);
        let pointer = Pointer::parse(&encoded).unwrap();
        let mut payload = Vec::new();
        cache.open(&pointer)?.unwrap().read_to_end(&mut payload)?;
        assert_eq!(payload, bytes);
        Ok(())
    }
}
