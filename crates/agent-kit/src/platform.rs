use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;

#[cfg(target_os = "linux")]
pub(crate) const PASS_THROUGH: libc::c_int = libc::O_DIRECTORY | libc::O_PATH;
#[cfg(target_os = "macos")]
pub(crate) const PASS_THROUGH: libc::c_int = libc::O_SEARCH;

/// Returns the address of this thread's `errno`.
pub(crate) fn errno() -> *mut libc::c_int {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    unsafe {
        libc::__error()
    }
}

/// Fills `bytes`, at most 256 of them, from the kernel's random source.
pub(crate) fn random_bytes(bytes: &mut [u8]) -> io::Result<()> {
    if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Opens a reference to `name` in `dir` that neither reads, writes nor follows a link.
#[cfg(target_os = "linux")]
pub(crate) fn open_reference(dir: &OwnedFd, name: &CString) -> io::Result<OwnedFd> {
    crate::local_tools::open_at(Some(dir), name, libc::O_PATH | libc::O_NOFOLLOW, 0)
}

/// Refuses: only Linux has a file reference that opens nothing.
#[cfg(not(target_os = "linux"))]
pub(crate) fn open_reference(_dir: &OwnedFd, _name: &CString) -> io::Result<OwnedFd> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "it cannot be replaced, and it is not written in place on this system",
    ))
}

/// Keeps this user's other processes from reading this process's memory and environment.
#[cfg(target_os = "linux")]
pub(crate) fn protect_memory() -> io::Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Refuses: only Linux has the protection a key-holding process relies on.
#[cfg(not(target_os = "linux"))]
pub(crate) fn protect_memory() -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Returns the read and write ends of a pipe no other child process can inherit.
#[cfg(target_os = "linux")]
pub(crate) fn private_pipe() -> io::Result<(File, File)> {
    use std::os::fd::FromRawFd;
    let mut ends = [-1; 2];
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) })
}

/// Refuses: only Linux makes such a pipe in one step.
#[cfg(not(target_os = "linux"))]
pub(crate) fn private_pipe() -> io::Result<(File, File)> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Opens `path` with `flags`, without following a link.
    fn open(path: &std::path::Path, flags: libc::c_int) -> io::Result<OwnedFd> {
        let path = CString::new(path.to_str().unwrap()).unwrap();
        crate::local_tools::open_at(None, &path, flags | libc::O_NOFOLLOW, 0)
    }

    #[test]
    fn a_folder_to_pass_through_needs_no_read_permission_and_is_never_a_link_or_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let closed = dir.path().join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("f"), "x").unwrap();
        std::os::unix::fs::symlink(&closed, dir.path().join("link")).unwrap();
        assert!(open(&dir.path().join("link"), PASS_THROUGH).is_err());
        assert!(open(&closed.join("f"), PASS_THROUGH).is_err());
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o100)).unwrap();
        let passed = open(&closed, PASS_THROUGH).unwrap();
        crate::local_tools::open_at(Some(&passed), &CString::new("f").unwrap(), 0, 0).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn random_bytes_fill_the_whole_buffer_and_differ() {
        let (mut a, mut b) = ([0u8; 64], [0u8; 64]);
        random_bytes(&mut a).unwrap();
        random_bytes(&mut b).unwrap();
        assert_ne!(a, b);
        assert!(a[32..].iter().any(|x| *x != 0));
        assert!(random_bytes(&mut [0u8; 257]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn neither_end_of_a_private_pipe_is_inherited() {
        use std::os::fd::AsRawFd;
        let (read, write) = private_pipe().unwrap();
        for end in [read.as_raw_fd(), write.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(end, libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn what_has_no_safe_counterpart_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), "x").unwrap();
        let folder = open(&dir.path().canonicalize().unwrap(), PASS_THROUGH).unwrap();
        assert!(open_reference(&folder, &CString::new("f").unwrap()).is_err());
        assert!(protect_memory().is_err());
        assert!(private_pipe().is_err());
    }
}
