use std::{
    collections::HashSet,
    ffi::{CStr, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use rustix::{
    fd::{BorrowedFd, OwnedFd},
    fs::{AtFlags, Dev, Dir, FileType, Mode, OFlags, Stat, fstat, open, openat, statat},
};

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

#[derive(Clone)]
pub enum Scope {
    Folder(PathBuf),
    StartupDisk,
}

#[derive(Default)]
pub struct Folder {
    pub name: String,
    pub path: Option<PathBuf>,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub bytes: u64,
    pub device: u64,
    pub inode: u64,
    pub has_hard_links: bool,
    own_bytes: u64,
    skipped: usize,
    subtree_len: usize,
}

#[derive(Default)]
pub struct Scan {
    pub folders: Vec<Folder>,
    pub skipped: usize,
}

#[derive(Default)]
pub struct ScanProgress {
    pub cancelled: AtomicBool,
    pub entries: AtomicUsize,
}

struct Walker<'a> {
    scan: Scan,
    hard_links: HashSet<(Dev, u64)>,
    progress: &'a ScanProgress,
}

pub fn scan(scope: Scope, progress: &ScanProgress) -> io::Result<Scan> {
    let mut walker = Walker::new(progress);
    match scope {
        Scope::Folder(path) => {
            let path = path.canonicalize()?;
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned();
            walker.volume(&path, name, None, None)?;
        }
        Scope::StartupDisk => {
            let root = walker.scan.add("Startup Disk".into(), None, None);
            for (path, name) in [("/", "System"), ("/System/Volumes/Data", "Data")] {
                walker.volume(Path::new(path), name.into(), Some(root), None)?;
            }
            walker.scan.finish(root);
        }
    }
    Ok(walker.scan)
}

pub fn scan_branch(path: PathBuf, device: u64, progress: &ScanProgress) -> io::Result<Scan> {
    if path.canonicalize()? != path {
        return Err(io::Error::other("Folder moved; refresh its parent instead"));
    }
    let mut walker = Walker::new(progress);
    walker.volume(&path, String::new(), None, Some(device))?;
    Ok(walker.scan)
}

pub(crate) fn open_directory(path: &Path) -> rustix::io::Result<OwnedFd> {
    // NOFOLLOW alone would only protect the last component of a volume path.
    #[cfg(target_vendor = "apple")]
    {
        open(path, DIRECTORY_FLAGS | OFlags::NOFOLLOW_ANY, Mode::empty())
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        use std::path::Component;

        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(rustix::io::Errno::INVAL);
        }
        let flags = DIRECTORY_FLAGS | OFlags::NOFOLLOW;
        let mut dir = open("/", flags, Mode::empty())?;
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(rustix::io::Errno::INVAL);
            };
            dir = openat(&dir, name, flags, Mode::empty())?;
        }
        Ok(dir)
    }
}

fn open_child(parent: BorrowedFd<'_>, name: &CStr, expected: &Stat) -> io::Result<(OwnedFd, Stat)> {
    let dir = openat(
        parent,
        name,
        DIRECTORY_FLAGS | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let meta = fstat(&dir)?;
    if (meta.st_dev, meta.st_ino) != (expected.st_dev, expected.st_ino) {
        return Err(io::Error::other("Folder changed while scanning"));
    }
    Ok((dir, meta))
}

#[allow(clippy::unnecessary_cast)] // The type of st_dev varies across Unix platforms.
pub(crate) fn device(meta: &Stat) -> u64 {
    meta.st_dev as u64
}

impl Scan {
    pub fn replace_branch(&mut self, id: usize, mut branch: Scan) {
        let parent = self.folders[id].parent.unwrap();
        let end = id + self.folders[id].subtree_len;
        let len = branch.folders.len();
        let remap = |index| {
            if index >= end {
                index - (end - id) + len
            } else {
                index
            }
        };
        // Traversal adds each subtree contiguously, even when its child links are sorted.
        debug_assert!(!self.folders[id].has_hard_links && !branch.folders[0].has_hard_links);
        for folder in &mut self.folders[..id] {
            folder
                .children
                .iter_mut()
                .for_each(|child| *child = remap(*child));
        }
        for folder in &mut self.folders[end..] {
            folder.parent = folder.parent.map(remap);
            folder
                .children
                .iter_mut()
                .for_each(|child| *child = remap(*child));
        }
        for folder in &mut branch.folders {
            folder.parent = folder.parent.map(|index| id + index);
            folder.children.iter_mut().for_each(|child| *child += id);
        }
        branch.folders[0].parent = Some(parent);
        branch.folders[0].name = std::mem::take(&mut self.folders[id].name);
        self.skipped -= self.folders[id..end]
            .iter()
            .map(|folder| folder.skipped)
            .sum::<usize>();
        self.skipped += branch.skipped;
        self.folders.splice(id..end, branch.folders);
        let mut ancestor = Some(parent);
        while let Some(index) = ancestor {
            self.finish(index);
            ancestor = self.folders[index].parent;
        }
    }

    fn add(&mut self, name: String, path: Option<PathBuf>, parent: Option<usize>) -> usize {
        let id = self.folders.len();
        self.folders.push(Folder {
            name,
            path,
            parent,
            subtree_len: 1,
            ..Folder::default()
        });
        if let Some(parent) = parent {
            self.folders[parent].children.push(id);
        }
        id
    }

    fn finish_visit(&mut self, id: usize, meta: &Stat, bytes: u64, skipped: usize) {
        let folder = &mut self.folders[id];
        folder.device = device(meta);
        folder.inode = meta.st_ino;
        folder.own_bytes = bytes;
        folder.skipped = skipped;
        self.skipped += skipped;
        self.finish(id);
    }

    fn finish(&mut self, id: usize) {
        let mut children = std::mem::take(&mut self.folders[id].children);
        children.sort_unstable_by(|&a, &b| {
            self.folders[b]
                .bytes
                .cmp(&self.folders[a].bytes)
                .then_with(|| self.folders[a].name.cmp(&self.folders[b].name))
        });
        self.folders[id].bytes = self.folders[id].own_bytes
            + children.iter().map(|&i| self.folders[i].bytes).sum::<u64>();
        self.folders[id].subtree_len = 1 + children
            .iter()
            .map(|&i| self.folders[i].subtree_len)
            .sum::<usize>();
        self.folders[id].has_hard_links |= children.iter().any(|&i| self.folders[i].has_hard_links);
        self.folders[id].children = children;
    }
}

impl<'a> Walker<'a> {
    fn new(progress: &'a ScanProgress) -> Self {
        Self {
            scan: Scan::default(),
            hard_links: HashSet::new(),
            progress,
        }
    }

    fn volume(
        &mut self,
        path: &Path,
        name: String,
        parent: Option<usize>,
        expected_device: Option<u64>,
    ) -> io::Result<()> {
        let dir = open_directory(path)?;
        let meta = fstat(&dir)?;
        if expected_device.is_some_and(|expected| expected != device(&meta)) {
            return Err(io::Error::other(
                "Volume changed; refresh the scan root instead",
            ));
        }
        let id = self.scan.add(name, Some(path.to_owned()), parent);
        self.visit(id, dir, &meta);
        Ok(())
    }

    fn visit(&mut self, id: usize, dir: OwnedFd, meta: &Stat) {
        let mut bytes = meta.st_blocks as u64 * 512;
        let Ok(mut entries) = Dir::new(dir) else {
            self.scan.finish_visit(id, meta, bytes, 1);
            return;
        };
        let mut skipped = 0;
        while let Some(entry) = entries.read() {
            if self.progress.cancelled.load(Ordering::Relaxed) {
                break;
            }
            if entry
                .as_ref()
                .is_ok_and(|entry| matches!(entry.file_name().to_bytes(), b"." | b".."))
            {
                continue;
            }
            self.progress.entries.fetch_add(1, Ordering::Relaxed);
            let Ok(entry) = entry else {
                skipped += 1;
                break;
            };
            let Ok(fd) = entries.fd() else {
                skipped += 1;
                break;
            };
            let name = entry.file_name();
            let Ok(child) = statat(fd, name, AtFlags::SYMLINK_NOFOLLOW) else {
                skipped += 1;
                continue;
            };
            // Firmlinks and other mounts belong to a separate volume scan.
            if child.st_dev != meta.st_dev {
                continue;
            }
            match FileType::from_raw_mode(child.st_mode) {
                FileType::Directory => {
                    if self.visit_child(id, fd, name, &child).is_err() {
                        skipped += 1;
                    }
                }
                FileType::RegularFile => {
                    let linked = child.st_nlink != 1;
                    self.scan.folders[id].has_hard_links |= linked;
                    if !linked || self.hard_links.insert((child.st_dev, child.st_ino)) {
                        bytes += child.st_blocks as u64 * 512;
                    }
                }
                _ => {}
            }
        }
        self.scan.finish_visit(id, meta, bytes, skipped);
    }

    fn visit_child(
        &mut self,
        parent: usize,
        fd: BorrowedFd<'_>,
        name: &CStr,
        meta: &Stat,
    ) -> io::Result<()> {
        let opened = match open_child(fd, name, meta) {
            Ok(child) => Some(child),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => None,
            Err(err) => return Err(err),
        };
        let name = OsStr::from_bytes(name.to_bytes());
        let path = self.scan.folders[parent].path.as_ref().unwrap().join(name);
        let id = self.scan.add(
            name.to_string_lossy().into_owned(),
            Some(path),
            Some(parent),
        );
        if let Some((dir, meta)) = opened {
            self.visit(id, dir, &meta);
        } else {
            self.scan
                .finish_visit(id, meta, meta.st_blocks as u64 * 512, 1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::{
            fd::AsFd,
            unix::fs::{MetadataExt, symlink},
        },
        time::SystemTime,
    };

    #[test]
    fn replacing_a_branch_updates_ancestors_and_keeps_sibling_links() {
        let mut scan = Scan::default();
        let root = scan.add("root".into(), None, None);
        let parent = scan.add("parent".into(), None, Some(root));
        let target = scan.add("target".into(), None, Some(parent));
        let old_child = scan.add("old".into(), None, Some(target));
        let sibling = scan.add("sibling".into(), None, Some(root));
        let sibling_child = scan.add("kept".into(), None, Some(sibling));
        scan.folders[parent].own_bytes = 10;
        scan.folders[old_child].own_bytes = 20;
        scan.folders[sibling_child].own_bytes = 40;
        for id in (0..scan.folders.len()).rev() {
            scan.finish(id);
        }
        assert_eq!(scan.folders[root].children, [sibling, parent]);

        let mut branch = Scan::default();
        branch.add(String::new(), None, None);
        branch.folders[0].own_bytes = 50;
        branch.finish(0);
        scan.replace_branch(target, branch);
        assert_eq!(scan.folders.len(), 5);
        assert_eq!(scan.folders[target].name, "target");
        assert_eq!(scan.folders[parent].bytes, 60);
        assert_eq!(scan.folders[root].bytes, 100);
        assert_eq!(scan.folders[root].children, [parent, sibling - 1]);
        assert_eq!(scan.folders[sibling - 1].children, [sibling_child - 1]);
        assert_eq!(scan.folders[sibling_child - 1].parent, Some(sibling - 1));
        assert_eq!(scan.folders[sibling_child - 1].name, "kept");
    }

    #[test]
    fn replacing_a_branch_updates_skipped_entries_without_clearing_sibling_warnings() {
        let mut scan = Scan::default();
        let root = scan.add("root".into(), None, None);
        let target = scan.add("target".into(), None, Some(root));
        let child = scan.add("child".into(), None, Some(target));
        let sibling = scan.add("sibling".into(), None, Some(root));
        scan.folders[child].skipped = 3;
        scan.folders[sibling].skipped = 2;
        scan.skipped = 5;
        scan.finish(target);
        scan.finish(root);

        let mut branch = Scan::default();
        branch.add(String::new(), None, None);
        branch.folders[0].skipped = 1;
        branch.skipped = 1;
        scan.replace_branch(target, branch);
        assert_eq!(scan.skipped, 3);

        let mut branch = Scan::default();
        branch.add(String::new(), None, None);
        scan.replace_branch(target, branch);
        assert_eq!(scan.skipped, 2);
    }

    #[test]
    fn open_child_requires_matching_device_and_inode() {
        let path = std::env::current_dir().unwrap().canonicalize().unwrap();
        let parent = open_directory(path.parent().unwrap()).unwrap();
        let name = std::ffi::CString::new(path.file_name().unwrap().as_bytes()).unwrap();
        let expected = statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        assert!(open_child(parent.as_fd(), &name, &expected).is_ok());

        let mut wrong_device = expected;
        wrong_device.st_dev = expected.st_dev.wrapping_add(1);
        assert!(open_child(parent.as_fd(), &name, &wrong_device).is_err());

        let mut wrong_inode = expected;
        wrong_inode.st_ino = expected.st_ino.wrapping_add(1);
        assert!(open_child(parent.as_fd(), &name, &wrong_inode).is_err());
    }

    #[test]
    fn scan_branch_does_not_visit_children_after_cancellation() {
        let path = std::env::current_dir().unwrap().canonicalize().unwrap();
        let meta = fs::metadata(&path).unwrap();
        let progress = ScanProgress::default();
        progress.cancelled.store(true, Ordering::Relaxed);
        let branch = scan_branch(path, meta.dev(), &progress).unwrap();
        assert_eq!(branch.folders.len(), 1);
        assert_eq!(branch.folders[0].inode, meta.ino());
        assert_eq!(progress.entries.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn aggregates_folders_without_following_symlinks_or_double_counting_hard_links() {
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("hdd-analyser-{timestamp}"));
        fs::create_dir(&path).unwrap();
        let progress = ScanProgress::default();
        let result = (|| {
            for name in ["Large", "Small"] {
                fs::create_dir(path.join(name))?;
            }
            let file = path.join("Large/file");
            fs::write(&file, vec![42; 256 * 1024])?;
            fs::hard_link(&file, path.join("Large/link"))?;
            symlink(&path, path.join("Large/loop"))?;
            let sparse = fs::File::create(path.join("Small/sparse"))?;
            sparse.set_len(32 * 1024 * 1024)?;
            let scan = scan(Scope::Folder(path.clone()), &progress)?;
            for folder in &scan.folders {
                let meta = fs::metadata(folder.path.as_ref().unwrap())?;
                assert_eq!((folder.device, folder.inode), (meta.dev(), meta.ino()));
            }
            let disk_bytes = |path| -> io::Result<u64> { Ok(fs::metadata(path)?.blocks() * 512) };
            let large = disk_bytes(path.join("Large"))? + disk_bytes(file)?;
            let small = disk_bytes(path.join("Small"))? + sparse.metadata()?.blocks() * 512;
            Ok::<_, io::Error>((scan, large, small, disk_bytes(path.clone())?))
        })();
        fs::remove_dir_all(&path).unwrap();
        let (scan, large, small, root) = result.unwrap();
        assert_eq!(progress.entries.load(Ordering::Relaxed), 6);
        assert_eq!(scan.skipped, 0);
        assert_eq!(scan.folders.len(), 3);
        assert_eq!(scan.folders[0].bytes, root + large + small);
        let largest = &scan.folders[scan.folders[0].children[0]];
        assert_eq!(largest.name, "Large");
        assert_eq!(largest.bytes, large);
        assert!(largest.has_hard_links);
        assert!(scan.folders[0].has_hard_links);
        assert!(!scan.folders[scan.folders[0].children[1]].has_hard_links);
    }
}
