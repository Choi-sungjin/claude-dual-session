//! 디렉터리·jsonl 변경 감시.
//! Linux는 inotify, macOS는 kqueue vnode. 외부 크레이트 없음.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    pub const IN_MODIFY: u32 = 0x0000_0002;
    pub const IN_MOVED_TO: u32 = 0x0000_0080;
    pub const IN_CREATE: u32 = 0x0000_0100;
    const IN_NONBLOCK: i32 = 0o0004_000;
    const IN_CLOEXEC: i32 = 0o2000_000;
    const POLLIN: i16 = 0x0001;
    const WATCH_MASK: u32 = IN_MODIFY | IN_CREATE | IN_MOVED_TO;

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

    pub struct DirWatcher {
        fd: i32,
        wd_to_dir: HashMap<i32, PathBuf>,
        dir_to_wd: HashMap<PathBuf, i32>,
    }

    impl DirWatcher {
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

        pub fn watch_dir(&mut self, dir: &Path) -> bool {
            if self.dir_to_wd.contains_key(dir) {
                return true;
            }
            let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
                return false;
            };
            let wd = unsafe { inotify_add_watch(self.fd, cpath.as_ptr(), WATCH_MASK) };
            if wd < 0 {
                return false;
            }
            self.wd_to_dir.insert(wd, dir.to_path_buf());
            self.dir_to_wd.insert(dir.to_path_buf(), wd);
            true
        }

        pub fn wait_events(&mut self, timeout_ms: i32) -> Vec<PathBuf> {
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
                            out.push(dir.join(name.as_ref()));
                        }
                    }
                }
            }
            out
        }
    }

    impl Drop for DirWatcher {
        fn drop(&mut self) {
            if self.fd >= 0 {
                unsafe {
                    close(self.fd);
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    const O_EVTONLY: i32 = 0x8000;
    const EVFILT_VNODE: i16 = -4;
    const EV_ADD: u16 = 0x0001;
    const EV_ENABLE: u16 = 0x0004;
    const EV_CLEAR: u16 = 0x0020;
    const EV_ERROR: u16 = 0x4000;
    const NOTE_DELETE: u32 = 0x0001;
    const NOTE_WRITE: u32 = 0x0002;
    const NOTE_EXTEND: u32 = 0x0004;
    const NOTE_RENAME: u32 = 0x0020;
    const NOTE_REVOKE: u32 = 0x0040;
    const WATCH_NOTES: u32 = NOTE_DELETE | NOTE_WRITE | NOTE_EXTEND | NOTE_RENAME | NOTE_REVOKE;

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Kevent {
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: isize,
        udata: *mut std::ffi::c_void,
    }

    #[repr(C)]
    struct TimeSpec {
        tv_sec: i64,
        tv_nsec: i64,
    }

    extern "C" {
        fn kqueue() -> i32;
        fn kevent(
            kq: i32,
            changelist: *const Kevent,
            nchanges: i32,
            eventlist: *mut Kevent,
            nevents: i32,
            timeout: *const TimeSpec,
        ) -> i32;
        fn open(path: *const i8, flags: i32, ...) -> i32;
        fn close(fd: i32) -> i32;
    }

    struct Watched {
        path: PathBuf,
        is_dir: bool,
    }

    pub struct DirWatcher {
        kq: i32,
        by_fd: HashMap<i32, Watched>,
        by_path: HashMap<PathBuf, i32>,
    }

    impl DirWatcher {
        pub fn new() -> Result<Self, String> {
            let kq = unsafe { kqueue() };
            if kq < 0 {
                return Err("kqueue failed".into());
            }
            Ok(Self {
                kq,
                by_fd: HashMap::new(),
                by_path: HashMap::new(),
            })
        }

        fn add_path(&mut self, path: &Path, is_dir: bool) -> bool {
            if self.by_path.contains_key(path) {
                return true;
            }
            let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
                return false;
            };
            let fd = unsafe { open(cpath.as_ptr(), O_EVTONLY) };
            if fd < 0 {
                return false;
            }
            let ev = Kevent {
                ident: fd as usize,
                filter: EVFILT_VNODE,
                flags: EV_ADD | EV_ENABLE | EV_CLEAR,
                fflags: WATCH_NOTES,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            let rc = unsafe { kevent(self.kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if rc < 0 {
                unsafe { close(fd) };
                return false;
            }
            self.by_fd.insert(fd, Watched {
                path: path.to_path_buf(),
                is_dir,
            });
            self.by_path.insert(path.to_path_buf(), fd);
            true
        }

        pub fn watch_dir(&mut self, dir: &Path) -> bool {
            if !dir.is_dir() {
                return false;
            }
            let ok = self.add_path(dir, true);
            if let Ok(rd) = std::fs::read_dir(dir) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("jsonl") && p.is_file() {
                        let _ = self.add_path(&p, false);
                    }
                }
            }
            ok
        }

        fn drop_fd(&mut self, fd: i32) {
            if let Some(w) = self.by_fd.remove(&fd) {
                self.by_path.remove(&w.path);
            }
            unsafe { close(fd) };
        }

        pub fn wait_events(&mut self, timeout_ms: i32) -> Vec<PathBuf> {
            let ts = TimeSpec {
                tv_sec: (timeout_ms / 1000) as i64,
                tv_nsec: ((timeout_ms % 1000) as i64) * 1_000_000,
            };
            let mut evs = [Kevent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            }; 64];
            let n = unsafe { kevent(self.kq, std::ptr::null(), 0, evs.as_mut_ptr(), evs.len() as i32, &ts) };
            if n <= 0 {
                return Vec::new();
            }
            let mut out = Vec::new();
            let mut dirs = Vec::new();
            let mut dead = Vec::new();
            for ev in evs.iter().take(n as usize) {
                let fd = ev.ident as i32;
                if (ev.flags & EV_ERROR) != 0 {
                    dead.push(fd);
                    continue;
                }
                let Some(w) = self.by_fd.get(&fd) else {
                    continue;
                };
                if (ev.fflags & (NOTE_DELETE | NOTE_RENAME | NOTE_REVOKE)) != 0 {
                    dead.push(fd);
                    continue;
                }
                if w.is_dir {
                    dirs.push(w.path.clone());
                } else {
                    out.push(w.path.clone());
                }
            }
            for fd in dead {
                self.drop_fd(fd);
            }
            for dir in dirs {
                let _ = self.watch_dir(&dir);
                out.push(dir.clone());
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                            out.push(p);
                        }
                    }
                }
            }
            out
        }
    }

    impl Drop for DirWatcher {
        fn drop(&mut self) {
            let fds: Vec<i32> = self.by_fd.keys().copied().collect();
            for fd in fds {
                unsafe { close(fd) };
            }
            if self.kq >= 0 {
                unsafe { close(self.kq) };
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::DirWatcher;

#[cfg(target_os = "macos")]
pub use macos::DirWatcher;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub struct DirWatcher;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl DirWatcher {
    pub fn new() -> Result<Self, String> {
        Err("파일 감시는 Linux(inotify)와 macOS(kqueue)만 지원합니다".into())
    }

    pub fn watch_dir(&mut self, _dir: &Path) -> bool {
        false
    }

    pub fn wait_events(&mut self, _timeout_ms: i32) -> Vec<PathBuf> {
        Vec::new()
    }
}
