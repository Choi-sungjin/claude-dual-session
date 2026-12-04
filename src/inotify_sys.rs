use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
const IN_NONBLOCK: i32 = 0o0004_000;
const IN_CLOEXEC: i32 = 0o2000_000;
const POLLIN: i16 = 0x0001;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct RawInotifyEvent {
    wd: i32,
    mask: u32,
    cookie: u32,
    len: u32,
}

extern "C" {
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, pathname: *const i8, mask: u32) -> i32;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}

pub struct InotifyWatcher {
    fd: i32,
    wd_to_dir: HashMap<i32, PathBuf>,
    dir_to_wd: HashMap<PathBuf, i32>,
}

impl InotifyWatcher {
    pub fn new() -> Result<Self, String> {
        let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
        if fd < 0 {
            return Err("inotify_init1 failed".into());
        }
        Ok(Self {
            fd,
            wd_to_dir: HashMap::new(),
            dir_to_wd: HashMap::new(),
        })
    }

    pub fn watch_dir(&mut self, dir: &Path, mask: u32) -> bool {
        if self.dir_to_wd.contains_key(dir) {
            return true;
        }
        let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
            return false;
        };
        let wd = unsafe { inotify_add_watch(self.fd, cpath.as_ptr(), mask) };
        if wd < 0 {
            return false;
        }
        self.wd_to_dir.insert(wd, dir.to_path_buf());
        self.dir_to_wd.insert(dir.to_path_buf(), wd);
        true
    }

    /// Blocks in the kernel until events arrive or `timeout_ms` elapses.
    /// Returns changed full paths (files or newly created subdirectories).
    pub fn wait_events(&mut self, timeout_ms: i32) -> Vec<(PathBuf, u32)> {
        let mut pfd = PollFd {
            fd: self.fd,
            events: POLLIN,
            revents: 0,
        };
        let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if rc <= 0 || (pfd.revents & POLLIN) == 0 {
            return Vec::new();
        }

        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe { read(self.fd, buf.as_mut_ptr() as *mut std::ffi::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let n = n as usize;
            let mut offset = 0usize;
            let hdr_size = std::mem::size_of::<RawInotifyEvent>();
            while offset + hdr_size <= n {
                let ev = unsafe { &*(buf.as_ptr().add(offset) as *const RawInotifyEvent) };
                offset += hdr_size;
                let name_len = ev.len as usize;
                if offset + name_len > n {
                    break;
                }
                let name_bytes = &buf[offset..offset + name_len];
                offset += name_len;

                let nul_pos = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_len);
                let name = String::from_utf8_lossy(&name_bytes[..nul_pos]);
                if !name.is_empty() {
                    if let Some(dir) = self.wd_to_dir.get(&ev.wd) {
                        out.push((dir.join(name.as_ref()), ev.mask));
                    }
                }
            }
        }
        out
    }
}

impl Drop for InotifyWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                close(self.fd);
            }
        }
    }
}
