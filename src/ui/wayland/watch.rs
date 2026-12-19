//! Watches the config file with inotify. It watches the file's directory,
//! not the file: editors that save by renaming a new file over the old
//! one would end a watch on the file. While the directory does not exist,
//! it watches the nearest one above it that does, until the path appears.
//! A config.toml that links to a file elsewhere (a dotfiles checkout) has
//! that file's directory watched too.

use std::ffi::{OsStr, OsString};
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
    /// When config.toml is a symbolic link: the watch on the directory of
    /// the file it leads to, and that file's name.
    target: Option<(WatchDescriptor, OsString)>,
}

/// What happens to a file in a watched directory.
fn file_events() -> AddWatchFlags {
    AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_MOVED_TO
        | AddWatchFlags::IN_CLOSE_WRITE
        | AddWatchFlags::IN_DELETE
        | AddWatchFlags::IN_MOVED_FROM
}

impl Watch {
    pub fn new(dir: PathBuf) -> nix::Result<Watch> {
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?;
        let mut watch = Watch {
            inotify,
            dir,
            watched: None,
            target: None,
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
                file_events()
            } else {
                appears
            } | gone
                | AddWatchFlags::IN_ONLYDIR;
            match self.inotify.add_watch(dir, mask) {
                Ok(wd) => {
                    self.watched = Some((wd, dir.to_owned()));
                    self.retarget();
                    return Ok(());
                }
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    /// Watches the directory of the file config.toml links to, if it is a
    /// link to a file that exists.
    fn retarget(&mut self) {
        let main = self.watched.as_ref().map(|(wd, _)| *wd);
        if let Some((wd, _)) = self.target.take()
            && Some(wd) != main
        {
            let _ = self.inotify.rm_watch(wd);
        }
        let link = self.dir.join(FILE);
        if !std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
            return;
        }
        let Ok(real) = std::fs::canonicalize(&link) else {
            return;
        };
        let (Some(parent), Some(name)) = (real.parent(), real.file_name()) else {
            return;
        };
        // inotify gives the same descriptor for a directory watched
        // already, the config directory too: add to its events, keep them.
        let mask = file_events()
            | AddWatchFlags::IN_DELETE_SELF
            | AddWatchFlags::IN_MOVE_SELF
            | AddWatchFlags::IN_ONLYDIR
            // nix lacks IN_MASK_ADD.
            | AddWatchFlags::from_bits_retain(libc::IN_MASK_ADD);
        if let Ok(wd) = self.inotify.add_watch(parent, mask) {
            self.target = Some((wd, name.to_owned()));
        }
    }

    /// Watches again after the watched directory changed.
    fn rearm(&mut self) {
        if let Err(e) = self.arm() {
            self.lose(e);
        }
    }

    fn lose(&mut self, e: Errno) {
        eprintln!("owlterm: cannot watch the config any more ({e}): looking at it every second");
        self.watched = None;
    }

    /// Whether nothing is watched any more: the caller has to look at the
    /// file itself.
    pub fn lost(&self) -> bool {
        self.watched.is_none()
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
                    self.lose(e);
                    return true;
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
        let name = event.name.as_deref();
        // The file config.toml links to. Its directory may be the config
        // directory, so this does not end there.
        let mut target = false;
        if let Some((wd, file)) = &self.target
            && event.wd == *wd
        {
            if event.mask.intersects(
                AddWatchFlags::IN_DELETE_SELF
                    | AddWatchFlags::IN_MOVE_SELF
                    | AddWatchFlags::IN_IGNORED,
            ) {
                self.retarget();
                return true;
            }
            target = name == Some(file.as_os_str());
        }
        let Some((wd, dir)) = &self.watched else {
            return target;
        };
        if event.wd != *wd {
            // The target's directory, or a watch already removed.
            return target;
        }
        let gone =
            AddWatchFlags::IN_DELETE_SELF | AddWatchFlags::IN_MOVE_SELF | AddWatchFlags::IN_IGNORED;
        if event.mask.intersects(gone) {
            self.rearm();
            return true;
        }
        if *dir == self.dir {
            if name == Some(OsStr::new(FILE)) {
                // Maybe a link now, or to somewhere else.
                self.retarget();
                return true;
            }
            return target;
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

    /// Writes a file from a process of its own. Written here, its file
    /// descriptor would be copied into any child another test forks
    /// meanwhile (the render tests run fc-match), and IN_CLOSE_WRITE would
    /// come only once that child execs: after the next assertion.
    fn write(path: impl AsRef<Path>, text: &str) -> std::io::Result<()> {
        let status = std::process::Command::new("sh")
            .args(["-c", "printf %s \"$2\" > \"$1\"", "sh"])
            .arg(path.as_ref())
            .arg(text)
            .status()?;
        if !status.success() {
            return Err(std::io::Error::other(format!("sh: {status}")));
        }
        Ok(())
    }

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
        write(dir.join(FILE), "a").unwrap();
        assert!(watch.read(), "written");
        // Neovim and others: write a new file, rename it over.
        write(dir.join("config.toml.tmp"), "b").unwrap();
        assert!(!watch.read(), "another file");
        fs::rename(dir.join("config.toml.tmp"), dir.join(FILE)).unwrap();
        assert!(watch.read(), "renamed over");
        // The watch is on the directory, so it outlives the old file.
        write(dir.join(FILE), "c").unwrap();
        assert!(watch.read(), "written after the rename");
        fs::remove_file(dir.join(FILE)).unwrap();
        assert!(watch.read(), "removed");
    }

    #[test]
    fn a_linked_config_is_watched_where_it_lives() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new("link");
        let dir = scratch.0.join("owlterm");
        let dotfiles = scratch.0.join("dotfiles");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&dotfiles).unwrap();
        write(dotfiles.join("owlterm.toml"), "a").unwrap();
        write(dotfiles.join("other.toml"), "a").unwrap();
        symlink(dotfiles.join("owlterm.toml"), dir.join(FILE)).unwrap();
        let mut watch = Watch::new(dir.clone()).unwrap();
        write(dotfiles.join("owlterm.toml"), "b").unwrap();
        assert!(watch.read(), "the target written");
        write(dotfiles.join("README"), "b").unwrap();
        assert!(!watch.read(), "another file beside it");
        write(dotfiles.join(".owlterm.toml.swp"), "c").unwrap();
        fs::rename(
            dotfiles.join(".owlterm.toml.swp"),
            dotfiles.join("owlterm.toml"),
        )
        .unwrap();
        assert!(watch.read(), "the target saved by rename");
        // The link now leads elsewhere, as ln -sf leaves it.
        symlink(dotfiles.join("other.toml"), dir.join("link.tmp")).unwrap();
        fs::rename(dir.join("link.tmp"), dir.join(FILE)).unwrap();
        assert!(watch.read(), "relinked");
        write(dotfiles.join("other.toml"), "d").unwrap();
        assert!(watch.read(), "the new target");
        write(dotfiles.join("owlterm.toml"), "d").unwrap();
        assert!(!watch.read(), "the old target");
    }

    #[test]
    fn a_link_within_the_config_directory() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new("samedir");
        let dir = scratch.0.join("owlterm");
        fs::create_dir(&dir).unwrap();
        write(dir.join("dark.toml"), "a").unwrap();
        symlink("dark.toml", dir.join(FILE)).unwrap();
        let mut watch = Watch::new(dir.clone()).unwrap();
        write(dir.join("dark.toml"), "b").unwrap();
        assert!(watch.read(), "the target written");
        write(dir.join("light.toml"), "b").unwrap();
        assert!(!watch.read(), "another file");
        // A plain file replaces the link; the directory's own watch stays.
        write(dir.join("new.tmp"), "c").unwrap();
        fs::rename(dir.join("new.tmp"), dir.join(FILE)).unwrap();
        assert!(watch.read(), "replaced");
        write(dir.join(FILE), "d").unwrap();
        assert!(watch.read(), "written after");
        write(dir.join("dark.toml"), "e").unwrap();
        assert!(!watch.read(), "no longer the target");
    }

    #[test]
    fn nothing_to_watch_is_an_error() {
        // No ancestor of a relative path that does not exist can be
        // watched, as when the watch limit is used up: the caller then
        // looks at the file instead.
        assert!(Watch::new(PathBuf::from("owlterm-watch-missing/owlterm")).is_err());
    }

    #[test]
    fn a_watch_that_cannot_go_on_says_so() {
        let scratch = Scratch::new("lost");
        let dir = scratch.0.join("owlterm");
        fs::create_dir(&dir).unwrap();
        let mut watch = Watch::new(dir.clone()).unwrap();
        assert!(!watch.lost());
        // A path with nothing above it that exists stands in for a kernel
        // that gives out no more watches.
        watch.dir = PathBuf::from("owlterm-none");
        fs::remove_dir(&dir).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut changed = false;
        while !watch.lost() {
            assert!(std::time::Instant::now() < deadline, "still watching");
            changed |= watch.read();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(changed, "the file went with the directory");
        assert!(!watch.read(), "nothing more to come");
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
        write(dir.join(FILE), "a").unwrap();
        while watch.watched.as_ref().unwrap().1 != dir {
            assert!(watch.read());
        }
        write(dir.join(FILE), "b").unwrap();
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
        write(dir.join(FILE), "c").unwrap();
        assert!(watch.read());
    }
}
