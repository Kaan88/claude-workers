//! Poll the child pipes on the worker that owns them. Dropping a run closes both ends
//! on our side even if an SSH helper inherited an output handle.

use std::io::{self, Read};

#[cfg(windows)]
pub(super) fn read_available(
    pipe: &mut (impl Read + std::os::windows::io::AsRawHandle),
    buffer: &mut [u8],
) -> io::Result<Option<usize>> {
    use std::ptr::null_mut;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0;
    // SAFETY: the pipe owns this handle. Only the byte-count destination is used.
    let ok = unsafe { PeekNamedPipe(pipe.as_raw_handle(), null_mut(), 0, null_mut(), &mut available, null_mut()) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::BrokenPipe { Ok(Some(0)) } else { Err(error) };
    }
    let count = buffer.len().min(available as usize);
    if count == 0 {
        return Ok(None);
    }
    pipe.read(&mut buffer[..count]).map(Some)
}

#[cfg(unix)]
pub(super) fn read_available(
    pipe: &mut (impl Read + std::os::fd::AsRawFd),
    buffer: &mut [u8],
) -> io::Result<Option<usize>> {
    let mut fd = libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: fd is one live pollfd and the timeout is zero. HUP also wakes poll.
    match unsafe { libc::poll(&mut fd, 1, 0) } {
        0 => Ok(None),
        -1 => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(None)
            } else {
                Err(error)
            }
        }
        _ => pipe.read(buffer).map(Some),
    }
}
