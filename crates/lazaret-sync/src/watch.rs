//! Noticing changes in the maps, so they are scanned soon; the full rescan catches the rest.
//! Linux: inotify, one watch per directory. macOS: FSEvents, one stream per map.

use std::collections::BTreeSet;
use std::os::fd::OwnedFd;

use rustix::io::Errno;

#[cfg(target_os = "linux")]
pub use linux::Watcher;
#[cfg(target_os = "macos")]
pub use macos::Watcher;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::HashMap;
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};

    use crate::engine::POLL;

    pub struct Watcher {
        fd: OwnedFd,
        pub warned: bool,
        wds: HashMap<i32, (usize, Vec<u8>)>,
        buf: Vec<MaybeUninit<u8>>,
    }

    impl Watcher {
        pub fn new() -> Result<Watcher, String> {
            let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
                .map_err(|e| format!("inotify: {e}"))?;
            Ok(Watcher {
                fd,
                warned: false,
                wds: HashMap::new(),
                buf: vec![MaybeUninit::uninit(); 64 * 1024],
            })
        }

        /// Watches the directory open as `dir`: by its descriptor, never by a path the peer
        /// could swap for a symlink.
        pub fn add(&mut self, map: usize, dir: &OwnedFd, rel: &[u8]) -> Result<(), Errno> {
            let path = format!("/proc/self/fd/{}", dir.as_raw_fd());
            let flags = WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MODIFY
                | WatchFlags::CLOSE_WRITE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::ATTRIB
                | WatchFlags::ONLYDIR;
            let wd = inotify::add_watch(&self.fd, path, flags)?;
            self.wds.insert(wd, (map, rel.to_vec()));
            Ok(())
        }

        /// Waits a little for events; marks the directories they happened in.
        pub fn wait(&mut self, dirty: &mut BTreeSet<(usize, Vec<u8>)>, full: &mut [bool]) -> bool {
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: POLL.as_nanos() as _,
            };
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            if !matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0) {
                return false;
            }
            let mut any = false;
            let mut reader = inotify::Reader::new(&self.fd, &mut self.buf);
            while let Ok(ev) = reader.next() {
                any = true;
                let flags = ev.events();
                if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                    full.iter_mut().for_each(|f| *f = true);
                    continue;
                }
                if flags.contains(ReadFlags::IGNORED) {
                    self.wds.remove(&ev.wd());
                    continue;
                }
                if let Some((m, rel)) = self.wds.get(&ev.wd()) {
                    dirty.insert((*m, rel.clone()));
                }
            }
            any
        }
    }
}

/// FSEvents, one stream per map on the folder's real path, reporting directories. Event
/// paths only say which directory to scan again; scans still go through Root.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos {
    use super::*;
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr::{self, NonNull};
    use std::sync::{Arc, Condvar, Mutex};

    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2_core_foundation::{CFArray, CFString};
    use objc2_core_services::{
        ConstFSEventStreamRef, FSEventStreamContext, FSEventStreamCreate, FSEventStreamEventFlags,
        FSEventStreamEventId, FSEventStreamInvalidate, FSEventStreamRef, FSEventStreamRelease,
        FSEventStreamSetDispatchQueue, FSEventStreamStart, FSEventStreamStop,
        kFSEventStreamCreateFlagNoDefer, kFSEventStreamCreateFlagWatchRoot,
        kFSEventStreamEventFlagKernelDropped, kFSEventStreamEventFlagMustScanSubDirs,
        kFSEventStreamEventFlagRootChanged, kFSEventStreamEventFlagUserDropped,
    };

    use crate::engine::POLL;

    const SINCE_NOW: FSEventStreamEventId = u64::MAX;
    /// Seconds FSEvents may collect events before it calls us.
    const LATENCY: f64 = 0.05;

    #[derive(Default)]
    struct Pending {
        dirty: BTreeSet<(usize, Vec<u8>)>,
        full: BTreeSet<usize>,
    }

    type Shared = Arc<(Mutex<Pending>, Condvar)>;

    /// What a stream's callback gets: which map, its folder's real path, where to put events.
    struct Info {
        map: usize,
        root: Vec<u8>,
        shared: Shared,
    }

    struct Stream {
        stream: FSEventStreamRef,
        _info: Box<Info>,
    }

    pub struct Watcher {
        pub warned: bool,
        queue: DispatchRetained<DispatchQueue>,
        shared: Shared,
        streams: Vec<Stream>,
        watched: BTreeSet<usize>,
    }

    impl Watcher {
        pub fn new() -> Result<Watcher, String> {
            Ok(Watcher {
                warned: false,
                queue: DispatchQueue::new("lazaret.sync.watch", None),
                shared: Arc::default(),
                streams: Vec::new(),
                watched: BTreeSet::new(),
            })
        }

        /// The first call for a map (its root, `rel` "") starts watching the whole folder.
        pub fn add(&mut self, map: usize, dir: &OwnedFd, rel: &[u8]) -> Result<(), Errno> {
            if !rel.is_empty() || self.watched.contains(&map) {
                return Ok(());
            }
            let root = rustix::fs::getpath(dir)?.into_bytes();
            let path = std::str::from_utf8(&root).map_err(|_| Errno::ILSEQ)?;
            let paths = CFArray::from_retained_objects(&[CFString::from_str(path)]);
            let mut info = Box::new(Info {
                map,
                root,
                shared: Arc::clone(&self.shared),
            });
            let mut context = FSEventStreamContext {
                version: 0,
                info: ptr::from_mut(&mut *info).cast(),
                retain: None,
                release: None,
                copyDescription: None,
            };
            // SAFETY: `info` lives in self.streams until the stream is stopped and released
            // (Drop), and the callback only reads it.
            let stream = unsafe {
                FSEventStreamCreate(
                    None,
                    Some(callback),
                    &mut context,
                    (*paths).as_ref(),
                    SINCE_NOW,
                    LATENCY,
                    kFSEventStreamCreateFlagNoDefer | kFSEventStreamCreateFlagWatchRoot,
                )
            };
            if stream.is_null() {
                return Err(Errno::INVAL);
            }
            // SAFETY: a valid stream; events arrive on our serial queue.
            let started = unsafe {
                FSEventStreamSetDispatchQueue(stream, Some(&self.queue));
                FSEventStreamStart(stream)
            };
            self.streams.push(Stream {
                stream,
                _info: info,
            });
            if !started {
                return Err(Errno::INVAL);
            }
            self.watched.insert(map);
            Ok(())
        }

        /// Waits a little for events; marks the directories they happened in.
        pub fn wait(&mut self, dirty: &mut BTreeSet<(usize, Vec<u8>)>, full: &mut [bool]) -> bool {
            let (lock, cond) = &*self.shared;
            let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
            if p.dirty.is_empty() && p.full.is_empty() {
                p = cond
                    .wait_timeout(p, POLL)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            let any = !p.dirty.is_empty() || !p.full.is_empty();
            dirty.append(&mut p.dirty);
            for m in std::mem::take(&mut p.full) {
                if let Some(f) = full.get_mut(m) {
                    *f = true;
                }
            }
            any
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            for s in &self.streams {
                // SAFETY: valid streams, stopped and released once.
                unsafe {
                    FSEventStreamStop(s.stream);
                    FSEventStreamInvalidate(s.stream);
                    FSEventStreamRelease(s.stream);
                }
            }
            // A callback already running ends before the Info boxes go.
            self.queue.exec_sync(|| {});
        }
    }

    /// Called on the queue with event paths as C strings.
    unsafe extern "C-unwind" fn callback(
        _stream: ConstFSEventStreamRef,
        info: *mut c_void,
        count: usize,
        paths: NonNull<c_void>,
        flags: NonNull<FSEventStreamEventFlags>,
        _ids: NonNull<FSEventStreamEventId>,
    ) {
        // SAFETY: info is the Box<Info> given at creation; FSEvents passes `count` paths and
        // flags.
        let (info, paths, flags) = unsafe {
            (
                &*info.cast::<Info>(),
                std::slice::from_raw_parts(paths.cast::<*const c_char>().as_ptr(), count),
                std::slice::from_raw_parts(flags.as_ptr(), count),
            )
        };
        let rescan = kFSEventStreamEventFlagMustScanSubDirs
            | kFSEventStreamEventFlagUserDropped
            | kFSEventStreamEventFlagKernelDropped
            | kFSEventStreamEventFlagRootChanged;
        let (lock, cond) = &*info.shared;
        let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
        for (&path, &flag) in paths.iter().zip(flags) {
            // SAFETY: a valid C string from FSEvents.
            let path = unsafe { CStr::from_ptr(path) }.to_bytes();
            match relative(&info.root, path) {
                Some(rel) if flag & rescan == 0 => {
                    p.dirty.insert((info.map, rel));
                }
                _ => {
                    p.full.insert(info.map);
                }
            }
        }
        cond.notify_one();
    }

    /// `path` inside `root`, as the engine names directories ("" for the root).
    fn relative(root: &[u8], path: &[u8]) -> Option<Vec<u8>> {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        let rest = path.strip_prefix(root)?;
        if rest.is_empty() {
            return Some(Vec::new());
        }
        let rel = rest.strip_prefix(b"/")?;
        crate::path::valid(rel).then(|| rel.to_vec())
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn relative_paths() {
            let r = |p: &str| super::relative(b"/m/proj", p.as_bytes());
            assert_eq!(r("/m/proj"), Some(b"".to_vec()));
            assert_eq!(r("/m/proj/"), Some(b"".to_vec()));
            assert_eq!(r("/m/proj/a/b/"), Some(b"a/b".to_vec()));
            assert_eq!(r("/m/project/a"), None);
            assert_eq!(r("/m/other"), None);
            assert_eq!(r("/m/proj//a"), None);
        }
    }
}
