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

pub struct Folder {
    pub name: String,
    pub path: Option<PathBuf>,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub bytes: u64,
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
                &mut hard_links,
                progress,
            )?;
        }
        Scope::StartupDisk => {
            scan.add("Startup Disk".into(), None, None);
            for (path, name) in [("/", "System"), ("/System/Volumes/Data", "Data")] {
                scan.volume(
                    Path::new(path),
                    name.into(),
                    Some(0),
                    &mut hard_links,
                    progress,
                )?;
            }
            scan.finish(0, 0);
        }
    }
    Ok(scan)
}

impl Scan {
    fn add(&mut self, name: String, path: Option<PathBuf>, parent: Option<usize>) -> usize {
        let id = self.folders.len();
        self.folders.push(Folder {
            name,
            path,
            parent,
            children: Vec::new(),
            bytes: 0,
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
        let id = self.add(name, Some(path.to_owned()), parent);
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
                        let child_id = self.add(name, Some(entry), Some(id));
                        self.visit(child_id, &child, hard_links, progress);
                    } else if child.is_file()
                        && (child.nlink() == 1 || hard_links.insert((child.dev(), child.ino())))
                    {
                        bytes += child.blocks() * 512;
                    }
                }
            }
            Err(_) => self.skipped += 1,
        }
        self.finish(id, bytes);
    }

    fn finish(&mut self, id: usize, own_bytes: u64) {
        let mut children = std::mem::take(&mut self.folders[id].children);
        children.sort_unstable_by(|&a, &b| {
            self.folders[b]
                .bytes
                .cmp(&self.folders[a].bytes)
                .then_with(|| self.folders[a].name.cmp(&self.folders[b].name))
        });
        self.folders[id].bytes =
            own_bytes + children.iter().map(|&i| self.folders[i].bytes).sum::<u64>();
        self.folders[id].children = children;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, time::SystemTime};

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
    }
}
