use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::domain::events::StreamId;
use crate::domain::project::ProjectId;
use serde::{Deserialize, Serialize};

use super::durable_file::{commit_new_durable_file, sync_directory};
use super::error::ProjectEventStoreError;

const CONTROL_DIRECTORY: &str = ".echidna";
const LEGACY_CONTROL_DIRECTORY: &str = ".cyber-agent";
pub(crate) const PROJECT_FILE: &str = "project.toml";
pub(crate) const RESEARCH_FILE: &str = "research.jsonl";
pub(crate) const SESSIONS_DIRECTORY: &str = "sessions";
pub(crate) const RECOVERY_DIRECTORY: &str = "artifacts/recovery";
const WRITER_LOCK_FILE: &str = "writer.lock";
const CHAT_RUNTIME_LEASE_FILE: &str = "chat.runtime.lock";
const RESEARCH_STREAM_ID: &str = "research";

/// One initialized, canonicalized Cyber Agent project root.
#[derive(Clone, Debug)]
pub struct Project {
    root: PathBuf,
    project_id: ProjectId,
    control_directory_name: &'static str,
    #[cfg(unix)]
    root_identity: (u64, u64),
    #[cfg(unix)]
    control_identity: (u64, u64),
}

/// Excludes project maintenance while Chat is active. JSONL drivers share
/// this lease and lock their individual Session streams separately.
pub(crate) struct ProjectChatRuntimeLease {
    _lock_file: File,
}

impl Project {
    pub(crate) const DEFAULT_CONTROL_DIRECTORY: &'static str = CONTROL_DIRECTORY;

    /// Initializes `root` with the minimum isolated project facts.
    ///
    /// The identifier deterministically derives from the canonical root. The
    /// project configuration is the final durable no-overwrite commit
    /// sentinel: no existing file is opened with truncation semantics.
    pub fn initialize(root: &Path) -> Result<Self, ProjectEventStoreError> {
        let root = canonical_directory(root)?;
        if let Some(name) = existing_control_directory(&root)? {
            let control_directory = root.join(name);
            let project_file = control_directory.join(PROJECT_FILE);
            return if project_file.exists() {
                Err(ProjectEventStoreError::AlreadyInitialized { project_file })
            } else {
                Err(ProjectEventStoreError::IncompleteInitialization { control_directory })
            };
        }
        let control_directory = root.join(CONTROL_DIRECTORY);
        let project_file = control_directory.join(PROJECT_FILE);

        let project_id = project_id_for(&root);
        let encoded = toml::to_string_pretty(&ProjectToml {
            project_id: project_id.clone(),
            canonical_root: root.clone(),
        })
        .map_err(ProjectEventStoreError::ProjectTomlEncode)?;
        create_directory(&control_directory)?;
        #[cfg(unix)]
        let root_identity = path_identity(&root)?;
        let project = Self {
            project_id,
            root,
            control_directory_name: CONTROL_DIRECTORY,
            #[cfg(unix)]
            root_identity,
            #[cfg(unix)]
            control_identity: path_identity(&control_directory)?,
        };
        create_directory(&control_directory.join(SESSIONS_DIRECTORY))?;
        create_directory(&control_directory.join(RECOVERY_DIRECTORY))?;
        create_empty_new(&control_directory.join(RESEARCH_FILE))?;
        commit_new_durable_file(&project_file, encoded.as_bytes())?;
        sync_directory(&project.root)?;

        Ok(project)
    }

    /// Searches `start` and its ancestors for one initialized project.
    pub fn discover(start: &Path) -> Result<Self, ProjectEventStoreError> {
        let mut candidate = canonical_existing_path(start)?;
        if candidate.is_file() {
            candidate = candidate.parent().map(Path::to_path_buf).ok_or_else(|| {
                ProjectEventStoreError::ProjectNotFound {
                    start: start.to_path_buf(),
                }
            })?;
        }

        loop {
            let Some(name) = existing_control_directory(&candidate)? else {
                let Some(parent) = candidate.parent() else {
                    break;
                };
                candidate = parent.to_path_buf();
                continue;
            };
            let control_directory = candidate.join(name);
            let project_file = control_directory.join(PROJECT_FILE);
            #[cfg(unix)]
            let identities = (
                path_identity(&candidate)?,
                path_identity(&control_directory)?,
            );
            if !project_file.is_file() {
                return Err(ProjectEventStoreError::IncompleteInitialization { control_directory });
            }
            let encoded =
                fs::read_to_string(&project_file).map_err(|source| ProjectEventStoreError::Io {
                    operation: "read project configuration",
                    path: project_file.clone(),
                    source,
                })?;
            let config: ProjectToml = toml::from_str(&encoded).map_err(|source| {
                ProjectEventStoreError::ProjectTomlDecode {
                    path: project_file.clone(),
                    source,
                }
            })?;
            let configured_root = canonical_directory(&config.canonical_root)?;
            if configured_root != candidate {
                return Err(ProjectEventStoreError::ProjectRootMismatch {
                    project_file,
                    configured_root,
                    discovered_root: candidate,
                });
            }
            let expected_project_id = project_id_for(&configured_root);
            if config.project_id != expected_project_id {
                return Err(ProjectEventStoreError::ProjectIdentityMismatch {
                    project_file,
                    configured: config.project_id,
                    expected: expected_project_id,
                });
            }

            #[cfg(unix)]
            if identities
                != (
                    path_identity(&candidate)?,
                    path_identity(&control_directory)?,
                )
            {
                return Err(ProjectEventStoreError::Io {
                    operation: "inspect stable Project identity",
                    path: candidate,
                    source: io::Error::other("Project directory changed during discovery"),
                });
            }
            return Ok(Self {
                root: configured_root,
                project_id: expected_project_id,
                control_directory_name: name,
                #[cfg(unix)]
                root_identity: identities.0,
                #[cfg(unix)]
                control_identity: identities.1,
            });
        }

        Err(ProjectEventStoreError::ProjectNotFound {
            start: start.to_path_buf(),
        })
    }

    /// Returns the canonical project root used for project identity.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the identifier stored in the isolated project configuration.
    pub fn project_id(&self) -> &ProjectId {
        &self.project_id
    }

    #[cfg(unix)]
    pub(crate) fn verify_pinned_directories(
        &self,
        root: &File,
        control: &File,
    ) -> Result<(), ProjectEventStoreError> {
        use std::os::unix::fs::MetadataExt;
        let identity = |file: &File| -> io::Result<(u64, u64)> {
            let metadata = file.metadata()?;
            Ok((metadata.dev(), metadata.ino()))
        };
        let actual = (identity(root), identity(control));
        match actual {
            (Ok(root), Ok(control))
                if (root, control) == (self.root_identity, self.control_identity) =>
            {
                Ok(())
            }
            (Err(source), _) | (_, Err(source)) => Err(ProjectEventStoreError::Io {
                operation: "inspect pinned Project identity",
                path: self.root.clone(),
                source,
            }),
            _ => Err(ProjectEventStoreError::Io {
                operation: "inspect pinned Project identity",
                path: self.root.clone(),
                source: io::Error::other("Project directory changed during deletion setup"),
            }),
        }
    }

    /// Pins the canonical Project and control directories without following
    /// replacement symlinks, then checks the identity captured at discovery.
    #[cfg(unix)]
    pub(crate) fn pin_deletion_control(&self) -> Result<(File, File), ProjectEventStoreError> {
        use std::os::unix::fs::OpenOptionsExt;
        let pinned = (|| -> io::Result<(File, File)> {
            let mut directory = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open("/")?;
            for component in self.root.components() {
                match component {
                    std::path::Component::RootDir => {}
                    std::path::Component::Normal(value) => {
                        directory = open_directory_at(&directory, value)?
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Project root is not canonical",
                        ));
                    }
                }
            }
            let control = open_directory_at(
                &directory,
                std::ffi::OsStr::new(self.control_directory_name),
            )?;
            Ok((directory, control))
        })()
        .map_err(|source| ProjectEventStoreError::Io {
            operation: "pin Project directories",
            path: self.root.clone(),
            source,
        })?;
        self.verify_pinned_directories(&pinned.0, &pinned.1)?;
        Ok(pinned)
    }

    #[cfg(unix)]
    pub(crate) fn open_sessions_in(&self, control: &File) -> Result<File, ProjectEventStoreError> {
        open_directory_at(control, std::ffi::OsStr::new(SESSIONS_DIRECTORY)).map_err(|source| {
            ProjectEventStoreError::Io {
                operation: "open pinned Session directory",
                path: self.control_directory().join(SESSIONS_DIRECTORY),
                source,
            }
        })
    }

    #[cfg(unix)]
    pub(crate) fn read_research_in(
        &self,
        control: &File,
    ) -> Result<Vec<crate::domain::events::EventEnvelope<serde_json::Value>>, ProjectEventStoreError>
    {
        let path = self.control_directory().join(RESEARCH_FILE);
        let file =
            open_regular_at(control, std::ffi::OsStr::new(RESEARCH_FILE)).map_err(|source| {
                ProjectEventStoreError::Io {
                    operation: "open pinned Project Event stream",
                    path: path.clone(),
                    source,
                }
            })?;
        super::jsonl::read_events_file(file, &path, &ProjectEventStream::Research.stream_id())
    }

    #[cfg(unix)]
    pub(crate) fn read_session_in(
        &self,
        sessions: &File,
        session_id: &StreamId,
    ) -> Result<Vec<crate::domain::events::EventEnvelope<serde_json::Value>>, ProjectEventStoreError>
    {
        let segment = session_path_segment(session_id)?;
        let path = self.stream_path(&ProjectEventStream::Session(session_id.clone()))?;
        let directory =
            open_directory_at(sessions, std::ffi::OsStr::new(segment)).map_err(|source| {
                ProjectEventStoreError::Io {
                    operation: "open pinned Session directory",
                    path: path.clone(),
                    source,
                }
            })?;
        let file = open_regular_at(&directory, std::ffi::OsStr::new("events.jsonl")).map_err(
            |source| ProjectEventStoreError::Io {
                operation: "open pinned Session Event stream",
                path: path.clone(),
                source,
            },
        )?;
        super::jsonl::read_session_events_file(file, &path, session_id)
    }

    /// Opens the one project-level OS advisory Event Writer lock.
    pub fn open_writer(&self) -> Result<ProjectWriter, ProjectEventStoreError> {
        self.open_writer_with_wait(false)
    }

    /// Independent Chat processes may reach a durable boundary at the same
    /// time. Queue on the same OS lock without replaying the operation.
    pub(crate) fn serialized_writer(&self) -> Result<ProjectWriter, ProjectEventStoreError> {
        self.open_writer_with_wait(true)
    }

    fn open_writer_with_wait(&self, wait: bool) -> Result<ProjectWriter, ProjectEventStoreError> {
        let lock_path = self.control_directory().join(WRITER_LOCK_FILE);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| ProjectEventStoreError::Io {
                operation: "open project writer lock",
                path: lock_path.clone(),
                source,
            })?;
        self.lock_writer_file(lock_file, lock_path, wait)
    }

    fn lock_writer_file(
        &self,
        lock_file: File,
        lock_path: PathBuf,
        wait: bool,
    ) -> Result<ProjectWriter, ProjectEventStoreError> {
        let acquired = if wait {
            lock_file.lock().map_err(std::fs::TryLockError::Error)
        } else {
            lock_file.try_lock()
        };
        match acquired {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(ProjectEventStoreError::WriterLocked {
                    project_root: self.root.clone(),
                    source: io::Error::new(io::ErrorKind::WouldBlock, "project writer is locked"),
                });
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(ProjectEventStoreError::Io {
                    operation: "acquire project writer lock",
                    path: lock_path,
                    source,
                });
            }
        }

        Ok(ProjectWriter {
            project: self.clone(),
            _lock_file: lock_file,
        })
    }

    /// Acquires the one advisory Chat runtime lease for this initialized
    /// Project. It is deliberately separate from the Event Writer lease: Chat
    /// holds it for its process lifetime while each durable write acquires and
    /// releases the Writer independently.
    pub(crate) fn acquire_chat_runtime_lease(
        &self,
    ) -> Result<ProjectChatRuntimeLease, ProjectEventStoreError> {
        self.acquire_runtime_lease(false)
    }

    pub(crate) fn acquire_runtime_lease(
        &self,
        shared: bool,
    ) -> Result<ProjectChatRuntimeLease, ProjectEventStoreError> {
        let lock_path = self.control_directory().join(CHAT_RUNTIME_LEASE_FILE);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| ProjectEventStoreError::Io {
                operation: "open Chat runtime lease",
                path: lock_path.clone(),
                source,
            })?;
        self.lock_chat_runtime_file(lock_file, lock_path, shared)
    }

    fn lock_chat_runtime_file(
        &self,
        lock_file: File,
        lock_path: PathBuf,
        shared: bool,
    ) -> Result<ProjectChatRuntimeLease, ProjectEventStoreError> {
        let acquired = if shared {
            lock_file.try_lock_shared()
        } else {
            lock_file.try_lock()
        };
        match acquired {
            Ok(()) => Ok(ProjectChatRuntimeLease {
                _lock_file: lock_file,
            }),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(ProjectEventStoreError::ChatRuntimeLocked {
                    project_root: self.root.clone(),
                    source: io::Error::new(io::ErrorKind::WouldBlock, "Chat runtime lease is held"),
                })
            }
            Err(std::fs::TryLockError::Error(source)) => Err(ProjectEventStoreError::Io {
                operation: "acquire Chat runtime lease",
                path: lock_path,
                source,
            }),
        }
    }

    #[cfg(unix)]
    pub(crate) fn open_writer_in(
        &self,
        control: &File,
    ) -> Result<ProjectWriter, ProjectEventStoreError> {
        let path = self.control_directory().join(WRITER_LOCK_FILE);
        let file = open_lock_at(control, WRITER_LOCK_FILE).map_err(|source| {
            ProjectEventStoreError::Io {
                operation: "open project writer lock",
                path: path.clone(),
                source,
            }
        })?;
        self.lock_writer_file(file, path, false)
    }

    #[cfg(unix)]
    pub(crate) fn acquire_chat_runtime_lease_in(
        &self,
        control: &File,
        shared: bool,
    ) -> Result<ProjectChatRuntimeLease, ProjectEventStoreError> {
        let path = self.control_directory().join(CHAT_RUNTIME_LEASE_FILE);
        let file = open_lock_at(control, CHAT_RUNTIME_LEASE_FILE).map_err(|source| {
            ProjectEventStoreError::Io {
                operation: "open Chat runtime lease",
                path: path.clone(),
                source,
            }
        })?;
        self.lock_chat_runtime_file(file, path, shared)
    }

    pub(crate) fn control_directory(&self) -> PathBuf {
        self.root.join(self.control_directory_name)
    }

    pub(crate) fn control_directory_name(&self) -> &'static str {
        self.control_directory_name
    }

    /// Resolves the initialized Research stream without creating a file or
    /// directory. Readers and M2-S2 updates both require this immutable fact
    /// stream to have been created by project initialization.
    pub(crate) fn research_stream_path_existing(&self) -> Result<PathBuf, ProjectEventStoreError> {
        let path = self.control_directory().join(RESEARCH_FILE);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => Ok(path),
            Ok(_) => Err(ProjectEventStoreError::InvalidResearchStream { path }),
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                Err(ProjectEventStoreError::MissingResearchStream { path })
            }
            Err(source) => Err(ProjectEventStoreError::Io {
                operation: "inspect initialized Research Event stream",
                path,
                source,
            }),
        }
    }

    pub(crate) fn stream_path(
        &self,
        stream: &ProjectEventStream,
    ) -> Result<PathBuf, ProjectEventStoreError> {
        match stream {
            ProjectEventStream::Research => Ok(self.control_directory().join(RESEARCH_FILE)),
            ProjectEventStream::Session(session_id) => Ok(self
                .control_directory()
                .join(SESSIONS_DIRECTORY)
                .join(session_path_segment(session_id)?)
                .join("events.jsonl")),
        }
    }

    pub(crate) fn session_stream_path_existing(
        &self,
        session_id: &StreamId,
    ) -> Result<PathBuf, ProjectEventStoreError> {
        let path = self.stream_path(&ProjectEventStream::Session(session_id.clone()))?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => Ok(path),
            Ok(_) => Err(ProjectEventStoreError::Io {
                operation: "inspect Session Event stream",
                path,
                source: io::Error::new(io::ErrorKind::InvalidData, "not a regular file"),
            }),
            Err(source) => Err(ProjectEventStoreError::Io {
                operation: "inspect Session Event stream",
                path,
                source,
            }),
        }
    }

    /// Lists already-created Session directory names without creating or
    /// opening a stream. Inspection uses this to discover the current local
    /// Session while preserving the Event Store's read-only boundary.
    pub(crate) fn existing_session_ids(&self) -> Result<Vec<StreamId>, ProjectEventStoreError> {
        let mut ids = Vec::new();
        self.visit_existing_session_ids::<ProjectEventStoreError>(|id| {
            ids.push(id);
            Ok(())
        })?;
        ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(ids)
    }

    /// Iterate verified Session directory entries without retaining the directory.
    pub(crate) fn visit_existing_session_ids<E: From<ProjectEventStoreError>>(
        &self,
        mut visit: impl FnMut(StreamId) -> Result<(), E>,
    ) -> Result<(), E> {
        let path = self.control_directory().join(SESSIONS_DIRECTORY);
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| ProjectEventStoreError::Io {
                operation: "inspect Session directory",
                path: path.clone(),
                source,
            })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(ProjectEventStoreError::Io {
                operation: "inspect Session directory",
                path,
                source: io::Error::new(io::ErrorKind::InvalidData, "not a regular directory"),
            }
            .into());
        }
        let entries = fs::read_dir(&path).map_err(|source| ProjectEventStoreError::Io {
            operation: "read Session directory",
            path: path.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| ProjectEventStoreError::Io {
                operation: "read Session directory entry",
                path: path.clone(),
                source,
            })?;
            let entry_path = entry.path();
            let metadata =
                fs::symlink_metadata(&entry_path).map_err(|source| ProjectEventStoreError::Io {
                    operation: "inspect Session directory entry",
                    path: entry_path.clone(),
                    source,
                })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ProjectEventStoreError::Io {
                    operation: "inspect Session directory entry",
                    path: entry_path,
                    source: io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Session entry is not a regular directory",
                    ),
                }
                .into());
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| ProjectEventStoreError::Io {
                    operation: "decode Session directory entry",
                    path: entry_path,
                    source: io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Session directory name is not valid UTF-8",
                    ),
                })?;
            let id = StreamId::new(name);
            self.session_stream_path_existing(&id)?;
            visit(id)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn path_identity(path: &Path) -> Result<(u64, u64), ProjectEventStoreError> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path).map_err(|source| ProjectEventStoreError::Io {
        operation: "inspect Project directory identity",
        path: path.to_path_buf(),
        source,
    })?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(unix)]
fn open_regular_at(parent: &File, value: &std::ffi::OsStr) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let value = std::ffi::CString::new(value.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in source name"))?;
    // The source name is opened relative to the pinned directory without following symlinks.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            value.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "source is not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn open_directory_at(parent: &File, value: &std::ffi::OsStr) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let value = std::ffi::CString::new(value.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in Project path"))?;
    // Every Project path component is opened relative to the retained parent.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            value.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn open_lock_at(control: &File, lock_name: &str) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let name = std::ffi::CString::new(lock_name).expect("fixed lock name has no NUL");
    // The fixed lock file belongs to the retained Project control directory.
    let fd = unsafe {
        libc::openat(
            control.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn existing_control_directory(root: &Path) -> Result<Option<&'static str>, ProjectEventStoreError> {
    let mut selected = None;
    for name in [CONTROL_DIRECTORY, LEGACY_CONTROL_DIRECTORY] {
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                if selected.is_some() {
                    return Err(ProjectEventStoreError::ConflictingControlDirectories {
                        project_root: root.to_path_buf(),
                    });
                }
                selected = Some(name);
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ProjectEventStoreError::Io {
                    operation: "inspect project control directory",
                    path,
                    source,
                });
            }
        }
    }
    Ok(selected)
}

/// The minimum serialized project configuration, kept at the filesystem edge.
#[derive(Debug, Deserialize, Serialize)]
struct ProjectToml {
    project_id: ProjectId,
    canonical_root: PathBuf,
}

/// The persisted Event stream families used by the local project runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProjectEventStream {
    /// The project-wide versioned Research JSONL stream.
    Research,
    /// One isolated Session audit JSONL stream.
    Session(StreamId),
}

impl ProjectEventStream {
    /// Returns the stable envelope stream identifier.
    pub fn stream_id(&self) -> StreamId {
        match self {
            Self::Research => StreamId::new(RESEARCH_STREAM_ID),
            Self::Session(session_id) => StreamId::new(format!("session:{session_id}")),
        }
    }
}

/// Holder of the one project-level OS advisory writer lock.
pub struct ProjectWriter {
    pub(crate) project: Project,
    _lock_file: File,
}

impl Drop for ProjectWriter {
    fn drop(&mut self) {
        // Release the advisory lock explicitly before the descriptor closes.
        // This keeps the Writer lifecycle deterministic on every supported
        // platform, including the macOS CI filesystem used by the Gate.
        let _ = self._lock_file.unlock();
    }
}

pub(crate) fn canonical_existing_path(path: &Path) -> Result<PathBuf, ProjectEventStoreError> {
    fs::canonicalize(path).map_err(|source| ProjectEventStoreError::Io {
        operation: "canonicalize project path",
        path: path.to_path_buf(),
        source,
    })
}

pub(crate) fn create_directory(path: &Path) -> Result<(), ProjectEventStoreError> {
    fs::create_dir_all(path).map_err(|source| ProjectEventStoreError::Io {
        operation: "create project directory",
        path: path.to_path_buf(),
        source,
    })
}

pub(crate) fn read_bytes(
    path: &Path,
    operation: &'static str,
) -> Result<Vec<u8>, ProjectEventStoreError> {
    fs::read(path).map_err(|source| ProjectEventStoreError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    })
}

fn canonical_directory(path: &Path) -> Result<PathBuf, ProjectEventStoreError> {
    let canonical = canonical_existing_path(path)?;
    if canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(ProjectEventStoreError::Io {
            operation: "resolve project root directory",
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::NotADirectory,
                "project root is not a directory",
            ),
        })
    }
}

fn project_id_for(root: &Path) -> ProjectId {
    let digest = blake3::hash(root.as_os_str().as_encoded_bytes());
    ProjectId::new(format!("project-{}", digest.to_hex()))
}

fn session_path_segment(session_id: &StreamId) -> Result<&str, ProjectEventStoreError> {
    let value = session_id.as_str();
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(value)
    } else {
        Err(ProjectEventStoreError::InvalidSessionId {
            session_id: session_id.clone(),
        })
    }
}

fn create_empty_new(path: &Path) -> Result<(), ProjectEventStoreError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(|source| ProjectEventStoreError::Io {
            operation: "create empty Research Event stream",
            path: path.to_path_buf(),
            source,
        })
}
