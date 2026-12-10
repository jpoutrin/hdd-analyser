use std::{
    collections::HashSet,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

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
    pub has_hard_links: bool,
    own_bytes: u64,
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

pub fn scan(scope: Scope, progress: &ScanProgress) -> io::Result<Scan> {
    let mut scan = Scan::default();
    let mut hard_links = HashSet::new();
    match scope {
        Scope::Folder(path) => {
            let path = path.canonicalize()?;
            scan.volume(
                &path,
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                None,
                None,
                &mut hard_links,
                progress,
            )?;
        }
        Scope::StartupDisk => {
            scan.add("Startup Disk".into(), None, None, 0);
            for (path, name) in [("/", "System"), ("/System/Volumes/Data", "Data")] {
                scan.volume(
                    Path::new(path),
                    name.into(),
                    Some(0),
                    None,
                    &mut hard_links,
                    progress,
                )?;
            }
            scan.finish(0);
        }
    }
    Ok(scan)
}

pub fn scan_branch(path: PathBuf, device: u64, progress: &ScanProgress) -> io::Result<Scan> {
    if path.canonicalize()? != path {
        return Err(io::Error::other("Folder moved; refresh its parent instead"));
    }
    let mut scan = Scan::default();
    scan.volume(
        &path,
        String::new(),
        None,
        Some(device),
        &mut HashSet::new(),
        progress,
    )?;
    if scan.skipped > 0 {
        return Err(io::Error::other(format!(
            "{} unreadable entries",
            scan.skipped
        )));
    }
    Ok(scan)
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
        self.folders.splice(id..end, branch.folders);
        let mut ancestor = Some(parent);
        while let Some(index) = ancestor {
            self.finish(index);
            ancestor = self.folders[index].parent;
        }
    }

    fn add(
        &mut self,
        name: String,
        path: Option<PathBuf>,
        parent: Option<usize>,
        device: u64,
    ) -> usize {
        let id = self.folders.len();
        self.folders.push(Folder {
            name,
            path,
            parent,
            device,
            subtree_len: 1,
            ..Folder::default()
        });
        if let Some(parent) = parent {
            self.folders[parent].children.push(id);
        }
        id
    }

    fn volume(
        &mut self,
        path: &Path,
        name: String,
        parent: Option<usize>,
        expected_device: Option<u64>,
        hard_links: &mut HashSet<(u64, u64)>,
        progress: &ScanProgress,
    ) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() {
            return Err(io::Error::other(format!(
                "{} is not a folder",
                path.display()
            )));
        }
        if expected_device.is_some_and(|device| device != meta.dev()) {
            return Err(io::Error::other(
                "Volume changed; refresh the scan root instead",
            ));
        }
        let id = self.add(name, Some(path.to_owned()), parent, meta.dev());
        self.visit(id, &meta, hard_links, progress);
        Ok(())
    }

    fn visit(
        &mut self,
        id: usize,
        meta: &fs::Metadata,
        hard_links: &mut HashSet<(u64, u64)>,
        progress: &ScanProgress,
    ) {
        let mut bytes = meta.blocks() * 512;
        match fs::read_dir(self.folders[id].path.as_ref().unwrap()) {
            Ok(entries) => {
                for entry in entries {
                    if progress.cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    progress.entries.fetch_add(1, Ordering::Relaxed);
                    let Ok((entry, child)) =
                        entry.and_then(|entry| Ok((entry.path(), entry.metadata()?)))
                    else {
                        self.skipped += 1;
                        continue;
                    };
                    // Firmlinks and other mounts belong to a separate volume scan.
                    if child.dev() != meta.dev() || child.is_symlink() {
                        continue;
                    }
                    if child.is_dir() {
                        let name = entry
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        let child_id = self.add(name, Some(entry), Some(id), child.dev());
                        self.visit(child_id, &child, hard_links, progress);
                    } else if child.is_file() {
                        let linked = child.nlink() != 1;
                        self.folders[id].has_hard_links |= linked;
                        if !linked || hard_links.insert((child.dev(), child.ino())) {
                            bytes += child.blocks() * 512;
                        }
                    }
                }
            }
            Err(_) => self.skipped += 1,
        }
        self.folders[id].own_bytes = bytes;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, time::SystemTime};

    #[test]
    fn replacing_a_branch_updates_ancestors_and_keeps_sibling_links() {
        let mut scan = Scan::default();
        let root = scan.add("root".into(), None, None, 0);
        let parent = scan.add("parent".into(), None, Some(root), 0);
        let target = scan.add("target".into(), None, Some(parent), 0);
        let old_child = scan.add("old".into(), None, Some(target), 0);
        let sibling = scan.add("sibling".into(), None, Some(root), 0);
        let sibling_child = scan.add("kept".into(), None, Some(sibling), 0);
        scan.folders[parent].own_bytes = 10;
        scan.folders[old_child].own_bytes = 20;
        scan.folders[sibling_child].own_bytes = 40;
        for id in (0..scan.folders.len()).rev() {
            scan.finish(id);
        }
        assert_eq!(scan.folders[root].children, [sibling, parent]);

        let mut branch = Scan::default();
        branch.add(String::new(), None, None, 0);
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
