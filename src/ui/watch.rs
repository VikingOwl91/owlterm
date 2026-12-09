//! Watches the config file with inotify. It watches the file's directory,
//! not the file: editors that save by renaming a new file over the old
//! one would end a watch on the file. While the directory does not exist,
//! it watches the nearest one above it that does, until the path appears.

use std::ffi::OsStr;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, InotifyEvent, WatchDescriptor};

const FILE: &str = "config.toml";

pub struct Watch {
    inotify: Inotify,
    /// The config directory.
    dir: PathBuf,
    /// The watch and the directory it is on: `dir` or one above it.
    watched: Option<(WatchDescriptor, PathBuf)>,
}

impl Watch {
    pub fn new(dir: PathBuf) -> nix::Result<Watch> {
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?;
        let mut watch = Watch {
            inotify,
            dir,
            watched: None,
        };
        // A watch that watches nothing would miss every save: the caller
        // falls back to looking at the file.
        watch.arm()?;
        Ok(watch)
    }

    /// The inotify descriptor again, for an event loop to wait on.
    pub fn fd(&self) -> std::io::Result<OwnedFd> {
        self.inotify.as_fd().try_clone_to_owned()
    }

    /// Watches the config directory, or the nearest one above it; the
    /// last error if none can be watched (no more watches, say).
    fn arm(&mut self) -> nix::Result<()> {
        if let Some((wd, _)) = self.watched.take() {
            // Fails if the directory is gone, which ended the watch.
            let _ = self.inotify.rm_watch(wd);
        }
        let gone = AddWatchFlags::IN_DELETE_SELF | AddWatchFlags::IN_MOVE_SELF;
        let appears = AddWatchFlags::IN_CREATE | AddWatchFlags::IN_MOVED_TO;
        let mut error = Errno::ENOENT;
        for dir in self.dir.ancestors() {
            let mask = if dir == self.dir {
                appears
                    | AddWatchFlags::IN_CLOSE_WRITE
                    | AddWatchFlags::IN_DELETE
                    | AddWatchFlags::IN_MOVED_FROM
            } else {
                appears
            } | gone
                | AddWatchFlags::IN_ONLYDIR;
            match self.inotify.add_watch(dir, mask) {
                Ok(wd) => {
                    self.watched = Some((wd, dir.to_owned()));
                    return Ok(());
                }
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    /// Watches again after the watched directory changed; says so if
    /// nothing can be watched any more.
    fn rearm(&mut self) {
        if let Err(e) = self.arm() {
            eprintln!("owlterm: cannot watch the config any more ({e}): Ctrl+Shift+R reads it");
        }
    }

    /// Reads what happened; true if the config file may have changed.
    pub fn read(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.inotify.read_events() {
                Ok(events) if !events.is_empty() => {
                    for event in events {
                        changed |= self.handle(&event);
                    }
                }
                Ok(_) | Err(Errno::EAGAIN) => return changed,
                Err(Errno::EINTR) => {}
                Err(e) => {
                    eprintln!("owlterm: watching the config: {e}");
                    return changed;
                }
            }
        }
    }

    fn handle(&mut self, event: &InotifyEvent) -> bool {
        if event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW) {
            // Events were lost: start over and look.
            self.rearm();
            return true;
        }
        let Some((wd, dir)) = &self.watched else {
            return false;
        };
        if event.wd != *wd {
            // From a watch already removed.
            return false;
        }
        let name = event.name.as_deref();
        let gone =
            AddWatchFlags::IN_DELETE_SELF | AddWatchFlags::IN_MOVE_SELF | AddWatchFlags::IN_IGNORED;
        if event.mask.intersects(gone) {
            self.rearm();
            return true;
        }
        if *dir == self.dir {
            return name == Some(OsStr::new(FILE));
        }
        // A directory appeared above the config directory: if it is the
        // next one on the way, watch closer. The file may be in it already.
        if name.is_some_and(|name| next(dir, &self.dir) == Some(name)) {
            self.rearm();
            return true;
        }
        false
    }
}

/// The name in `from` on the way to `to`.
fn next<'a>(from: &Path, to: &'a Path) -> Option<&'a OsStr> {
    to.strip_prefix(from).ok()?.iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A fresh directory for one test, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("owlterm-watch-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn saves_in_place_and_by_rename() {
        let scratch = Scratch::new("saves");
        let dir = scratch.0.join("owlterm");
        fs::create_dir(&dir).unwrap();
        let mut watch = Watch::new(dir.clone()).unwrap();
        assert!(!watch.read());
        fs::write(dir.join(FILE), "a").unwrap();
        assert!(watch.read(), "written");
        // Neovim and others: write a new file, rename it over.
        fs::write(dir.join("config.toml.tmp"), "b").unwrap();
        assert!(!watch.read(), "another file");
        fs::rename(dir.join("config.toml.tmp"), dir.join(FILE)).unwrap();
        assert!(watch.read(), "renamed over");
        // The watch is on the directory, so it outlives the old file.
        fs::write(dir.join(FILE), "c").unwrap();
        assert!(watch.read(), "written after the rename");
        fs::remove_file(dir.join(FILE)).unwrap();
        assert!(watch.read(), "removed");
    }

    #[test]
    fn nothing_to_watch_is_an_error() {
        // No ancestor of a relative path that does not exist can be
        // watched, as when the watch limit is used up: the caller then
        // looks at the file instead.
        assert!(Watch::new(PathBuf::from("owlterm-watch-missing/owlterm")).is_err());
    }

    #[test]
    fn directories_created_later() {
        let scratch = Scratch::new("later");
        let dir = scratch.0.join("config").join("owlterm");
        let mut watch = Watch::new(dir.clone()).unwrap();
        assert_eq!(watch.watched.as_ref().unwrap().1, scratch.0);
        fs::create_dir(scratch.0.join("unrelated")).unwrap();
        assert!(!watch.read());
        // mkdir -p and a copy, faster than the watch can follow.
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FILE), "a").unwrap();
        while watch.watched.as_ref().unwrap().1 != dir {
            assert!(watch.read());
        }
        fs::write(dir.join(FILE), "b").unwrap();
        assert!(watch.read());
        // The directory goes and comes back. The kernel may say it went
        // only once the last reference to it is gone, a moment later.
        fs::remove_dir_all(&dir).unwrap();
        let parent = scratch.0.join("config");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while watch.watched.as_ref().unwrap().1 != parent {
            assert!(
                std::time::Instant::now() < deadline,
                "the watch did not move up"
            );
            watch.read();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fs::create_dir(&dir).unwrap();
        assert!(watch.read());
        fs::write(dir.join(FILE), "c").unwrap();
        assert!(watch.read());
    }
}
