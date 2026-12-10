use std::{
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn herdr_tab(path: &Path, directory: bool) -> io::Result<()> {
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

pub fn finder(path: &Path, directory: bool) -> io::Result<()> {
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
    let output = command.stdin(Stdio::null()).output()?;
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
    identity: (u64, u64),
}

impl PendingTrash {
    pub fn new(path: &Path, directory: bool) -> io::Result<Self> {
        if !Path::new("/usr/bin/trash").is_file() {
            return Err(io::Error::other("Move to Trash requires macOS 15 or newer"));
        }
        Ok(Self {
            path: path.to_owned(),
            directory,
            identity: identity(path, directory)?,
        })
    }

    pub fn move_to_trash(self) -> io::Result<()> {
        self.verify()?;
        run(Command::new("/usr/bin/trash").arg("-s").arg(self.path))
    }

    fn verify(&self) -> io::Result<()> {
        if identity(&self.path, self.directory)? != self.identity {
            return Err(io::Error::other(
                "The selected item changed; rescan and try again",
            ));
        }
        Ok(())
    }
}

fn identity(path: &Path, directory: bool) -> io::Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    if path.parent().is_none()
        || !(if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        })
        || path.canonicalize()? != path
    {
        return Err(io::Error::other(
            "The selected path is no longer a regular file or folder at that location",
        ));
    }
    Ok((meta.dev(), meta.ino()))
}

pub struct FileEntry {
    pub path: PathBuf,
    pub bytes: u64,
}

pub fn files(folder: &Path) -> io::Result<(Vec<FileEntry>, usize)> {
    // shortcut: list on demand on the UI thread; move to a worker if very wide directories stall navigation.
    let device = fs::metadata(folder)?.dev();
    let mut skipped = 0;
    let mut files = Vec::new();
    for entry in fs::read_dir(folder)? {
        match entry.and_then(|entry| Ok((entry.path(), entry.metadata()?))) {
            Ok((path, meta)) if meta.is_file() && meta.dev() == device => {
                files.push(FileEntry {
                    path,
                    bytes: meta.blocks() * 512,
                });
            }
            Err(_) => skipped += 1,
            _ => {}
        }
    }
    files.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    Ok((files, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_exclude_symlinks_and_trash_rejects_replaced_items() -> io::Result<()> {
        let folder = fs::canonicalize(env::temp_dir())?
            .join(format!("hdd-analyser-actions-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| {
            let path = folder.join("selected file");
            fs::write(&path, "original")?;
            let symlink = folder.join("symlink");
            std::os::unix::fs::symlink(&path, &symlink)?;
            let (entries, skipped) = files(&folder)?;
            let pending = PendingTrash {
                identity: identity(&path, false)?,
                directory: false,
                path: path.clone(),
            };
            fs::rename(&path, folder.join("old item"))?;
            fs::write(&path, "replacement")?;
            Ok::<_, io::Error>((
                entries,
                skipped,
                pending.verify().is_err(),
                identity(&symlink, false).is_err(),
            ))
        })();
        fs::remove_dir_all(&folder)?;
        let (entries, skipped, replaced, symlink) = result?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path.file_name().unwrap(), "selected file");
        assert_eq!(skipped, 0);
        assert!(replaced && symlink);
        Ok(())
    }
}
