mod ui;

use std::{
    collections::HashSet,
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Position, Rect},
};
use ratatui_image::picker::Picker;

use crate::{
    actions, home, preview, rings,
    scan::{self, Scan, ScanProgress, Scope},
};

pub(crate) const SCAN_TICK: Duration = Duration::from_millis(120);

struct ScanWorker {
    handle: JoinHandle<io::Result<(Option<usize>, Scan)>>,
    progress: Arc<ScanProgress>,
    started: Instant,
}

struct ScanView {
    selected_path: Option<PathBuf>,
    selected_identity: Option<actions::ItemIdentity>,
    centre_path: Option<PathBuf>,
    expanded_paths: HashSet<Option<PathBuf>>,
    initial: bool,
}

struct FileView {
    entries: Vec<actions::FileEntry>,
    selected: usize,
    preview: Option<preview::Preview>,
}

impl FileView {
    fn key(&mut self, key: KeyCode) {
        if matches!(key, KeyCode::Char('v' | 'V')) {
            if self.preview.take().is_none()
                && let Some(file) = self.entries.get(self.selected)
            {
                self.preview = Some(preview::Preview::new(file.path.clone()));
            }
        } else {
            let previous = self.selected;
            let last = self.entries.len().saturating_sub(1);
            match key {
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => self.selected = (self.selected + 1).min(last),
                KeyCode::Home if self.preview.is_none() => self.selected = 0,
                KeyCode::End if self.preview.is_none() => self.selected = last,
                key => {
                    if let Some(preview) = &mut self.preview {
                        preview.key(key);
                    }
                }
            }
            if self.selected != previous
                && let Some(preview) = &mut self.preview
            {
                preview.select(self.entries[self.selected].path.clone());
            }
        }
    }
}

struct ListedFiles {
    entries: Vec<actions::FileEntry>,
    selected: usize,
    skipped: usize,
}

struct ListingWorker {
    handle: JoinHandle<io::Result<ListedFiles>>,
    cancelled: Arc<AtomicBool>,
    relist_on_finish: bool,
    path: PathBuf,
}

enum ItemJob {
    Open(JoinHandle<String>),
    PrepareTrash {
        handle: JoinHandle<io::Result<actions::PendingTrash>>,
        cancelled: bool,
    },
    MoveToTrash(JoinHandle<io::Result<PathBuf>>),
}

impl ItemJob {
    fn is_finished(&self) -> bool {
        match self {
            Self::Open(handle) => handle.is_finished(),
            Self::PrepareTrash { handle, .. } => handle.is_finished(),
            Self::MoveToTrash(handle) => handle.is_finished(),
        }
    }
}

pub(crate) struct App {
    scope: Scope,
    worker: Option<ScanWorker>,
    scan: Scan,
    status: String,
    expanded: HashSet<usize>,
    rows: Vec<(usize, usize)>,
    selected: usize,
    centre: usize,
    chart_area: Rect,
    files: Option<FileView>,
    preview_worker: preview::Worker,
    listing: Option<ListingWorker>,
    item_job: Option<ItemJob>,
    trash: Option<actions::PendingTrash>,
    help: bool,
    graphics: Picker,
}

impl App {
    pub(crate) fn new(scope: Scope, graphics: Picker) -> Self {
        let mut app = Self {
            scope: scope.clone(),
            worker: None,
            scan: Scan::default(),
            status: String::new(),
            expanded: HashSet::new(),
            rows: Vec::new(),
            selected: 0,
            centre: 0,
            chart_area: Rect::ZERO,
            files: None,
            preview_worker: preview::Worker::default(),
            listing: None,
            item_job: None,
            trash: None,
            help: false,
            graphics,
        };
        app.start(scope);
        app
    }

    pub(crate) fn poll(&mut self) -> bool {
        self.finish_scan();
        self.finish_listing();
        self.finish_item_job();
        let preview_busy = self
            .preview_worker
            .poll(self.files.as_mut().and_then(|files| files.preview.as_mut()));
        self.worker.is_some() || self.listing.is_some() || self.item_job.is_some() || preview_busy
    }

    fn start(&mut self, scope: Scope) {
        self.cancel();
        self.cancel_listing();
        self.status = match &scope {
            Scope::Folder(path) => path.display().to_string(),
            Scope::StartupDisk => "System and Data volumes".into(),
        };
        self.scope = scope.clone();
        self.scan = Scan::default();
        self.expanded = HashSet::from([0]);
        self.rows.clear();
        self.selected = 0;
        self.centre = 0;
        self.files = None;
        self.launch(None);
    }

    fn refresh(&mut self) {
        self.cancel();
        self.cancel_listing();
        let branch = self.rows.get(self.selected).and_then(|&(id, _)| {
            let folder = &self.scan.folders[id];
            // shortcut: any hard link in the branch triggers a full scan; track inode ownership if this is too frequent.
            (id != 0 && !folder.has_hard_links)
                .then(|| (id, folder.path.clone().unwrap(), folder.device))
        });
        self.status = branch.as_ref().map_or_else(
            || "Entire scan scope".into(),
            |(_, path, _)| path.display().to_string(),
        );
        self.launch(branch);
    }

    fn launch(&mut self, branch: Option<(usize, PathBuf, u64)>) {
        let scope = self.scope.clone();
        let progress = Arc::new(ScanProgress::default());
        let shared = Arc::clone(&progress);
        self.worker = Some(ScanWorker {
            handle: thread::spawn(move || {
                if let Some((id, path, device)) = branch {
                    let scan = scan::scan_branch(path, device, &shared)?;
                    if !scan.folders[0].has_hard_links || shared.cancelled.load(Ordering::Relaxed) {
                        return Ok((Some(id), scan));
                    }
                }
                scan::scan(scope, &shared).map(|scan| (None, scan))
            }),
            progress,
            started: Instant::now(),
        });
    }

    fn cancel(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.progress.cancelled.store(true, Ordering::Relaxed);
            self.status = "Scan cancelled".into();
        }
    }

    fn finish_scan(&mut self) {
        if !self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.handle.is_finished())
        {
            return;
        }
        let worker = self.worker.take().unwrap();
        match worker.handle.join() {
            Ok(Ok((branch, scan))) => {
                self.apply_scan(branch, scan);
                self.status = format!(
                    "{} · {} allocated · {} folders",
                    if branch.is_some() {
                        "Folder refreshed"
                    } else {
                        "Full scan"
                    },
                    size(self.scan.folders[0].bytes),
                    self.scan.folders.len()
                );
            }
            Ok(Err(err)) => self.status = format!("Scan failed: {err}"),
            Err(_) => self.status = "Scan worker failed".into(),
        }
    }

    fn apply_scan(&mut self, branch: Option<usize>, scan: Scan) {
        self.cancel_listing();
        // A refresh can change folder IDs; capture the view by path first.
        let view = self.scan_view();
        if let Some(id) = branch {
            self.scan.replace_branch(id, scan);
        } else {
            self.scan = scan;
        }
        self.restore_tree(&view);
        self.refresh_file_view(&view);
    }

    fn scan_view(&self) -> ScanView {
        let selected = self.selected_folder();
        ScanView {
            initial: self.scan.folders.is_empty(),
            selected_path: selected.and_then(|folder| folder.path.clone()),
            selected_identity: selected.map(folder_identity),
            centre_path: self
                .scan
                .folders
                .get(self.centre)
                .and_then(|folder| folder.path.clone()),
            expanded_paths: self
                .expanded
                .iter()
                .filter_map(|&id| self.scan.folders.get(id).map(|folder| folder.path.clone()))
                .collect(),
        }
    }

    fn restore_tree(&mut self, view: &ScanView) {
        let mut selected_id = 0;
        self.centre = 0;
        self.expanded.clear();
        if view.initial {
            self.expanded.insert(0);
        }
        for (id, folder) in self.scan.folders.iter().enumerate() {
            if view.expanded_paths.contains(&folder.path) {
                self.expanded.insert(id);
            }
            if folder.path == view.selected_path {
                selected_id = id;
            }
            if folder.path == view.centre_path {
                self.centre = id;
            }
        }
        self.rebuild_rows();
        self.selected = self
            .rows
            .iter()
            .position(|&(id, _)| id == selected_id)
            .unwrap_or(0);
    }

    fn refresh_file_view(&mut self, view: &ScanView) {
        let Some(files) = &self.files else { return };
        let same_folder = self.selected_folder().is_some_and(|folder| {
            folder.path == view.selected_path
                && Some(folder_identity(folder)) == view.selected_identity
        });
        if !same_folder {
            self.files = None;
        } else if let Some(job) = &mut self.listing {
            job.relist_on_finish = true;
        } else {
            self.list_files(files.entries.get(files.selected).cloned());
        }
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        let mut pending = vec![(0, 0)];
        while let Some((id, depth)) = pending.pop() {
            self.rows.push((id, depth));
            if self.expanded.contains(&id) {
                pending.extend(
                    self.scan.folders[id]
                        .children
                        .iter()
                        .rev()
                        .map(|&id| (id, depth + 1)),
                );
            }
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        if matches!(key.code, KeyCode::Char('q' | 'Q'))
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            if self.moving_to_trash() {
                self.status = "Move to Trash in progress · Quit after it finishes".into();
                return true;
            }
            return false;
        }
        if self.trash.is_some() {
            self.confirm_trash_key(key);
            return true;
        }
        if self.preparing_trash() {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('n' | 'N'))
                && let Some(ItemJob::PrepareTrash { cancelled, .. }) = &mut self.item_job
            {
                *cancelled = true;
                self.status = "Move to Trash cancelled".into();
            }
            return true;
        }
        if self.help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                self.help = false;
            }
            return true;
        }
        match key.code {
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('h' | 'H' | 'd' | 'D' | 'r' | 'R') if self.moving_to_trash() => (),
            KeyCode::Char('h' | 'H') => match home() {
                Ok(scope) => self.start(scope),
                Err(err) => self.status = err.to_string(),
            },
            KeyCode::Char('d' | 'D') => self.start(Scope::StartupDisk),
            KeyCode::Char('r' | 'R') => self.refresh(),
            KeyCode::Tab => self.toggle_files(),
            KeyCode::Char('o' | 'O' | 't' | 'T' | 'x' | 'X') | KeyCode::Delete => {
                self.item_action(key.code)
            }
            KeyCode::Esc => self.back(),
            key => match &mut self.files {
                Some(files) => files.key(key),
                None => self.tree_key(key),
            },
        }
        true
    }

    fn confirm_trash_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y' | 'Y')
                if key.kind == KeyEventKind::Press
                    && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
            {
                let item = self.trash.take().unwrap();
                self.status = "Moving to Trash…".into();
                self.item_job = Some(ItemJob::MoveToTrash(thread::spawn(move || {
                    item.move_to_trash()
                })));
            }
            KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                self.trash = None;
                self.status = "Move to Trash cancelled".into();
            }
            _ => {}
        }
    }

    fn back(&mut self) {
        if self.cancel_listing() {
            self.status = "File listing cancelled".into();
        } else if self.worker.is_some() {
            self.cancel();
        } else if let Some(files) = &mut self.files
            && files.preview.take().is_none()
        {
            self.files = None;
        }
    }

    fn tree_key(&mut self, key: KeyCode) {
        let Some(&(id, _)) = self.rows.get(self.selected) else {
            return;
        };
        let folder = &self.scan.folders[id];
        match key {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.rows.len() - 1),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = self.rows.len() - 1,
            KeyCode::Right if !folder.children.is_empty() => {
                if self.expanded.insert(id) {
                    self.rebuild_rows();
                } else {
                    self.selected += 1;
                }
            }
            KeyCode::Left => {
                if self.expanded.remove(&id) && !folder.children.is_empty() {
                    self.rebuild_rows();
                } else if let Some(parent) = folder.parent {
                    self.selected = self.rows[..self.selected]
                        .iter()
                        .rposition(|&(id, _)| id == parent)
                        .unwrap();
                }
            }
            KeyCode::Enter => self.centre = id,
            KeyCode::Backspace => self.centre = self.scan.folders[self.centre].parent.unwrap_or(0),
            _ => {}
        }
        if self.rows[self.selected].0 != id && self.cancel_listing() {
            self.status = "File listing cancelled".into();
        }
    }

    fn selected_folder(&self) -> Option<&scan::Folder> {
        self.rows
            .get(self.selected)
            .map(|&(id, _)| &self.scan.folders[id])
    }

    fn toggle_files(&mut self) {
        if self.files.take().is_some() {
            self.cancel_listing();
            return;
        }
        if self.cancel_listing() {
            self.status = "File listing cancelled".into();
        } else {
            self.list_files(None);
        }
    }

    fn list_files(&mut self, selected_file: Option<actions::FileEntry>) {
        if self.listing.is_some() {
            self.status = "Waiting for previous file listing".into();
            return;
        }
        let Some(folder) = self.selected_folder() else {
            return;
        };
        let Some(path) = folder.path.clone() else {
            return;
        };
        let identity = folder_identity(folder);
        let source = path.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&cancelled);
        self.status = format!("Listing files · {}", path.display());
        self.listing = Some(ListingWorker {
            handle: thread::spawn(move || {
                let (entries, skipped) = actions::files(&source, identity, &shared)?;
                let selected = selected_file
                    .and_then(|old| {
                        entries.iter().position(|entry| {
                            entry.path == old.path && entry.identity == old.identity
                        })
                    })
                    .unwrap_or(0);
                Ok(ListedFiles {
                    entries,
                    selected,
                    skipped,
                })
            }),
            cancelled,
            relist_on_finish: false,
            path,
        });
    }

    fn listing_active(&self) -> bool {
        self.listing
            .as_ref()
            .is_some_and(|job| job.relist_on_finish || !job.cancelled.load(Ordering::Relaxed))
    }

    fn cancel_listing(&mut self) -> bool {
        // Keep the worker slot until completion, even if a filesystem call is stalled.
        self.listing.as_mut().is_some_and(|job| {
            let relist = std::mem::take(&mut job.relist_on_finish);
            !job.cancelled.swap(true, Ordering::Relaxed) || relist
        })
    }

    fn finish_listing(&mut self) {
        if !self
            .listing
            .as_ref()
            .is_some_and(|job| job.handle.is_finished())
        {
            return;
        }
        let job = self.listing.take().unwrap();
        if job.cancelled.load(Ordering::Relaxed) {
            if job.relist_on_finish
                && let Some(files) = &self.files
            {
                self.list_files(files.entries.get(files.selected).cloned());
            }
            return;
        }
        match job.handle.join() {
            Ok(Ok(ListedFiles {
                entries,
                selected,
                skipped,
            })) => {
                self.status = format!(
                    "{} files · {} unreadable · {}",
                    entries.len(),
                    skipped,
                    job.path.display()
                );
                self.files = Some(FileView {
                    entries,
                    selected,
                    preview: None,
                });
            }
            Ok(Err(err)) => self.status = format!("Could not list files: {err}"),
            Err(_) => self.status = "File listing worker failed".into(),
        }
    }

    fn item_action(&mut self, key: KeyCode) {
        if self.item_job.is_some() || self.listing_active() {
            return;
        }
        let (path, directory, identity) = if let Some(files) = &self.files {
            let Some(entry) = files.entries.get(files.selected) else {
                return;
            };
            (entry.path.clone(), false, entry.identity)
        } else {
            let Some(folder) = self.selected_folder() else {
                return;
            };
            let Some(path) = folder.path.clone() else {
                return;
            };
            (path, true, folder_identity(folder))
        };
        match key {
            KeyCode::Char('t' | 'T') => {
                self.status = "Opening folder in Herdr…".into();
                self.item_job = Some(ItemJob::Open(thread::spawn(
                    move || match actions::herdr_tab(&path, directory, identity) {
                        Ok(()) => "Opened folder in Herdr".into(),
                        Err(err) => format!("Could not open Herdr tab: {err}"),
                    },
                )));
            }
            KeyCode::Char('o' | 'O') => {
                self.status = "Opening in Finder…".into();
                self.item_job = Some(ItemJob::Open(thread::spawn(move || match actions::finder(
                    &path, directory, identity,
                ) {
                    Ok(()) => "Opened in Finder".into(),
                    Err(err) => format!("Could not open Finder: {err}"),
                })));
            }
            _ if directory && !self.can_trash_folder() => {
                self.status = "The scan root and startup volumes cannot be moved to Trash".into()
            }
            _ if self.worker.is_some() => (),
            _ => {
                self.status = "Checking item for Move to Trash…".into();
                self.item_job = Some(ItemJob::PrepareTrash {
                    handle: thread::spawn(move || {
                        actions::PendingTrash::new(path, directory, identity)
                    }),
                    cancelled: false,
                });
            }
        }
    }

    fn preparing_trash(&self) -> bool {
        matches!(
            self.item_job,
            Some(ItemJob::PrepareTrash {
                cancelled: false,
                ..
            })
        )
    }

    fn moving_to_trash(&self) -> bool {
        matches!(self.item_job, Some(ItemJob::MoveToTrash(_)))
    }

    fn finish_item_job(&mut self) {
        if !self.item_job.as_ref().is_some_and(ItemJob::is_finished) {
            return;
        }
        match self.item_job.take().unwrap() {
            ItemJob::Open(handle) => {
                self.status = handle
                    .join()
                    .unwrap_or_else(|_| "Open worker failed".into());
            }
            ItemJob::PrepareTrash {
                cancelled: true, ..
            } => (),
            ItemJob::PrepareTrash { handle, .. } => match handle.join() {
                Ok(Ok(item)) => self.trash = Some(item),
                Ok(Err(err)) => self.status = format!("Could not prepare Move to Trash: {err}"),
                Err(_) => self.status = "Move to Trash preparation worker failed".into(),
            },
            ItemJob::MoveToTrash(handle) => match handle.join() {
                Ok(Ok(path)) => {
                    if let Some(files) = &mut self.files
                        && let Some(index) = files.entries.iter().position(|file| file.path == path)
                    {
                        files.entries.remove(index);
                        if index == files.selected {
                            files.preview = None;
                        } else if index < files.selected {
                            files.selected -= 1;
                        }
                        files.selected = files.selected.min(files.entries.len().saturating_sub(1));
                        self.refresh();
                    } else {
                        self.cancel_listing();
                        self.launch(None);
                        self.status = "Entire scan scope".into();
                    }
                    self.status.insert_str(0, "Moved to Trash · ");
                }
                Ok(Err(err)) => self.status = format!("Could not move to Trash: {err}"),
                Err(_) => self.status = "Move to Trash worker failed".into(),
            },
        }
    }

    fn can_trash_folder(&self) -> bool {
        self.selected_folder()
            .and_then(|folder| folder.parent)
            .is_some_and(|id| self.scan.folders[id].path.is_some())
    }

    pub(crate) fn select_ring(&mut self, position: Position) {
        if self.help
            || self.rows.is_empty()
            || self.files.is_some()
            || self.trash.is_some()
            || self.preparing_trash()
        {
            return;
        }
        let Some(id) = rings::hit(&self.scan, self.centre, self.chart_area, position) else {
            return;
        };
        if self.rows[self.selected].0 != id && self.cancel_listing() {
            self.status = "File listing cancelled".into();
        }
        let mut ancestor = self.scan.folders[id].parent;
        while let Some(parent) = ancestor {
            self.expanded.insert(parent);
            ancestor = self.scan.folders[parent].parent;
        }
        self.rebuild_rows();
        self.selected = self.rows.iter().position(|&(row, _)| row == id).unwrap();
    }
}

fn folder_identity(folder: &scan::Folder) -> actions::ItemIdentity {
    actions::ItemIdentity {
        device: folder.device,
        inode: folder.inode,
    }
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 || unit == "TiB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    unreachable!()
}

#[cfg(test)]
mod action_tests {
    use super::*;

    #[test]
    fn trashing_a_file_keeps_the_current_file_view_open() -> io::Result<()> {
        let root = std::env::temp_dir()
            .canonicalize()?
            .join(format!("hdd-analyser-trash-view-{}", std::process::id()));
        let folder = root.join("documents");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&folder)?;
        let removed = folder.join("removed.txt");
        let kept = folder.join("kept.txt");
        std::fs::write(&removed, "remove")?;
        std::fs::write(&kept, "keep")?;
        let mut app = App::new(Scope::Folder(root.clone()), Picker::halfblocks());
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.worker.is_some() && Instant::now() < deadline {
            app.finish_scan();
            thread::yield_now();
        }
        app.selected = 1;
        app.toggle_files();
        while app.listing.is_some() && Instant::now() < deadline {
            app.finish_listing();
            thread::yield_now();
        }
        std::fs::remove_file(&removed)?;
        app.item_job = Some(ItemJob::MoveToTrash(thread::spawn(move || Ok(removed))));
        while (app.item_job.is_some() || app.worker.is_some() || app.listing.is_some())
            && Instant::now() < deadline
        {
            app.finish_item_job();
            app.finish_scan();
            app.finish_listing();
            assert!(app.files.is_some());
            thread::yield_now();
        }
        std::fs::remove_dir_all(&root)?;
        assert!(app.item_job.is_none() && app.worker.is_none() && app.listing.is_none());
        assert_eq!(app.selected_folder().unwrap().path.as_ref(), Some(&folder));
        let files = app.files.unwrap();
        assert_eq!(files.entries.len(), 1);
        assert_eq!(files.entries[files.selected].path, kept);
        Ok(())
    }

    #[test]
    fn quit_does_not_abandon_a_confirmed_trash_move() {
        let mut app = App::new(Scope::Folder(PathBuf::new()), Picker::halfblocks());
        let (finish, wait) = std::sync::mpsc::channel();
        app.item_job = Some(ItemJob::MoveToTrash(thread::spawn(move || {
            wait.recv().unwrap();
            Err(io::Error::other("Test move failed"))
        })));
        let quit = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        let stayed_open = app.key(quit);
        finish.send(()).unwrap();
        // Joining the test worker here makes completion deterministic.
        let ItemJob::MoveToTrash(handle) = app.item_job.take().unwrap() else {
            unreachable!()
        };
        let _ = handle.join();
        assert!(stayed_open);
        assert!(!app.key(quit));
    }

    #[test]
    fn refresh_relists_after_the_cancelled_worker_releases_its_slot() -> io::Result<()> {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .canonicalize()?;
        let scope = Scope::Folder(folder.clone());
        let mut app = App::new(scope.clone(), Picker::halfblocks());
        let (branch, scan) = app.worker.take().unwrap().handle.join().unwrap()?;
        app.apply_scan(branch, scan);
        app.files = Some(FileView {
            entries: Vec::new(),
            selected: 0,
            preview: None,
        });
        let (finish, wait) = std::sync::mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        app.listing = Some(ListingWorker {
            handle: thread::spawn(move || {
                wait.recv().unwrap();
                Err(io::ErrorKind::Interrupted.into())
            }),
            cancelled: Arc::clone(&cancelled),
            relist_on_finish: false,
            path: folder.clone(),
        });
        app.apply_scan(None, scan::scan(scope, &ScanProgress::default())?);
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(Arc::ptr_eq(
            &app.listing.as_ref().unwrap().cancelled,
            &cancelled
        ));
        finish.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.listing.is_some() && Instant::now() < deadline {
            app.finish_listing();
            thread::yield_now();
        }
        assert!(app.listing.is_none());
        assert!(
            app.files
                .unwrap()
                .entries
                .iter()
                .any(|entry| entry.path == folder.join("main.rs"))
        );
        Ok(())
    }

    #[test]
    fn escape_closes_help_then_preview_then_files() {
        let mut app = App::new(Scope::Folder(PathBuf::new()), Picker::halfblocks());
        let _ = app.worker.take().unwrap().handle.join();
        app.files = Some(FileView {
            entries: Vec::new(),
            selected: 0,
            preview: Some(preview::Preview::new(PathBuf::new())),
        });
        app.help = true;
        let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        app.key(escape);
        assert!(!app.help);
        assert!(app.files.as_ref().unwrap().preview.is_some());
        app.key(escape);
        assert!(app.files.as_ref().unwrap().preview.is_none());
        app.key(escape);
        assert!(app.files.is_none());
    }

    #[test]
    fn cancelled_file_listing_keeps_its_slot_and_cannot_reopen_the_view() {
        let mut app = App::new(Scope::Folder(PathBuf::new()), Picker::halfblocks());
        let _ = app.worker.take().unwrap().handle.join();
        let (finish, wait) = std::sync::mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        app.listing = Some(ListingWorker {
            handle: thread::spawn(move || {
                wait.recv().unwrap();
                Ok(ListedFiles {
                    entries: Vec::new(),
                    selected: 0,
                    skipped: 0,
                })
            }),
            cancelled: Arc::clone(&cancelled),
            relist_on_finish: false,
            path: PathBuf::from("cancelled listing"),
        });
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.toggle_files();
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(Arc::ptr_eq(
            &app.listing.as_ref().unwrap().cancelled,
            &cancelled
        ));
        assert_eq!(app.status, "Waiting for previous file listing");
        finish.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.listing.is_some() && Instant::now() < deadline {
            app.finish_listing();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(app.listing.is_none());
        assert!(app.files.is_none());
        assert_eq!(app.status, "Waiting for previous file listing");
    }
}
