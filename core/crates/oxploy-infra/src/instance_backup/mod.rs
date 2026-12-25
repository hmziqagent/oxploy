mod apply;
mod database;
mod restore;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use apply::{Applied, apply_files};
pub use database::{PanelDatabase, set_panel_database_url};
pub use restore::{RestoreOptions, RestoreReport, restore_instance};

use crate::private_fs;

/// The `format` of a manifest.
pub const FORMAT: &str = "oxploy-instance-backup";

/// The version of the archive layout.
pub const VERSION: u32 = 1;

/// The file in the data directory that holds the data key.
pub const DATA_KEY_FILE: &str = "OXPLOY_DATA_KEY";

/// The directory of the data directory that backups are built in.
pub const WORK_DIR: &str = ".instance-backup";

const MANIFEST: &str = "manifest.json";
const DUMP: &str = "database.dump";
const DATA: &str = "data";
const KEY_ENTRY: &str = "data-key";
const KEY_SCAN_LIMIT: u64 = 1024 * 1024;

/// Why a backup or a restore did not happen.
#[derive(Debug, thiserror::Error)]
pub enum InstanceBackupError {
    /// The archive or the request is not acceptable.
    #[error("{0}")]
    Refused(String),
    /// A file operation failed.
    #[error("{0}")]
    Io(#[from] io::Error),
    /// A database operation failed.
    #[error("{0}")]
    Database(String),
}

fn refused(reason: impl Into<String>) -> InstanceBackupError {
    InstanceBackupError::Refused(reason.into())
}

/// One file of an archive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    /// The path under the data directory.
    pub path: String,
    /// The size in bytes.
    #[serde(default)]
    pub size: u64,
    /// The SHA-256 of the content.
    #[serde(default)]
    pub sha256: String,
    /// The target, for a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// What an archive holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// Always [`FORMAT`].
    pub format: String,
    /// The layout version.
    pub version: u32,
    /// The version of the panel that wrote it.
    pub panel_version: String,
    /// When it was written.
    pub created_at: String,
    /// The database dump.
    pub database: FileEntry,
    /// The files of the data directory.
    pub files: Vec<FileEntry>,
    /// Identifies the data key without revealing it.
    pub data_key_fingerprint: Option<String>,
    /// Whether the archive holds the data key.
    pub includes_data_key: bool,
}

/// What to write into an archive.
#[derive(Debug, Clone, Default)]
pub struct ArchiveOptions {
    /// The version of the running panel.
    pub panel_version: String,
    /// The data key of the panel.
    pub data_key: Option<String>,
    /// Whether the key goes into the archive.
    pub include_data_key: bool,
}

/// Identifies a data key without revealing it.
#[must_use]
pub fn key_fingerprint(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"oxploy-data-key:");
    hasher.update(key.trim().to_ascii_lowercase().as_bytes());
    hex::encode(&hasher.finalize()[..8])
}

struct Hashing<R> {
    inner: R,
    hasher: Sha256,
    left: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let room = usize::try_from(self.left).unwrap_or(usize::MAX).min(buffer.len());
        if room == 0 {
            return Ok(0);
        }
        let mut read = self.inner.read(&mut buffer[..room])?;
        if read == 0 {
            buffer[..room].fill(0);
            read = room;
        }
        self.hasher.update(&buffer[..read]);
        self.left -= read as u64;
        Ok(read)
    }
}

fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 65_536];
    let mut size = 0;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok((size, hex::encode(hasher.finalize())));
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
}

fn append_file<W: Write>(
    tar: &mut tar::Builder<W>,
    name: &str,
    source: &Path,
    meta: &std::fs::Metadata,
) -> io::Result<(u64, String)> {
    let mut header = tar::Header::new_gnu();
    header.set_metadata(meta);
    header.set_size(meta.len());
    let mut reader =
        Hashing { inner: File::open(source)?, hasher: Sha256::new(), left: meta.len() };
    tar.append_data(&mut header, name, &mut reader)?;
    Ok((meta.len(), hex::encode(reader.hasher.finalize())))
}

fn append_bytes<W: Write>(tar: &mut tar::Builder<W>, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o600);
    header.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut header, name, bytes)
}

fn left_out(relative: &[String], include_key: bool) -> bool {
    let Some(name) = relative.last() else { return false };
    let top = relative.len() == 1;
    let transient = top
        && (name == "monitoring"
            || name == WORK_DIR
            || name.starts_with(".restore-staging")
            || name.starts_with("restore-backup-"));
    let own_archives =
        name == "web-server" && relative.first().is_some_and(|d| d == "local-backups");
    let key = !include_key && (name == DATA_KEY_FILE || name == ".env.oxploy");
    transient || own_archives || key
}

fn holds_key(path: &Path, size: u64, key: Option<&str>) -> io::Result<bool> {
    let Some(key) = key.map(str::trim).filter(|key| key.len() >= 32) else { return Ok(false) };
    if size > KEY_SCAN_LIMIT {
        return Ok(false);
    }
    let bytes = std::fs::read(path)?;
    Ok(bytes.windows(key.len()).any(|window| window.eq_ignore_ascii_case(key.as_bytes())))
}

fn append_dir<W: Write>(
    tar: &mut tar::Builder<W>,
    dir: &Path,
    relative: &mut Vec<String>,
    options: &ArchiveOptions,
    files: &mut Vec<FileEntry>,
) -> Result<(), InstanceBackupError> {
    let mut entries = std::fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().into_string().map_err(|name| {
            refused(format!(
                "the file name {} under {} is not UTF-8",
                name.display(),
                dir.display()
            ))
        })?;
        relative.push(name);
        if !left_out(relative, options.include_data_key) {
            let source = entry.path();
            let meta = match std::fs::symlink_metadata(&source) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    relative.pop();
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let path = relative.join("/");
            let in_tar = format!("{DATA}/{path}");
            if meta.is_dir() {
                let mut header = tar::Header::new_gnu();
                header.set_metadata(&meta);
                header.set_size(0);
                tar.append_data(&mut header, format!("{in_tar}/"), io::empty())?;
                append_dir(tar, &source, relative, options, files)?;
            } else if meta.is_symlink() {
                let target = std::fs::read_link(&source)?;
                let mut header = tar::Header::new_gnu();
                header.set_metadata(&meta);
                header.set_size(0);
                tar.append_link(&mut header, &in_tar, &target)?;
                let link = target.to_string_lossy().into_owned();
                files.push(FileEntry { path, size: 0, sha256: String::new(), link: Some(link) });
            } else if meta.is_file()
                && (options.include_data_key
                    || !holds_key(&source, meta.len(), options.data_key.as_deref())?)
            {
                let (size, sha256) = append_file(tar, &in_tar, &source, &meta)?;
                files.push(FileEntry { path, size, sha256, link: None });
            }
        }
        relative.pop();
    }
    Ok(())
}

/// Write the data directory and a database dump as one archive.
pub fn write_archive(
    data_dir: &Path,
    dump: &Path,
    out: &Path,
    options: &ArchiveOptions,
) -> Result<Manifest, InstanceBackupError> {
    let mut tar = tar::Builder::new(io::BufWriter::new(private_fs::create_file(out)?));
    let mut files = Vec::new();
    append_dir(&mut tar, data_dir, &mut Vec::new(), options, &mut files)?;
    let meta = std::fs::metadata(dump)?;
    let (size, sha256) = append_file(&mut tar, DUMP, dump, &meta)?;
    let key = options.data_key.as_deref().map(str::trim).filter(|key| !key.is_empty());
    let exported = key.filter(|_| options.include_data_key);
    if let Some(key) = exported {
        append_bytes(&mut tar, KEY_ENTRY, key.as_bytes())?;
    }
    let manifest = Manifest {
        format: FORMAT.to_owned(),
        version: VERSION,
        panel_version: options.panel_version.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        database: FileEntry { path: DUMP.to_owned(), size, sha256, link: None },
        files,
        data_key_fingerprint: key.map(key_fingerprint),
        includes_data_key: exported.is_some(),
    };
    let text = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    append_bytes(&mut tar, MANIFEST, &text)?;
    tar.into_inner()?.flush()?;
    Ok(manifest)
}

/// An archive that was checked and unpacked.
#[derive(Debug)]
pub struct Unpacked {
    /// The manifest; an archive of an earlier release has none.
    pub manifest: Option<Manifest>,
    /// The files of the data directory.
    pub files: PathBuf,
    /// The database dump.
    pub dump: Option<PathBuf>,
    /// The data key, when the archive holds it.
    pub data_key: Option<String>,
}

fn has_end_marker(archive: &Path) -> io::Result<bool> {
    let mut file = File::open(archive)?;
    let length = file.metadata()?.len();
    if length < 1024 || length % 512 != 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1024))?;
    let mut end = [0u8; 1024];
    file.read_exact(&mut end)?;
    Ok(end.iter().all(|byte| *byte == 0))
}

fn safe_path(path: &Path) -> Result<PathBuf, InstanceBackupError> {
    let mut safe = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(part) => safe.push(part),
            Component::CurDir => {}
            _ => {
                return Err(refused(format!(
                    "the archive names {} outside of its own tree",
                    path.display()
                )));
            }
        }
    }
    Ok(safe)
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777))?;
    }
    Ok(())
}

enum Link {
    Symbolic(PathBuf),
    Hard(PathBuf),
}

fn extract(archive: &Path, into: &Path) -> Result<(), InstanceBackupError> {
    let damaged = |e: io::Error| refused(format!("the archive is damaged: {e}"));
    let mut tar = tar::Archive::new(io::BufReader::new(File::open(archive)?));
    let mut links = Vec::new();
    let mut directories = BTreeMap::new();
    for entry in tar.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        let path = safe_path(&entry.path().map_err(damaged)?)?;
        if path.as_os_str().is_empty() {
            continue;
        }
        let target = into.join(&path);
        let kind = entry.header().entry_type();
        let mode = entry.header().mode().map_err(damaged)?;
        if kind.is_dir() {
            private_fs::create_dir_all(&target)?;
            directories.insert(target, mode);
            continue;
        }
        if let Some(parent) = target.parent() {
            private_fs::create_dir_all(parent)?;
        }
        if kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse() {
            let size = entry.size();
            let mut file = private_fs::create_file(&target)?;
            let written = io::copy(&mut entry, &mut file).map_err(damaged)?;
            if !kind.is_gnu_sparse() && written != size {
                return Err(refused(format!("the archive ends inside {}", path.display())));
            }
            set_mode(&target, mode)?;
        } else if kind.is_symlink() || kind.is_hard_link() {
            let name = entry
                .link_name()
                .map_err(damaged)?
                .ok_or_else(|| refused(format!("the link {} names nothing", path.display())))?
                .into_owned();
            links.push((
                target,
                if kind.is_symlink() {
                    Link::Symbolic(name)
                } else {
                    Link::Hard(into.join(safe_path(&name)?))
                },
            ));
        } else if !kind.is_fifo() {
            return Err(refused(format!("the archive holds a device: {}", path.display())));
        }
    }
    for (target, link) in &links {
        if let Link::Hard(source) = link {
            if !std::fs::symlink_metadata(source).is_ok_and(|meta| meta.is_file()) {
                return Err(refused(format!(
                    "the hard link {} names no file of the archive",
                    target.display()
                )));
            }
            std::fs::copy(source, target)?;
        }
    }
    for (target, link) in &links {
        if let Link::Symbolic(name) = link {
            #[cfg(unix)]
            std::os::unix::fs::symlink(name, target)?;
        }
    }
    for (directory, mode) in directories.iter().rev() {
        set_mode(directory, mode | 0o700)?;
    }
    Ok(())
}

fn listed_under(
    root: &Path,
    dir: &Path,
    found: &mut BTreeSet<String>,
) -> Result<(), InstanceBackupError> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if std::fs::symlink_metadata(&path)?.is_dir() {
            listed_under(root, &path, found)?;
        } else if let Ok(relative) = path.strip_prefix(root) {
            found.insert(relative.to_string_lossy().into_owned());
        }
    }
    Ok(())
}

fn matches_entry(path: &Path, entry: &FileEntry) -> Result<bool, InstanceBackupError> {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Ok(false) };
    if let Some(link) = &entry.link {
        return Ok(meta.is_symlink() && std::fs::read_link(path)?.to_string_lossy() == *link);
    }
    if !meta.is_file() {
        return Ok(false);
    }
    let (size, sha256) = hash_file(path)?;
    Ok(size == entry.size && sha256 == entry.sha256)
}

fn verify(root: &Path, manifest: &Manifest) -> Result<(), InstanceBackupError> {
    let data = root.join(DATA);
    let mut expected = BTreeSet::new();
    for entry in &manifest.files {
        let relative = safe_path(Path::new(&entry.path))?;
        if !matches_entry(&data.join(&relative), entry)? {
            return Err(refused(format!(
                "{} is missing from the archive or differs from its checksum",
                entry.path
            )));
        }
        expected.insert(entry.path.clone());
    }
    let mut found = BTreeSet::new();
    if data.is_dir() {
        listed_under(&data, &data, &mut found)?;
    }
    if let Some(extra) = found.difference(&expected).next() {
        return Err(refused(format!(
            "the archive holds {extra}, which its manifest does not list"
        )));
    }
    let dump = root.join(DUMP);
    if !matches_entry(&dump, &manifest.database)? {
        return Err(refused("the database dump is missing or differs from its checksum"));
    }
    if !starts_like_a_dump(&dump)? {
        return Err(refused("the database dump is not a pg_dump custom format archive"));
    }
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name();
        if ![DATA, DUMP, MANIFEST, KEY_ENTRY].iter().any(|known| name == *known) {
            return Err(refused(format!("the archive holds the unknown entry {}", name.display())));
        }
    }
    Ok(())
}

fn starts_like_a_dump(path: &Path) -> io::Result<bool> {
    let mut head = Vec::new();
    File::open(path)?.take(5).read_to_end(&mut head)?;
    Ok(head == b"PGDMP")
}

/// Unpack `archive` into `staging` and check all of it.
pub fn unpack(archive: &Path, staging: &Path) -> Result<Unpacked, InstanceBackupError> {
    if !has_end_marker(archive)? {
        return Err(refused("the archive is cut short: it does not end as a tar file does"));
    }
    private_fs::create_dir_all(staging)?;
    extract(archive, staging)?;
    let manifest: Option<serde_json::Value> = std::fs::read(staging.join(MANIFEST))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let ours = manifest.as_ref().is_some_and(|value| value["format"] == FORMAT);
    if !ours {
        if staging.join(DUMP).is_file() && staging.join(DATA).is_dir() {
            return Err(refused("the manifest of the archive is missing or unreadable"));
        }
        return Ok(Unpacked {
            manifest: None,
            files: staging.to_path_buf(),
            dump: None,
            data_key: None,
        });
    }
    let version = manifest.as_ref().and_then(|value| value["version"].as_u64()).unwrap_or(0);
    if version != u64::from(VERSION) {
        return Err(refused(format!(
            "the archive has manifest version {version}, and this build reads version {VERSION}"
        )));
    }
    let manifest: Manifest = serde_json::from_value(manifest.unwrap_or_default())
        .map_err(|e| refused(format!("the manifest cannot be read: {e}")))?;
    verify(staging, &manifest)?;
    let data_key = std::fs::read_to_string(staging.join(KEY_ENTRY)).ok();
    if let Some(key) = &data_key
        && manifest.data_key_fingerprint.as_deref() != Some(key_fingerprint(key).as_str())
    {
        return Err(refused("the data key in the archive does not match its manifest"));
    }
    let files = staging.join(DATA);
    private_fs::create_dir_all(&files)?;
    Ok(Unpacked { manifest: Some(manifest), files, dump: Some(staging.join(DUMP)), data_key })
}

#[cfg(test)]
mod tests;
