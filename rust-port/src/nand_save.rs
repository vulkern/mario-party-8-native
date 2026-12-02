// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent NAND data and temporary scratch storage for the mounted title.
//!
//! The caller provides an existing, application-controlled directory. Guest paths
//! are keys in a private snapshot and are never used as host paths. Cooperating
//! instances use a file lock to serialize commits. Other processes must not
//! replace the save directory or its contents while it is in use.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

const MAGIC: &[u8; 8] = b"WIISAVE\x02";
const MAGIC_V1: &[u8; 8] = b"WIISAVE\x01";
const PATH_BYTES: usize = 63;
const NAME_BYTES: usize = 12;
const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const SCRATCH_ROOT: &[u8] = b"/tmp";
const SCRATCH_NAMESPACE: &[u8] = b"/tmp/sys";
const DIRECTORY_TAG: u8 = 0;
const FILE_TAG: u8 = 1;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

type Tree = BTreeMap<Vec<u8>, StoredEntry>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveError {
    InvalidPath,
    NotFound,
    AlreadyExists,
    IsDirectory,
    NotDirectory,
    NoSpace,
    Busy,
    UnsafeHostPath,
    Corrupt,
    Io(io::ErrorKind),
}

impl From<io::Error> for SaveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("invalid title data path"),
            Self::NotFound => f.write_str("save entry does not exist"),
            Self::AlreadyExists => f.write_str("save entry already exists"),
            Self::IsDirectory => f.write_str("save entry is a directory"),
            Self::NotDirectory => f.write_str("save entry is not a directory"),
            Self::NoSpace => f.write_str("title save capacity exceeded"),
            Self::Busy => f.write_str("title save is busy"),
            Self::UnsafeHostPath => f.write_str("unsafe host save path"),
            Self::Corrupt => f.write_str("invalid title save snapshot"),
            Self::Io(kind) => write!(f, "host save I/O failed ({kind})"),
        }
    }
}

impl std::error::Error for SaveError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveMetadata {
    Directory,
    File { len: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SaveAttributes {
    pub(crate) modes: [u8; 3],
    pub(crate) attribute: u8,
}

impl Default for SaveAttributes {
    fn default() -> Self {
        Self {
            modes: [3, 0, 0],
            attribute: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct StoredEntry {
    data: Entry,
    attributes: SaveAttributes,
}

#[derive(Debug, Clone)]
enum Entry {
    Directory,
    File(Vec<u8>),
}

impl Entry {
    fn metadata(&self) -> SaveMetadata {
        match self {
            Self::Directory => SaveMetadata::Directory,
            Self::File(bytes) => SaveMetadata::File { len: bytes.len() },
        }
    }
}

#[derive(Debug)]
pub struct NandSave {
    host_root: PathBuf,
    title_id: u64,
    guest_root: String,
    scratch: Mutex<Tree>,
}

impl NandSave {
    /// Validate and mount a title directory without creating host files.
    pub fn open(root: &Path, title_id: u64) -> Result<Self, SaveError> {
        if !plain_directory(&fs::symlink_metadata(root)?) {
            return Err(SaveError::UnsafeHostPath);
        }
        let store = Self {
            host_root: root.canonicalize()?,
            title_id,
            guest_root: format!("/title/{:08x}/{:08x}/data", title_id >> 32, title_id as u32),
            scratch: Mutex::default(),
        };
        store.snapshot()?;
        Ok(store)
    }

    pub fn root_path(&self) -> &str {
        &self.guest_root
    }

    pub fn title_id(&self) -> u64 {
        self.title_id
    }

    pub fn metadata(&self, path: &[u8]) -> Result<SaveMetadata, SaveError> {
        Ok(self.info(path)?.0)
    }

    pub(crate) fn info(&self, path: &[u8]) -> Result<(SaveMetadata, SaveAttributes), SaveError> {
        let scratch = is_scratch_path(path);
        let path = self.path(path)?;
        if path.is_empty() {
            return Ok((SaveMetadata::Directory, SaveAttributes::default()));
        }
        self.read_tree(scratch, |tree| {
            tree.get(path)
                .map(|entry| (entry.data.metadata(), entry.attributes))
                .ok_or(SaveError::NotFound)
        })
    }

    /// Determine whether a guest path is handled by this title's NAND store.
    pub(crate) fn owns_path(&self, path: &[u8]) -> bool {
        let root = self.root_path().as_bytes();
        path == root || is_descendant(path, root) || is_scratch_path(path)
    }

    /// Count the requested directory and its descendants.
    pub(crate) fn usage(&self, path: &[u8], cluster_size: usize) -> Result<(u32, u32), SaveError> {
        let scratch = is_scratch_path(path);
        let path = self.path(path)?;
        self.read_tree(scratch, |tree| {
            require_directory(tree, path)?;
            let mut inodes = 1;
            let mut clusters = 0;
            for (key, stored) in tree {
                if path.is_empty() || is_descendant(key, path) {
                    inodes += 1;
                    if let Entry::File(data) = &stored.data {
                        clusters += data.len().div_ceil(cluster_size) as u32;
                    }
                }
            }
            Ok((clusters, inodes))
        })
    }

    /// Return immediate child names in byte order.
    pub fn list(&self, path: &[u8]) -> Result<Vec<Vec<u8>>, SaveError> {
        let scratch = is_scratch_path(path);
        let path = self.path(path)?;
        self.read_tree(scratch, |tree| {
            require_directory(tree, path)?;
            Ok(tree
                .keys()
                .filter_map(|key| {
                    let (parent, name) = split_path(key);
                    (parent == path).then(|| name.to_vec())
                })
                .collect())
        })
    }

    /// Read into a caller-provided buffer, returning zero at or past EOF.
    pub fn read(&self, path: &[u8], offset: usize, output: &mut [u8]) -> Result<usize, SaveError> {
        let scratch = is_scratch_path(path);
        let path = self.file_path(path)?;
        self.read_tree(scratch, |tree| {
            let Entry::File(data) = &tree.get(path).ok_or(SaveError::NotFound)?.data else {
                return Err(SaveError::IsDirectory);
            };
            let remaining = data.get(offset..).unwrap_or_default();
            let count = remaining.len().min(output.len());
            output[..count].copy_from_slice(&remaining[..count]);
            Ok(count)
        })
    }

    pub(crate) fn create_file(&self, path: &[u8], attrs: SaveAttributes) -> Result<(), SaveError> {
        if path == SCRATCH_NAMESPACE {
            return Err(SaveError::IsDirectory);
        }
        self.create(path, Entry::File(Vec::new()), attrs)
    }

    pub(crate) fn create_dir(&self, path: &[u8], attrs: SaveAttributes) -> Result<(), SaveError> {
        self.create(path, Entry::Directory, attrs)
    }

    fn create(
        &self,
        path: &[u8],
        data: Entry,
        attributes: SaveAttributes,
    ) -> Result<(), SaveError> {
        let scratch = is_scratch_path(path);
        let path = self.path(path)?;
        if !valid_modes(attributes.modes) {
            return Err(SaveError::InvalidPath);
        }
        if path.is_empty() {
            return Err(SaveError::AlreadyExists);
        }
        self.update_tree(scratch, |tree| {
            require_directory(tree, split_path(path).0)?;
            if tree.contains_key(path) {
                return Err(SaveError::AlreadyExists);
            }
            if tree.len() >= MAX_ENTRIES {
                return Err(SaveError::NoSpace);
            }
            tree.insert(path.to_vec(), StoredEntry { data, attributes });
            Ok(())
        })
    }

    /// Write without truncating the existing tail. Any gap is filled with zeros.
    pub fn write_at(&self, path: &[u8], offset: usize, input: &[u8]) -> Result<usize, SaveError> {
        if input.is_empty() {
            return match self.metadata(path)? {
                SaveMetadata::Directory => Err(SaveError::IsDirectory),
                SaveMetadata::File { .. } => Ok(0),
            };
        }
        let scratch = is_scratch_path(path);
        let path = self.file_path(path)?;
        self.update_tree(scratch, |tree| {
            let all_bytes: usize = if scratch {
                tree.values()
                    .map(|entry| match &entry.data {
                        Entry::Directory => 0,
                        Entry::File(data) => data.len(),
                    })
                    .sum()
            } else {
                0
            };
            let Entry::File(data) = &mut tree.get_mut(path).ok_or(SaveError::NotFound)?.data else {
                return Err(SaveError::IsDirectory);
            };
            let end = offset.checked_add(input.len()).ok_or(SaveError::NoSpace)?;
            if end > MAX_SNAPSHOT_BYTES - all_bytes.saturating_sub(data.len()) {
                return Err(SaveError::NoSpace);
            }
            if data.len() < end {
                data.resize(end, 0);
            }
            data[offset..end].copy_from_slice(input);
            Ok(input.len())
        })
    }

    /// Remove a file or a whole directory subtree. The title root is permanent.
    pub fn remove(&self, path: &[u8]) -> Result<(), SaveError> {
        let scratch = is_scratch_path(path);
        let path = self.child_path(path)?;
        self.update_tree(scratch, |tree| {
            tree.remove(path).ok_or(SaveError::NotFound)?;
            tree.retain(|key, _| !is_descendant(key, path));
            Ok(())
        })
    }

    /// Atomically move a file or subtree, replacing an existing entry of the same kind.
    pub fn rename(&self, from: &[u8], to: &[u8]) -> Result<(), SaveError> {
        let scratch_source = is_scratch_path(from);
        if is_scratch_path(to) {
            return Err(SaveError::InvalidPath);
        }
        let from_full = from;
        let from = self.child_path(from_full)?;
        let to = self.child_path(to)?;
        if scratch_source {
            return self.commit_scratch_file(from, to);
        }
        if from == to {
            return self.metadata(from_full).map(|_| ());
        }
        if is_descendant(to, from) || is_descendant(from, to) {
            return Err(SaveError::InvalidPath);
        }
        self.update(|tree| {
            let source = tree.get(from).ok_or(SaveError::NotFound)?;
            require_directory(tree, split_path(to).0)?;
            if let Some(destination) = tree.get(to) {
                let source_is_dir = matches!(source.data, Entry::Directory);
                let dest_is_dir = matches!(destination.data, Entry::Directory);
                if source_is_dir != dest_is_dir {
                    return Err(if dest_is_dir {
                        SaveError::IsDirectory
                    } else {
                        SaveError::NotDirectory
                    });
                }
            }
            let sources: Vec<_> = tree
                .keys()
                .filter(|key| key.as_slice() == from || is_descendant(key, from))
                .cloned()
                .collect();
            if sources
                .iter()
                .any(|path| to.len() + path.len() - from.len() > self.max_relative())
            {
                return Err(SaveError::InvalidPath);
            }
            tree.retain(|key, _| key.as_slice() != to && !is_descendant(key, to));
            for source in sources {
                let moved = [to, &source[from.len()..]].concat();
                let entry = tree
                    .remove(&source)
                    .expect("source entries were collected from this tree");
                tree.insert(moved, entry);
            }
            Ok(())
        })
    }

    fn path<'a>(&self, full: &'a [u8]) -> Result<&'a [u8], SaveError> {
        if is_scratch_path(full) {
            if full == SCRATCH_ROOT {
                return Ok(&[]);
            }
            let relative = &full[SCRATCH_ROOT.len() + 1..];
            return valid_relative(relative, PATH_BYTES - SCRATCH_ROOT.len() - 1)
                .then_some(relative)
                .ok_or(SaveError::InvalidPath);
        }
        if full == self.guest_root.as_bytes() {
            return Ok(&[]);
        }
        let relative = full
            .strip_prefix(self.guest_root.as_bytes())
            .and_then(|rest| rest.strip_prefix(b"/"))
            .ok_or(SaveError::InvalidPath)?;
        if !valid_relative(relative, self.max_relative()) {
            return Err(SaveError::InvalidPath);
        }
        Ok(relative)
    }

    fn max_relative(&self) -> usize {
        PATH_BYTES - self.guest_root.len() - 1
    }

    fn child_path<'a>(&self, full: &'a [u8]) -> Result<&'a [u8], SaveError> {
        let path = self.path(full)?;
        if path.is_empty() {
            return Err(SaveError::InvalidPath);
        }
        Ok(path)
    }

    fn file_path<'a>(&self, full: &'a [u8]) -> Result<&'a [u8], SaveError> {
        let path = self.path(full)?;
        if path.is_empty() {
            return Err(SaveError::IsDirectory);
        }
        Ok(path)
    }

    fn scratch(&self) -> Result<MutexGuard<'_, Tree>, SaveError> {
        self.scratch.lock().map_err(|_| SaveError::Busy)
    }

    fn read_tree<T>(
        &self,
        scratch: bool,
        read: impl FnOnce(&Tree) -> Result<T, SaveError>,
    ) -> Result<T, SaveError> {
        if scratch {
            let tree = self.scratch()?;
            read(&tree)
        } else {
            read(&self.snapshot()?)
        }
    }

    fn update_tree<T>(
        &self,
        scratch: bool,
        write: impl FnOnce(&mut Tree) -> Result<T, SaveError>,
    ) -> Result<T, SaveError> {
        if scratch {
            let mut tree = self.scratch()?;
            write(&mut tree)
        } else {
            self.update(write)
        }
    }

    fn commit_scratch_file(&self, from: &[u8], to: &[u8]) -> Result<(), SaveError> {
        let mut scratch = self.scratch()?;
        let entry = scratch.get(from).ok_or(SaveError::NotFound)?;
        if matches!(entry.data, Entry::Directory) {
            return Err(SaveError::IsDirectory);
        }
        self.update(|tree| {
            require_directory(tree, split_path(to).0)?;
            if matches!(
                tree.get(to).map(|entry| &entry.data),
                Some(Entry::Directory)
            ) {
                return Err(SaveError::IsDirectory);
            }
            tree.insert(to.to_vec(), entry.clone());
            Ok(())
        })?;
        scratch.remove(from);
        Ok(())
    }

    fn verify_root(&self) -> Result<(), SaveError> {
        if !plain_directory(&fs::symlink_metadata(&self.host_root)?)
            || self.host_root.canonicalize()? != self.host_root
        {
            return Err(SaveError::UnsafeHostPath);
        }
        Ok(())
    }

    fn snapshot_path(&self) -> PathBuf {
        self.host_root
            .join(format!("{:016x}.nand-save", self.title_id))
    }

    fn snapshot(&self) -> Result<Tree, SaveError> {
        self.verify_root()?;
        let path = self.snapshot_path();
        if !check_regular_if_present(&path)? {
            return Ok(Tree::new());
        }
        let file = no_follow_options().read(true).open(path)?;
        let metadata = file.metadata()?;
        if !plain_file(&metadata) {
            return Err(SaveError::UnsafeHostPath);
        }
        if metadata.len() > MAX_SNAPSHOT_BYTES as u64 {
            return Err(SaveError::Corrupt);
        }
        let mut bytes = Vec::new();
        file.take(MAX_SNAPSHOT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        decode(&bytes, self.max_relative())
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut Tree) -> Result<T, SaveError>,
    ) -> Result<T, SaveError> {
        self.verify_root()?;
        let lock_path = self
            .host_root
            .join(format!("{:016x}.nand-save.lock", self.title_id));
        check_regular_if_present(&lock_path)?;
        let lock = no_follow_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        if !plain_file(&lock.metadata()?) {
            return Err(SaveError::UnsafeHostPath);
        }
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => SaveError::Busy,
            TryLockError::Error(error) => error.into(),
        })?;

        let mut tree = self.snapshot()?;
        let result = change(&mut tree)?;
        self.commit(&tree)?;
        Ok(result)
    }

    fn commit(&self, tree: &Tree) -> Result<(), SaveError> {
        let mut size = MAGIC.len() + 4;
        for (path, entry) in tree {
            let payload = match &entry.data {
                Entry::Directory => 0,
                Entry::File(data) => data.len(),
            };
            size += 10 + path.len() + payload;
        }
        if tree.len() > MAX_ENTRIES || size > MAX_SNAPSHOT_BYTES {
            return Err(SaveError::NoSpace);
        }
        let (mut temp, mut file) = TempFile::create(&self.host_root, self.title_id)?;
        file.write_all(MAGIC)?;
        file.write_all(&(tree.len() as u32).to_be_bytes())?;
        for (path, entry) in tree {
            let (tag, data) = match &entry.data {
                Entry::Directory => (DIRECTORY_TAG, &[][..]),
                Entry::File(data) => (FILE_TAG, data.as_slice()),
            };
            file.write_all(&[tag, path.len() as u8])?;
            file.write_all(&(data.len() as u32).to_be_bytes())?;
            file.write_all(&entry.attributes.modes)?;
            file.write_all(&[entry.attributes.attribute])?;
            file.write_all(path)?;
            file.write_all(data)?;
        }
        file.sync_all()?;
        drop(file);

        self.verify_root()?;
        let destination = self.snapshot_path();
        check_regular_if_present(&destination)?;
        fs::rename(&temp.path, destination)?;
        temp.committed = true;
        #[cfg(unix)]
        let _ = File::open(&self.host_root).and_then(|root| root.sync_all());
        Ok(())
    }
}

fn valid_relative(path: &[u8], max_relative: usize) -> bool {
    path.len() <= max_relative
        && path.split(|byte| *byte == b'/').all(|name| {
            !name.is_empty()
                && name.len() <= NAME_BYTES
                && !matches!(name, b"." | b"..")
                && name.iter().all(|b| !b.is_ascii_control() && *b != b'\\')
        })
}

fn split_path(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|byte| *byte == b'/') {
        Some(index) => (&path[..index], &path[index + 1..]),
        None => (&[], path),
    }
}

fn require_directory(tree: &Tree, path: &[u8]) -> Result<(), SaveError> {
    if path.is_empty() {
        return Ok(());
    }
    match tree.get(path).map(|entry| &entry.data) {
        Some(Entry::Directory) => Ok(()),
        Some(Entry::File(_)) => Err(SaveError::NotDirectory),
        None => Err(SaveError::NotFound),
    }
}

fn valid_modes(modes: [u8; 3]) -> bool {
    modes.into_iter().all(|mode| mode <= 3)
}

fn is_descendant(path: &[u8], parent: &[u8]) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with(b"/"))
}

fn is_scratch_path(path: &[u8]) -> bool {
    path == SCRATCH_ROOT || path == SCRATCH_NAMESPACE || is_descendant(path, SCRATCH_NAMESPACE)
}

fn decode(bytes: &[u8], max_relative: usize) -> Result<Tree, SaveError> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(SaveError::Corrupt);
    }
    let (input, has_attributes) = if let Some(input) = bytes.strip_prefix(MAGIC) {
        (input, true)
    } else {
        (
            bytes.strip_prefix(MAGIC_V1).ok_or(SaveError::Corrupt)?,
            false,
        )
    };
    let (count, mut input) = input.split_first_chunk::<4>().ok_or(SaveError::Corrupt)?;
    let count = u32::from_be_bytes(*count) as usize;
    if count > MAX_ENTRIES {
        return Err(SaveError::Corrupt);
    }
    let mut tree = Tree::new();
    for _ in 0..count {
        let (header, rest) = input.split_first_chunk::<6>().ok_or(SaveError::Corrupt)?;
        let (attributes, rest) = if has_attributes {
            let (&[owner, group, other, attribute], rest) =
                rest.split_first_chunk::<4>().ok_or(SaveError::Corrupt)?;
            (
                SaveAttributes {
                    modes: [owner, group, other],
                    attribute,
                },
                rest,
            )
        } else {
            (SaveAttributes::default(), rest)
        };
        let path_size = usize::from(header[1]);
        let size = u32::from_be_bytes([header[2], header[3], header[4], header[5]]) as usize;
        let (path, rest) = rest.split_at_checked(path_size).ok_or(SaveError::Corrupt)?;
        let (data, rest) = rest.split_at_checked(size).ok_or(SaveError::Corrupt)?;
        if !valid_relative(path, max_relative)
            || tree.contains_key(path)
            || !valid_modes(attributes.modes)
        {
            return Err(SaveError::Corrupt);
        }
        let data = match header[0] {
            DIRECTORY_TAG if data.is_empty() => Entry::Directory,
            FILE_TAG => Entry::File(data.to_vec()),
            _ => return Err(SaveError::Corrupt),
        };
        tree.insert(path.to_vec(), StoredEntry { data, attributes });
        input = rest;
    }
    if !input.is_empty() {
        return Err(SaveError::Corrupt);
    }
    for path in tree.keys() {
        require_directory(&tree, split_path(path).0).map_err(|_| SaveError::Corrupt)?;
    }
    Ok(tree)
}

fn plain_directory(metadata: &Metadata) -> bool {
    metadata.is_dir() && !is_link(metadata)
}

fn plain_file(metadata: &Metadata) -> bool {
    metadata.is_file() && !is_link(metadata)
}

#[cfg(windows)]
fn is_link(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_link(metadata: &Metadata) -> bool {
    metadata.file_type().is_symlink()
}

fn no_follow_options() -> OpenOptions {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut options = OpenOptions::new();
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options
    }
    #[cfg(not(windows))]
    OpenOptions::new()
}

fn check_regular_if_present(path: &Path) -> Result<bool, SaveError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if plain_file(&metadata) => Ok(true),
        Ok(_) => Err(SaveError::UnsafeHostPath),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

struct TempFile {
    path: PathBuf,
    committed: bool,
}

impl TempFile {
    fn create(root: &Path, title_id: u64) -> Result<(Self, File), SaveError> {
        for _ in 0..16 {
            let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let name = format!("{title_id:016x}.{}.{}.tmp", std::process::id(), id);
            let path = root.join(name);
            match no_follow_options().create_new(true).write(true).open(&path) {
                Ok(file) => {
                    return Ok((
                        Self {
                            path,
                            committed: false,
                        },
                        file,
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(SaveError::Busy)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const TITLE: u64 = 0x0001_0000_524d_3850;

    pub(crate) struct TestDirectory(PathBuf);

    impl TestDirectory {
        pub(crate) fn new() -> Self {
            loop {
                let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "wii-recomp-nand-save-test-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("cannot create save test directory: {error}"),
                }
            }
        }

        fn mount(&self) -> NandSave {
            NandSave::open(&self.0, TITLE).unwrap()
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn path(save: &NandSave, name: &str) -> Vec<u8> {
        format!("{}/{name}", save.root_path()).into_bytes()
    }

    #[test]
    fn mount_and_reads_do_not_create_host_files() {
        let root = TestDirectory::new();
        let save = root.mount();
        assert_eq!(save.title_id(), TITLE);
        assert_eq!(save.root_path(), "/title/00010000/524d3850/data");
        assert_eq!(
            save.metadata(save.root_path().as_bytes()),
            Ok(SaveMetadata::Directory)
        );
        assert!(save.list(save.root_path().as_bytes()).unwrap().is_empty());
        assert_eq!(
            save.metadata(&path(&save, "missing")),
            Err(SaveError::NotFound)
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
    }

    #[test]
    fn save_data_is_persistent_and_title_specific() {
        let root = TestDirectory::new();
        let save = root.mount();
        let folder = path(&save, "slot");
        let file = path(&save, "slot/data");
        assert_eq!(
            save.create_file(&file, SaveAttributes::default()),
            Err(SaveError::NotFound)
        );
        save.create_dir(&folder, SaveAttributes::default()).unwrap();
        save.create_file(&file, SaveAttributes::default()).unwrap();
        assert_eq!(
            save.create_file(&file, SaveAttributes::default()),
            Err(SaveError::AlreadyExists)
        );
        assert_eq!(
            save.create_file(&path(&save, "slot/data/sub"), SaveAttributes::default()),
            Err(SaveError::NotDirectory)
        );
        assert_eq!(save.write_at(&file, 2, b"ABCD"), Ok(4));
        assert_eq!(save.write_at(&file, 3, b"Z"), Ok(1));
        assert_eq!(
            save.write_at(&file, usize::MAX, b"bad"),
            Err(SaveError::NoSpace)
        );
        drop(save);

        let save = root.mount();
        assert_eq!(save.metadata(&file), Ok(SaveMetadata::File { len: 6 }));
        assert_eq!(save.list(&folder), Ok(vec![b"data".to_vec()]));
        let mut bytes = [0xff; 8];
        assert_eq!(save.read(&file, 0, &mut bytes), Ok(6));
        assert_eq!(bytes, [0, 0, b'A', b'Z', b'C', b'D', 0xff, 0xff]);
        assert_eq!(save.read(&file, 7, &mut bytes), Ok(0));
        let another_title = NandSave::open(&root.0, TITLE + 1).unwrap();
        assert_eq!(another_title.metadata(&file), Err(SaveError::InvalidPath));
        assert_eq!(
            another_title.metadata(&path(&another_title, "slot")),
            Err(SaveError::NotFound)
        );
    }

    #[test]
    fn guest_path_validation_and_windows_names() {
        let root = TestDirectory::new();
        let save = root.mount();
        for name in [
            "",
            ".",
            "..",
            "../other",
            "./bad",
            "a//b",
            "a\\b",
            "line\nbreak",
            "a\0b",
            "1234567890123",
        ] {
            assert_eq!(
                save.create_file(&path(&save, name), SaveAttributes::default()),
                Err(SaveError::InvalidPath),
                "{name:?}"
            );
        }
        assert_eq!(
            save.create_file(b"/shared2/sys/SYSCONF", SaveAttributes::default()),
            Err(SaveError::InvalidPath)
        );
        assert_eq!(
            save.create_file(b"C:/victim", SaveAttributes::default()),
            Err(SaveError::InvalidPath)
        );
        assert_eq!(
            save.create_file(
                b"/title/00010000/524d3850/data2/victim",
                SaveAttributes::default()
            ),
            Err(SaveError::InvalidPath)
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);

        save.create_file(&path(&save, "NUL"), SaveAttributes::default())
            .unwrap();
        save.create_file(&path(&save, "a:b*?"), SaveAttributes::default())
            .unwrap();
        assert_eq!(
            save.list(save.root_path().as_bytes()),
            Ok(vec![b"NUL".to_vec(), b"a:b*?".to_vec()])
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 2);
    }

    #[test]
    fn rename_and_remove_preserve_directory_structure() {
        let root = TestDirectory::new();
        let save = root.mount();
        let left = path(&save, "left");
        let right = path(&save, "right");
        let left_file = path(&save, "left/file");
        let right_file = path(&save, "right/file");
        save.create_dir(&left, SaveAttributes::default()).unwrap();
        save.create_dir(&right, SaveAttributes::default()).unwrap();
        save.create_file(&left_file, SaveAttributes::default())
            .unwrap();
        save.create_file(&path(&save, "right/old"), SaveAttributes::default())
            .unwrap();
        save.write_at(&left_file, 0, b"data").unwrap();
        assert_eq!(save.rename(&left, &left_file), Err(SaveError::InvalidPath));
        assert_eq!(save.rename(&left_file, &right), Err(SaveError::IsDirectory));
        save.rename(&left, &right).unwrap();
        assert_eq!(save.metadata(&left), Err(SaveError::NotFound));
        assert_eq!(
            save.metadata(&right_file),
            Ok(SaveMetadata::File { len: 4 })
        );
        assert_eq!(save.list(&right), Ok(vec![b"file".to_vec()]));
        save.remove(&right).unwrap();
        assert_eq!(save.metadata(&right_file), Err(SaveError::NotFound));
        assert_eq!(
            save.remove(save.root_path().as_bytes()),
            Err(SaveError::InvalidPath)
        );
    }

    #[test]
    fn a_held_lock_prevents_overwrites_and_other_instances_see_latest_state() {
        let root = TestDirectory::new();
        let first = root.mount();
        let second = root.mount();
        let a = path(&first, "a");
        let b = path(&first, "b");
        first.create_file(&a, SaveAttributes::default()).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.0.join(format!("{TITLE:016x}.nand-save.lock")))
            .unwrap();
        lock.try_lock().unwrap();
        assert_eq!(
            second.create_file(&b, SaveAttributes::default()),
            Err(SaveError::Busy)
        );
        assert_eq!(second.metadata(&a), Ok(SaveMetadata::File { len: 0 }));
        assert_eq!(first.metadata(&b), Err(SaveError::NotFound));
        drop(lock);
        second.create_file(&b, SaveAttributes::default()).unwrap();
        assert_eq!(
            first.list(first.root_path().as_bytes()),
            Ok(vec![b"a".to_vec(), b"b".to_vec()])
        );
    }

    #[test]
    fn malformed_and_non_regular_snapshots_fail_without_writes() {
        let root = TestDirectory::new();
        let save = root.mount();
        let destination = save.snapshot_path();
        let corrupt = [MAGIC.as_slice(), &1_u32.to_be_bytes()].concat();
        fs::write(&destination, &corrupt).unwrap();
        assert_eq!(
            NandSave::open(&root.0, TITLE).unwrap_err(),
            SaveError::Corrupt
        );
        assert_eq!(fs::read(&destination).unwrap(), corrupt);
        fs::remove_file(&destination).unwrap();
        fs::create_dir(&destination).unwrap();
        assert_eq!(
            NandSave::open(&root.0, TITLE).unwrap_err(),
            SaveError::UnsafeHostPath
        );
    }

    #[test]
    fn reads_v1_snapshots_and_preserves_data_when_upgrading() {
        let root = TestDirectory::new();
        let save = root.mount();
        let destination = save.snapshot_path();
        let bytes = [
            MAGIC_V1.as_slice(),
            &1_u32.to_be_bytes(),
            &[FILE_TAG, 1, 0, 0, 0, 1],
            b"az",
        ]
        .concat();
        fs::write(&destination, &bytes).unwrap();

        let guest = path(&save, "a");
        assert_eq!(
            save.info(&guest),
            Ok((SaveMetadata::File { len: 1 }, SaveAttributes::default()))
        );
        assert_eq!(fs::read(&destination).unwrap(), bytes);
        assert_eq!(save.write_at(&guest, 1, b"b"), Ok(1));
        assert!(fs::read(&destination).unwrap().starts_with(MAGIC));
        let mut read = [0; 2];
        assert_eq!(save.read(&guest, 0, &mut read), Ok(2));
        assert_eq!(&read, b"zb");
    }

    #[cfg(windows)]
    #[test]
    fn failed_windows_replace_leaves_previous_snapshot_and_removes_temporary_file() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = TestDirectory::new();
        let save = root.mount();
        let guest = path(&save, "file");
        save.create_file(&guest, SaveAttributes::default()).unwrap();
        save.write_at(&guest, 0, b"before").unwrap();
        let file = OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ, without FILE_SHARE_DELETE.
            .open(save.snapshot_path())
            .unwrap();
        assert!(matches!(
            save.write_at(&guest, 0, b"after"),
            Err(SaveError::Io(_))
        ));
        drop(file);

        let mut bytes = [0; 6];
        assert_eq!(save.read(&guest, 0, &mut bytes), Ok(6));
        assert_eq!(&bytes, b"before");
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 2);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rejects_snapshot_symlinks() {
        let root = TestDirectory::new();
        let save = root.mount();
        let target = root.0.join("link-target");
        fs::write(&target, b"unchanged").unwrap();
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_file(&target, save.snapshot_path()) {
            if error.raw_os_error() == Some(1314) {
                // This Windows account cannot create symlinks.
                return;
            }
            panic!("cannot create test symlink: {error}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, save.snapshot_path()).unwrap();

        assert_eq!(
            NandSave::open(&root.0, TITLE).unwrap_err(),
            SaveError::UnsafeHostPath
        );
        assert_eq!(fs::read(&target).unwrap(), b"unchanged");
    }
}
