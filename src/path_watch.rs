//! Wake when a directory's entries change: kqueue on macOS, inotify on
//! Linux. Callers look again after each wake; the watch is armed before
//! that, so no change after the look goes unnoticed.
#[cfg(target_os = "linux")]
pub use linux::PathWatch;
#[cfg(target_os = "macos")]
pub use mac::PathWatch;

/// A borrowed descriptor for `AsyncFd`.
struct RawFd(std::os::fd::RawFd);
impl std::os::fd::AsRawFd for RawFd {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.0
    }
}

/// Block until `fd` is readable.
#[cfg(target_os = "linux")]
fn block_readable(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    loop {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // One pollfd, alive for the call; no time limit.
        if unsafe { libc::poll(&mut poll, 1, -1) } >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::RawFd;
    use anyhow::{Result, bail, ensure};
    use std::{
        ffi::CString,
        path::{Path, PathBuf},
    };

    fn kqueue() -> Result<std::os::fd::OwnedFd> {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::kqueue() };
        ensure!(fd >= 0, "kqueue: {}", std::io::Error::last_os_error());
        // A new descriptor that nothing else owns.
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }

    fn event(ident: usize, filter: i16, flags: u16, fflags: u32) -> libc::kevent {
        // A plain C struct; all zero is a valid value.
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        event.ident = ident;
        event.filter = filter;
        event.flags = flags;
        event.fflags = fflags;
        event
    }

    /// Wakes when a directory's entries change: `target`, or while it does not
    /// exist yet its nearest existing ancestor (kqueue `EVFILT_VNODE`). A
    /// file written in place of another (rename), created or removed in it
    /// counts. Callers look again after each wake: the watch is armed before
    /// that, so no change after the look goes unnoticed.
    pub struct PathWatch {
        target: PathBuf,
        queue: std::os::fd::OwnedFd,
        watched: Option<std::os::fd::OwnedFd>,
    }

    impl PathWatch {
        pub fn new(target: &Path) -> Result<Self> {
            let mut watch = Self {
                target: target.to_owned(),
                queue: kqueue()?,
                watched: None,
            };
            watch.arm()?;
            Ok(watch)
        }

        fn arm(&mut self) -> Result<()> {
            use std::os::fd::{AsRawFd, FromRawFd};
            use std::os::unix::ffi::OsStrExt;
            // Closing the old directory removes its event.
            self.watched = None;
            for path in self.target.ancestors() {
                if path.as_os_str().is_empty() {
                    continue;
                }
                let name = CString::new(path.as_os_str().as_bytes())?;
                let fd = unsafe { libc::open(name.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
                if fd < 0 {
                    continue;
                }
                // A new descriptor that nothing else owns.
                let directory = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
                let change = event(
                    fd as usize,
                    libc::EVFILT_VNODE,
                    libc::EV_ADD | libc::EV_CLEAR,
                    libc::NOTE_WRITE | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE,
                );
                // `change` outlives the call.
                let status = unsafe {
                    libc::kevent(
                        self.queue.as_raw_fd(),
                        &change,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                ensure!(
                    status == 0,
                    "watch {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                );
                self.watched = Some(directory);
                return Ok(());
            }
            bail!("nothing to watch for {}", self.target.display())
        }

        /// Take every waiting event; block for the first when `block`.
        fn drain(&self, block: bool) -> Result<usize> {
            use std::os::fd::AsRawFd;
            let zero = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let mut taken = 0;
            loop {
                let mut happened = [event(0, 0, 0, 0); 8];
                let timeout = if block && taken == 0 {
                    std::ptr::null()
                } else {
                    &zero
                };
                // The buffer and `zero` outlive the call.
                let count = unsafe {
                    libc::kevent(
                        self.queue.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        happened.as_mut_ptr(),
                        happened.len() as i32,
                        timeout,
                    )
                };
                if count < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(error.into());
                }
                if count == 0 {
                    return Ok(taken);
                }
                taken += count as usize;
            }
        }

        /// Block until something changed (for threads without a runtime).
        pub fn wait(&mut self) -> Result<()> {
            self.drain(true)?;
            self.arm()
        }

        /// Wait until something changed.
        pub async fn changed(&mut self) -> Result<()> {
            use std::os::fd::AsRawFd;
            let queue = tokio::io::unix::AsyncFd::with_interest(
                RawFd(self.queue.as_raw_fd()),
                tokio::io::Interest::READABLE,
            )?;
            loop {
                let mut ready = queue.readable().await?;
                let taken = self.drain(false)?;
                ready.clear_ready();
                if taken > 0 {
                    break;
                }
            }
            drop(queue);
            self.arm()
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::RawFd;
    use anyhow::{Context, Result, bail};
    use std::{
        ffi::CString,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        path::{Path, PathBuf},
    };

    const MASK: u32 = libc::IN_CREATE
        | libc::IN_MOVED_TO
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_CLOSE_WRITE;

    /// Wakes when a directory's entries change: `target`, or while it does
    /// not exist yet its nearest existing ancestor (inotify).
    pub struct PathWatch {
        target: PathBuf,
        inotify: OwnedFd,
        /// The watched path and its watch descriptor.
        watched: Option<(PathBuf, i32)>,
    }

    impl PathWatch {
        pub fn new(target: &Path) -> Result<Self> {
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            anyhow::ensure!(fd >= 0, "inotify: {}", std::io::Error::last_os_error());
            let mut watch = Self {
                target: target.to_owned(),
                // A new descriptor that nothing else owns.
                inotify: unsafe { OwnedFd::from_raw_fd(fd) },
                watched: None,
            };
            watch.arm()?;
            Ok(watch)
        }

        fn arm(&mut self) -> Result<()> {
            use std::os::unix::ffi::OsStrExt;
            for path in self.target.ancestors() {
                if path.as_os_str().is_empty() || !path.exists() {
                    continue;
                }
                if self.watched.as_ref().is_some_and(|(p, _)| p == path) {
                    return Ok(());
                }
                let name = CString::new(path.as_os_str().as_bytes())?;
                let wd = unsafe {
                    libc::inotify_add_watch(self.inotify.as_raw_fd(), name.as_ptr(), MASK)
                };
                if wd < 0 {
                    continue;
                }
                if let Some((_, old)) = self.watched.take()
                    && old != wd
                {
                    // Its IN_IGNORED event is not counted as a change.
                    unsafe { libc::inotify_rm_watch(self.inotify.as_raw_fd(), old) };
                }
                self.watched = Some((path.to_owned(), wd));
                return Ok(());
            }
            bail!("nothing to watch for {}", self.target.display())
        }

        /// Read every waiting event; the number that were changes.
        fn drain(&self) -> Result<usize> {
            let mut changes = 0;
            let mut buffer = [0u8; 4096];
            loop {
                // A non-blocking descriptor; the buffer outlives the call.
                let count = unsafe {
                    libc::read(
                        self.inotify.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if count < 0 {
                    let error = std::io::Error::last_os_error();
                    match error.raw_os_error() {
                        Some(libc::EAGAIN) => return Ok(changes),
                        Some(libc::EINTR) => continue,
                        _ => return Err(error).context("read inotify events"),
                    }
                }
                let mut offset = 0;
                let header = std::mem::size_of::<libc::inotify_event>();
                while offset + header <= count as usize {
                    // The kernel writes whole events.
                    let event: libc::inotify_event =
                        unsafe { std::ptr::read_unaligned(buffer[offset..].as_ptr().cast()) };
                    if event.mask & libc::IN_IGNORED == 0 {
                        changes += 1;
                    }
                    offset += header + event.len as usize;
                }
            }
        }

        /// Block until something changed (for threads without a runtime).
        pub fn wait(&mut self) -> Result<()> {
            loop {
                super::block_readable(self.inotify.as_raw_fd())?;
                if self.drain()? > 0 {
                    break;
                }
            }
            self.arm()
        }

        /// Wait until something changed.
        pub async fn changed(&mut self) -> Result<()> {
            let fd = tokio::io::unix::AsyncFd::with_interest(
                RawFd(self.inotify.as_raw_fd()),
                tokio::io::Interest::READABLE,
            )?;
            loop {
                let mut ready = fd.readable().await?;
                let changes = self.drain()?;
                ready.clear_ready();
                if changes > 0 {
                    break;
                }
            }
            drop(fd);
            self.arm()
        }
    }
}

/// Wait until `path` exists.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub async fn appears(path: &std::path::Path) -> anyhow::Result<()> {
    let mut watch = PathWatch::new(path)?;
    while !path.exists() {
        watch.changed().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_watch_wakes_when_the_directory_appears_and_changes() {
        let root = tempfile::tempdir().unwrap();
        let identity = root.path().join("Teleport/host");
        let mut watch = PathWatch::new(&identity).unwrap();
        // Not there yet: the nearest ancestor is watched.
        std::fs::create_dir(root.path().join("Teleport")).unwrap();
        watch.changed().await.unwrap();
        std::fs::create_dir(&identity).unwrap();
        watch.changed().await.unwrap();
        // Now the directory itself: a file renamed into it wakes it.
        std::fs::write(root.path().join("access.json.tmp"), b"{}").unwrap();
        std::fs::rename(
            root.path().join("access.json.tmp"),
            identity.join("access.json"),
        )
        .unwrap();
        watch.changed().await.unwrap();
        // The same for a thread without a runtime.
        std::fs::write(identity.join("other"), b"").unwrap();
        tokio::task::spawn_blocking(move || watch.wait())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn waiting_for_a_path_ends_when_it_appears() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("run/pipewire-0");
        let waiting = appears(&socket);
        let mut waiting = std::pin::pin!(waiting);
        use futures_util::FutureExt;
        assert!((&mut waiting).now_or_never().is_none());
        std::fs::create_dir(root.path().join("run")).unwrap();
        std::fs::write(&socket, b"").unwrap();
        waiting.await.unwrap();
        // There already: no wait.
        appears(&socket).await.unwrap();
    }
}
