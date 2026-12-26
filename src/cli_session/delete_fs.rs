//! Fixed directory descriptors for the existing Session deletion staging layout.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;

fn name(value: &str) -> io::Result<CString> {
    CString::new(value).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

pub(super) fn open_child(parent: &File, value: &str, directory: bool) -> io::Result<Option<File>> {
    open_child_os(
        parent,
        OsStr::new(value),
        if directory {
            libc::O_DIRECTORY
        } else {
            libc::O_RDONLY
        },
    )
}

fn open_child_os(parent: &File, value: &OsStr, mode: libc::c_int) -> io::Result<Option<File>> {
    let value = CString::new(value.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let flags = mode | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    // The name is a validated single component and the parent descriptor stays open.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), value.as_ptr(), flags) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // openat returned a fresh owned descriptor.
    Ok(Some(unsafe { File::from_raw_fd(fd) }))
}

pub(super) fn names(directory: &File) -> io::Result<Vec<OsString>> {
    struct Directory(*mut libc::DIR);
    impl Drop for Directory {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    // fdopendir consumes the duplicate, leaving the original descriptor pinned.
    let fd = unsafe { libc::dup(directory.as_raw_fd()) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let raw = unsafe { libc::fdopendir(fd) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        unsafe {
            libc::close(fd);
        }
        return Err(error);
    }
    let directory = Directory(raw);
    // dup shares its directory offset with the retained descriptor.
    unsafe {
        libc::rewinddir(directory.0);
    }
    let mut names = Vec::new();
    loop {
        #[cfg(target_vendor = "apple")]
        unsafe {
            *libc::__error() = 0;
        }
        #[cfg(target_os = "linux")]
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(target_os = "android")]
        unsafe {
            *libc::__errno() = 0;
        }
        let entry = unsafe { libc::readdir(directory.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(0) {
                Ok(names)
            } else {
                Err(error)
            };
        }
        let entry = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if entry == b"." || entry == b".." {
            continue;
        }
        names.push(OsString::from_vec(entry.to_vec()));
    }
}

fn entries(directory: &File, allowed: &[&str]) -> io::Result<()> {
    for entry in names(directory)? {
        if !allowed.iter().any(|value| entry == *value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected directory entry {entry:?}"),
            ));
        }
    }
    Ok(())
}

pub(super) fn session_entries(directory: &File) -> io::Result<Option<File>> {
    entries(directory, &["events.jsonl", "mcp.json"])?;
    let settings = open_child(directory, "mcp.json", false)?;
    if let Some(file) = &settings
        && !file.metadata()?.is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Session MCP settings are not a regular file",
        ));
    }
    Ok(settings)
}

fn same_file(left: &File, right: &File) -> io::Result<bool> {
    let a = left.metadata()?;
    let b = right.metadata()?;
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

fn unlink(parent: &File, value: impl AsRef<OsStr>, directory: bool) -> io::Result<()> {
    let value = CString::new(value.as_ref().as_bytes())?;
    // The component is unlinked relative to the retained directory descriptor.
    let result = unsafe {
        libc::unlinkat(
            parent.as_raw_fd(),
            value.as_ptr(),
            if directory { libc::AT_REMOVEDIR } else { 0 },
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// Descend only through pinned directories. A link inside owned history
// is an entry to unlink, never a path to follow outside the Project.
fn clear_contents(directory: &File) -> io::Result<()> {
    for entry in names(directory)? {
        match open_child_os(directory, &entry, libc::O_DIRECTORY) {
            Ok(Some(child)) => {
                clear_contents(&child)?;
                unlink(directory, entry, true)?;
            }
            Ok(None) => return Err(io::Error::other("Project history changed during reset")),
            Err(err) if matches!(err.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {
                unlink(directory, entry, false)?;
            }
            Err(err) => return Err(err),
        }
    }
    directory.sync_all()
}

pub(super) fn reset_history(control: &File) -> io::Result<()> {
    let research = open_child_os(control, OsStr::new("research.jsonl"), libc::O_WRONLY)?
        .ok_or_else(|| io::Error::other("Missing Project research stream"))?;
    let metadata = research.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other(
            "Project research must be a single regular file",
        ));
    }
    let mut roots = Vec::new();
    for entry in names(control)? {
        let Some(key) = entry.to_str() else { continue };
        let pending = key
            .strip_prefix(".web-session-delete-")
            .is_some_and(|digest| {
                digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
            });
        if pending
            || matches!(
                key,
                "sessions" | "artifacts" | "memory" | "evolution" | "cache" | "capabilities"
            )
        {
            let dir = open_child(control, key, true)?
                .ok_or_else(|| io::Error::other("Project history changed during reset"))?;
            roots.push((entry, dir, pending));
        }
    }
    for (entry, directory, pending) in roots {
        clear_contents(&directory)?;
        if pending {
            unlink(control, entry, true)?;
        } else if entry == "artifacts" {
            // Project initialization reserves this directory for recovery records.
            if unsafe { libc::mkdirat(directory.as_raw_fd(), c"recovery".as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
            directory.sync_all()?;
        }
    }
    research.set_len(0)?;
    research.sync_all()?;
    control.sync_all()
}

#[cfg(target_vendor = "apple")]
fn rename_exclusive(
    from_dir: &File,
    from: &CString,
    to_dir: &File,
    to: &CString,
) -> io::Result<()> {
    // RENAME_EXCL prevents replacement of a concurrently created stage entry.
    let result = unsafe {
        libc::renameatx_np(
            from_dir.as_raw_fd(),
            from.as_ptr(),
            to_dir.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn rename_exclusive(
    from_dir: &File,
    from: &CString,
    to_dir: &File,
    to: &CString,
) -> io::Result<()> {
    // RENAME_NOREPLACE prevents replacement of a concurrently created stage entry.
    let result = unsafe {
        libc::renameat2(
            from_dir.as_raw_fd(),
            from.as_ptr(),
            to_dir.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn rename_exclusive(
    _from_dir: &File,
    _from: &CString,
    _to_dir: &File,
    _to: &CString,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exclusive Session staging is not supported on this platform",
    ))
}

pub(super) struct PinnedDeletion {
    control: File,
    sessions: File,
    source: Option<File>,
    stage: Option<File>,
    staged: Option<File>,
    mcp: Option<File>,
    session_name: String,
    stage_name: String,
}

impl PinnedDeletion {
    pub(super) fn open(
        control: File,
        sessions: File,
        session_name: &str,
        stage_name: &str,
    ) -> io::Result<Self> {
        let source = open_child(&sessions, session_name, true)?;
        let stage = open_child(&control, stage_name, true)?;
        let staged = if let Some(stage) = &stage {
            entries(stage, &["session"])?;
            open_child(stage, "session", true)?
        } else {
            None
        };
        if source.is_some() && staged.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Session and staged deletion both exist",
            ));
        }
        let mcp = match source.as_ref().or(staged.as_ref()) {
            Some(directory) => session_entries(directory)?,
            None => None,
        };
        Ok(Self {
            control,
            sessions,
            source,
            stage,
            staged,
            mcp,
            session_name: session_name.to_owned(),
            stage_name: stage_name.to_owned(),
        })
    }

    pub(super) fn pending(&self) -> bool {
        self.stage.is_some()
    }

    pub(super) fn control(&self) -> &File {
        &self.control
    }
    pub(super) fn sessions(&self) -> &File {
        &self.sessions
    }
    pub(super) fn exists(&self) -> bool {
        self.source.is_some() || self.stage.is_some()
    }

    pub(super) fn event_file(&self) -> io::Result<Option<File>> {
        let Some(session) = self.source.as_ref().or(self.staged.as_ref()) else {
            return Ok(None);
        };
        let event = open_child(session, "events.jsonl", false)?;
        if let Some(file) = &event {
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Session event is not a regular file",
                ));
            }
        } else if self.source.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Session event file is missing",
            ));
        }
        Ok(event)
    }

    pub(super) fn remove(
        mut self,
        expected_event: Option<&File>,
        expected_revision: Option<&crate::adapters::file_revision::FileRevision>,
    ) -> io::Result<()> {
        if self.stage.is_none() {
            let stage = name(&self.stage_name)?;
            // mkdirat cannot replace an existing path; a collision is an error.
            if unsafe { libc::mkdirat(self.control.as_raw_fd(), stage.as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.control.sync_all()?;
            self.stage = open_child(&self.control, &self.stage_name, true)?;
        }
        let stage = self
            .stage
            .as_ref()
            .ok_or_else(|| io::Error::other("created staging directory disappeared"))?;
        if let Some(source) = &self.source {
            let current = open_child(&self.sessions, &self.session_name, true)?
                .ok_or_else(|| io::Error::other("Session disappeared before staging"))?;
            if !same_file(source, &current)? {
                return Err(io::Error::other("Session directory changed before staging"));
            }
            let from = name(&self.session_name)?;
            let to = name("session")?;
            rename_exclusive(&self.sessions, &from, stage, &to)?;
            self.sessions.sync_all()?;
            stage.sync_all()?;
            self.staged = open_child(stage, "session", true)?;
            let moved = self
                .staged
                .as_ref()
                .ok_or_else(|| io::Error::other("staged Session disappeared"))?;
            if !same_file(source, moved)? {
                return Err(io::Error::other("Session directory changed during staging"));
            }
        }
        if let Some(staged) = &self.staged {
            let settings = session_entries(staged)?;
            match (&self.mcp, &settings) {
                (Some(old), Some(new)) if same_file(old, new)? => {}
                (None, None) => {}
                _ => {
                    return Err(io::Error::other(
                        "Session MCP settings changed during deletion",
                    ));
                }
            }
            let current = open_child(staged, "events.jsonl", false)?;
            match (expected_event, current.as_ref()) {
                (Some(old), Some(new))
                    if same_file(old, new)?
                        && new.metadata()?.is_file()
                        && expected_revision
                            == Some(&crate::adapters::file_revision::FileRevision::of(
                                &new.metadata()?,
                            )?) =>
                {
                    unlink(staged, "events.jsonl", false)?;
                    staged.sync_all()?;
                }
                (None, None) => {}
                _ => return Err(io::Error::other("Session event changed during deletion")),
            }
            if settings.is_some() {
                unlink(staged, "mcp.json", false)?;
                staged.sync_all()?;
            }
            let current = open_child(stage, "session", true)?
                .ok_or_else(|| io::Error::other("staged Session disappeared"))?;
            if !same_file(staged, &current)? {
                return Err(io::Error::other("staged Session directory changed"));
            }
            unlink(stage, "session", true)?;
            stage.sync_all()?;
        }
        let current = open_child(&self.control, &self.stage_name, true)?
            .ok_or_else(|| io::Error::other("staging directory disappeared"))?;
        if !same_file(stage, &current)? {
            return Err(io::Error::other("staging directory changed"));
        }
        entries(stage, &[])?;
        unlink(&self.control, &self.stage_name, true)?;
        self.control.sync_all()?;
        Ok(())
    }
}
