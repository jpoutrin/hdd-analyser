use std::{
    env,
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

use rustix::fs::{AtFlags, Dir, FileType, fstat, statat};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ItemIdentity {
    pub device: u64,
    pub inode: u64,
}

impl ItemIdentity {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }

    fn verify(self, path: &Path, directory: bool) -> io::Result<()> {
        let canonical = path.canonicalize()?;
        let meta = fs::symlink_metadata(path)?;
        let matches_kind = if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        };
        if canonical != path || !matches_kind {
            return Err(io::Error::other(
                "The selected path is no longer a regular file or folder at that location",
            ));
        }
        if Self::from_metadata(&meta) != self {
            return Err(io::Error::other(
                "The selected item changed; rescan and try again",
            ));
        }
        Ok(())
    }
}

pub fn herdr_tab(path: &Path, directory: bool, identity: ItemIdentity) -> io::Result<()> {
    identity.verify(path, directory)?;
    let cwd = if directory {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let mut command = Command::new(env::var_os("HERDR_BIN_PATH").unwrap_or_else(|| "herdr".into()));
    command.args(["tab", "create", "--focus", "--cwd"]).arg(cwd);
    if let Some(workspace) = env::var_os("HERDR_WORKSPACE_ID") {
        command.arg("--workspace").arg(workspace);
    }
    run(&mut command)
}

pub fn finder(path: &Path, directory: bool, identity: ItemIdentity) -> io::Result<()> {
    identity.verify(path, directory)?;
    let mut command = Command::new("/usr/bin/open");
    command
        .args(if directory {
            &["-a", "Finder"][..]
        } else {
            &["-R"]
        })
        .arg(path);
    run(&mut command)
}

fn run(command: &mut Command) -> io::Result<()> {
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    if let Some(line) = error.lines().find(|line| !line.trim().is_empty()) {
        Err(io::Error::other(line.to_owned()))
    } else {
        Err(io::Error::other(output.status.to_string()))
    }
}

pub struct PendingTrash {
    pub path: PathBuf,
    directory: bool,
    identity: ItemIdentity,
}

impl PendingTrash {
    pub fn new(path: PathBuf, directory: bool, identity: ItemIdentity) -> io::Result<Self> {
        let item = Self {
            path,
            directory,
            identity,
        };
        item.verify()?;
        if !Path::new("/usr/bin/trash").is_file() {
            return Err(io::Error::other("Move to Trash requires macOS 15 or newer"));
        }
        Ok(item)
    }

    pub fn move_to_trash(self) -> io::Result<PathBuf> {
        let mut command = Command::new("/usr/bin/trash");
        command.arg("-s").arg(&self.path);
        // The CLI resolves the path itself; this check cannot make the handoff atomic.
        self.verify()?;
        run(&mut command)?;
        Ok(self.path)
    }

    fn verify(&self) -> io::Result<()> {
        if self.path.parent().is_none() {
            return Err(io::Error::other(
                "The filesystem root cannot be moved to Trash",
            ));
        }
        self.identity.verify(&self.path, self.directory)
    }
}

#[derive(Clone)]
pub struct FileEntry {
    pub path: PathBuf,
    pub bytes: u64,
    pub identity: ItemIdentity,
}

pub fn files(
    folder: &Path,
    identity: ItemIdentity,
    cancelled: &AtomicBool,
) -> io::Result<(Vec<FileEntry>, usize)> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let dir = crate::scan::open_directory(folder)?;
    let meta = fstat(&dir)?;
    if identity.device != crate::scan::device(&meta) || identity.inode != meta.st_ino {
        return Err(io::Error::other(
            "The selected item changed; rescan and try again",
        ));
    }
    let mut entries = Dir::new(dir)?;
    let mut skipped = 0;
    let mut files = Vec::new();
    while let Some(entry) = entries.read() {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let Ok(entry) = entry else {
            skipped += 1;
            break;
        };
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        match statat(entries.fd()?, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(child)
                if child.st_dev == meta.st_dev
                    && FileType::from_raw_mode(child.st_mode) == FileType::RegularFile =>
            {
                files.push(FileEntry {
                    path: folder.join(OsStr::from_bytes(name.to_bytes())),
                    bytes: child.st_blocks as u64 * 512,
                    identity: ItemIdentity {
                        device: identity.device,
                        inode: child.st_ino,
                    },
                });
            }
            Err(_) => skipped += 1,
            _ => {}
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    files.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    // Do not publish paths for a folder that moved while we were listing it.
    identity.verify(folder, true)?;
    Ok((files, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_folder<T>(name: &str, check: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
        let folder = fs::canonicalize(env::temp_dir())?.join(format!(
            "hdd-analyser-actions-{name}-{}",
            std::process::id()
        ));
        fs::create_dir(&folder)?;
        let result = check(&folder);
        fs::remove_dir_all(&folder)?;
        result
    }

    #[test]
    fn files_reject_a_different_folder_identity() -> io::Result<()> {
        let (list_error, trash_error) = with_folder("folder-identity", |folder| {
            let selected = folder.join("selected");
            let different = folder.join("different");
            fs::create_dir(&selected)?;
            fs::create_dir(&different)?;
            let identity = ItemIdentity::from_metadata(&fs::symlink_metadata(&selected)?);
            Ok((
                files(&different, identity, &AtomicBool::new(false)).err(),
                PendingTrash::new(different, true, identity).err(),
            ))
        })?;
        for error in [list_error, trash_error] {
            assert!(error.unwrap().to_string().contains("selected item changed"));
        }
        Ok(())
    }

    #[test]
    fn trash_checks_the_listed_file_identity_without_invoking_trash() -> io::Result<()> {
        let (entries, skipped, stale_prepare, stale_confirmation, symlink) =
            with_folder("file-identity", |folder| {
                let selected = folder.join("selected file");
                fs::write(&selected, "original")?;
                let symlink = folder.join("symlink");
                std::os::unix::fs::symlink(&selected, &symlink)?;
                let identity = ItemIdentity::from_metadata(&fs::symlink_metadata(folder)?);
                let (entries, skipped) = files(folder, identity, &AtomicBool::new(false))?;
                let identity = entries[0].identity;
                let different = folder.join("different");
                fs::write(&different, "different")?;
                let pending = PendingTrash {
                    identity,
                    directory: false,
                    path: different.clone(),
                };
                Ok((
                    entries,
                    skipped,
                    PendingTrash::new(different, false, identity).err(),
                    pending.verify().err(),
                    identity.verify(&symlink, false).is_err(),
                ))
            })?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path.file_name().unwrap(), "selected file");
        assert_eq!(skipped, 0);
        for error in [stale_prepare, stale_confirmation] {
            assert!(error.unwrap().to_string().contains("selected item changed"));
        }
        assert!(symlink);
        Ok(())
    }
}
