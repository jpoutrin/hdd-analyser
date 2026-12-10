mod actions;
mod preview;
mod rings;
mod scan;

use std::{
    collections::HashSet,
    env, io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use ratatui::{
    Frame,
    crossterm::{
        event::{
            self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
            KeyModifiers, MouseButton, MouseEventKind,
        },
        execute,
    },
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
};
use ratatui_image::picker::{Picker, ProtocolType};
use scan::{Scan, ScanProgress, Scope};

const SCAN_TICK: Duration = Duration::from_millis(120);

const USAGE: &str =
    "Usage: hdd-analyser [--disk | FOLDER]\nWithout arguments, scan your home folder.";

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let arg = args.next();
    if args.next().is_some() {
        return Err(io::Error::other(USAGE));
    }
    let scope = match arg.as_deref().and_then(|arg| arg.to_str()) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("--disk") => Scope::StartupDisk,
        _ => match arg {
            Some(path) => Scope::Folder(path.into()),
            None => home()?,
        },
    };
    // Probe before Crossterm starts reading input, so it doesn't consume terminal replies.
    let mut graphics = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());
    // Herdr forwards Kitty graphics only, even when the outer terminal advertises iTerm2.
    if env::var("TERM_PROGRAM").as_deref() == Ok("herdr")
        && graphics.protocol_type() != ProtocolType::Kitty
    {
        graphics = Picker::halfblocks();
    }
    ratatui::run(|terminal| {
        let _mouse = MouseCapture;
        execute!(io::stdout(), EnableMouseCapture)?;
        let mut app = App::new(scope, graphics);
        loop {
            app.finish_scan();
            let loading_preview = app
                .files
                .as_mut()
                .and_then(|files| files.preview.as_mut())
                .is_some_and(preview::Preview::poll);
            terminal.draw(|frame| app.draw(frame))?;
            if (app.worker.is_some() || loading_preview) && !event::poll(SCAN_TICK)? {
                continue;
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if !app.key(key) {
                        return Ok(());
                    }
                }
                Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                    app.select_ring(Position::new(mouse.column, mouse.row));
                }
                _ => {}
            }
        }
    })
}

struct MouseCapture;

impl Drop for MouseCapture {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableMouseCapture);
    }
}

fn home() -> io::Result<Scope> {
    env::home_dir()
        .map(Scope::Folder)
        .ok_or_else(|| io::Error::other("Home folder not found"))
}

struct ScanWorker {
    handle: JoinHandle<io::Result<(Option<usize>, Scan)>>,
    progress: Arc<ScanProgress>,
    started: Instant,
}

struct FileView {
    entries: Vec<actions::FileEntry>,
    selected: usize,
    preview: Option<preview::Preview>,
}

struct App {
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
    trash: Option<actions::PendingTrash>,
    help: bool,
    graphics: Picker,
}

impl App {
    fn new(scope: Scope, graphics: Picker) -> Self {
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
            trash: None,
            help: false,
            graphics,
        };
        app.start(scope);
        app
    }

    fn start(&mut self, scope: Scope) {
        self.cancel();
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
                if self.scan.skipped > 0 {
                    self.status.push_str(&format!(
                        " · Incomplete: {} unreadable entries",
                        self.scan.skipped
                    ));
                }
            }
            Ok(Err(err)) => self.status = format!("Scan failed: {err}"),
            Err(_) => self.status = "Scan worker failed".into(),
        }
    }

    fn apply_scan(&mut self, branch: Option<usize>, scan: Scan) {
        let initial = self.scan.folders.is_empty();
        let selected = self
            .selected_folder()
            .and_then(|folder| folder.path.clone());
        let centre = self
            .scan
            .folders
            .get(self.centre)
            .and_then(|folder| folder.path.clone());
        let expanded: HashSet<_> = self
            .expanded
            .iter()
            .filter_map(|&id| self.scan.folders.get(id).map(|folder| folder.path.clone()))
            .collect();
        if let Some(id) = branch {
            self.scan.replace_branch(id, scan);
        } else {
            self.scan = scan;
        }
        let mut selected_id = 0;
        self.centre = 0;
        self.expanded.clear();
        if initial {
            self.expanded.insert(0);
        }
        for (id, folder) in self.scan.folders.iter().enumerate() {
            if expanded.contains(&folder.path) {
                self.expanded.insert(id);
            }
            if folder.path == selected {
                selected_id = id;
            }
            if folder.path == centre {
                self.centre = id;
            }
        }
        self.rebuild_rows();
        self.selected = self
            .rows
            .iter()
            .position(|&(id, _)| id == selected_id)
            .unwrap_or(0);
        if let Some(files) = self.files.take()
            && self
                .selected_folder()
                .is_some_and(|folder| folder.path == selected)
        {
            let selected_file = files.entries.get(files.selected).map(|entry| &entry.path);
            self.toggle_files();
            if let Some(files) = &mut self.files {
                files.selected = files
                    .entries
                    .iter()
                    .position(|entry| Some(&entry.path) == selected_file)
                    .unwrap_or(0);
            }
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

    fn key(&mut self, key: KeyEvent) -> bool {
        if matches!(key.code, KeyCode::Char('q' | 'Q'))
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return false;
        }
        if self.trash.is_some() {
            match key.code {
                KeyCode::Char('y' | 'Y')
                    if key.kind == KeyEventKind::Press
                        && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
                {
                    match self.trash.take().unwrap().move_to_trash() {
                        Ok(()) => {
                            self.start(self.scope.clone());
                            self.status.insert_str(0, "Moved to Trash · ");
                        }
                        Err(err) => self.status = format!("Could not move to Trash: {err}"),
                    }
                }
                KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                    self.trash = None;
                    self.status = "Move to Trash cancelled".into();
                }
                _ => {}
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
            KeyCode::Esc => {
                if self.worker.is_some() {
                    self.cancel();
                } else if let Some(files) = &mut self.files
                    && files.preview.take().is_none()
                {
                    self.files = None;
                }
            }
            _ if self.files.is_some() => {
                let files = self.files.as_mut().unwrap();
                if matches!(key.code, KeyCode::Char('v' | 'V')) {
                    if files.preview.take().is_none()
                        && let Some(file) = files.entries.get(files.selected)
                    {
                        files.preview = Some(preview::Preview::new(file.path.clone()));
                    }
                } else {
                    let previous = files.selected;
                    let last = files.entries.len().saturating_sub(1);
                    match key.code {
                        KeyCode::Up => files.selected = files.selected.saturating_sub(1),
                        KeyCode::Down => files.selected = (files.selected + 1).min(last),
                        KeyCode::Home if files.preview.is_none() => files.selected = 0,
                        KeyCode::End if files.preview.is_none() => files.selected = last,
                        key => {
                            if let Some(preview) = &mut files.preview {
                                preview.key(key);
                            }
                        }
                    }
                    if files.selected != previous
                        && let Some(preview) = &mut files.preview
                    {
                        preview.select(files.entries[files.selected].path.clone());
                    }
                }
            }
            _ => {
                let Some(&(id, _)) = self.rows.get(self.selected) else {
                    return true;
                };
                let folder = &self.scan.folders[id];
                match key.code {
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
                    KeyCode::Backspace => {
                        self.centre = self.scan.folders[self.centre].parent.unwrap_or(0)
                    }
                    _ => {}
                }
            }
        }
        true
    }

    fn selected_folder(&self) -> Option<&scan::Folder> {
        self.rows
            .get(self.selected)
            .map(|&(id, _)| &self.scan.folders[id])
    }

    fn toggle_files(&mut self) {
        if self.files.take().is_some() {
            return;
        }
        let Some(path) = self
            .selected_folder()
            .and_then(|folder| folder.path.as_deref())
        else {
            return;
        };
        match actions::files(path) {
            Ok((entries, skipped)) => {
                self.status = format!(
                    "{} files · {} unreadable · {}",
                    entries.len(),
                    skipped,
                    path.display()
                );
                self.files = Some(FileView {
                    entries,
                    selected: 0,
                    preview: None,
                });
            }
            Err(err) => self.status = format!("Could not list files: {err}"),
        }
    }

    fn item_action(&mut self, key: KeyCode) {
        let (path, directory, can_trash): (&Path, _, _) = if let Some(files) = &self.files {
            let Some(entry) = files.entries.get(files.selected) else {
                return;
            };
            (&entry.path, false, true)
        } else {
            let Some(folder) = self.selected_folder() else {
                return;
            };
            let Some(path) = folder.path.as_deref() else {
                return;
            };
            (path, true, self.can_trash_folder())
        };
        match key {
            KeyCode::Char('t' | 'T') => {
                self.status = match actions::herdr_tab(path, directory) {
                    Ok(()) => "Opened folder in Herdr".into(),
                    Err(err) => format!("Could not open Herdr tab: {err}"),
                };
            }
            KeyCode::Char('o' | 'O') => {
                self.status = match actions::finder(path, directory) {
                    Ok(()) => "Opened in Finder".into(),
                    Err(err) => format!("Could not open Finder: {err}"),
                };
            }
            _ if !can_trash => {
                self.status = "The scan root and startup volumes cannot be moved to Trash".into()
            }
            _ if self.worker.is_some() => (),
            _ => match actions::PendingTrash::new(path, directory) {
                Ok(item) => self.trash = Some(item),
                Err(err) => self.status = format!("Could not prepare Move to Trash: {err}"),
            },
        }
    }

    fn can_trash_folder(&self) -> bool {
        self.selected_folder()
            .and_then(|folder| folder.parent)
            .is_some_and(|id| self.scan.folders[id].path.is_some())
    }

    fn select_ring(&mut self, position: Position) {
        if self.help || self.rows.is_empty() || self.files.is_some() || self.trash.is_some() {
            return;
        }
        let Some(id) = rings::hit(&self.scan, self.centre, self.chart_area, position) else {
            return;
        };
        let mut ancestor = self.scan.folders[id].parent;
        while let Some(parent) = ancestor {
            self.expanded.insert(parent);
            ancestor = self.scan.folders[parent].parent;
        }
        self.rebuild_rows();
        self.selected = self.rows.iter().position(|&(row, _)| row == id).unwrap();
    }

    fn draw(&mut self, frame: &mut Frame) {
        use Constraint::{Fill, Length, Percentage};
        let footer = self.footer(frame.area().width);
        let [status, body, detail, keys] =
            Layout::vertical([Length(1), Fill(1), Length(1), Length(footer.len() as u16)])
                .areas(frame.area());
        let message = if let Some(worker) = &self.worker {
            let frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let tick = worker.started.elapsed().as_millis() / SCAN_TICK.as_millis();
            let spinner = frames[(tick % frames.len() as u128) as usize];
            let entries = worker.progress.entries.load(Ordering::Relaxed);
            let action = if self.rows.is_empty() {
                "Scanning"
            } else {
                "Refreshing"
            };
            Paragraph::new(format!(
                "{spinner} {action} · {entries} entries checked · {}",
                self.status
            ))
        } else {
            Paragraph::new(self.status.as_str())
        };
        frame.render_widget(message.fg(Color::Cyan), status);
        frame.render_widget(Paragraph::new(footer), keys);
        if self.help {
            frame.render_widget(
                Paragraph::new("Navigation\n↑/↓ or click a ring: Select folder  ·  ←/→: Collapse/expand\nEnter: Zoom rings  ·  Backspace: Zoom out\n\nSelected item\nTab: Files/tree  ·  V: Preview  ·  O: Finder  ·  T: Herdr tab\nDelete/X: Trash  ·  ↑/↓: Select file with preview open\nPage Up/Page Down: Scroll text or turn PDF pages  ·  ←/→: Scroll sideways or turn PDF pages\n\nScans\nR: Refresh selected folder (root: refresh all)\nH: Scan home  ·  D: Scan startup disk\n\nEsc: Back/cancel  ·  Q: Quit  ·  ?: Close help")
                    .wrap(Wrap { trim: true })
                    .block(Block::bordered().title(" Shortcuts · Esc to close ")),
                body,
            );
            return;
        }
        if let Some(item) = &self.trash {
            frame.render_widget(Clear, body);
            let prompt = format!(
                "Move this item to Trash?\n\n{:?}\n\nY: move to Trash   N/Esc: cancel",
                item.path
            );
            frame.render_widget(
                Paragraph::new(prompt).wrap(Wrap { trim: false }).block(
                    Block::bordered()
                        .title(" Confirm Move to Trash ")
                        .fg(Color::Yellow),
                ),
                body,
            );
            return;
        }
        if let Some(files) = &mut self.files {
            let list = if let Some(preview) = &mut files.preview {
                let [list, pane] = Layout::horizontal([Percentage(35), Fill(1)]).areas(body);
                preview.draw(frame, pane, &self.graphics);
                list
            } else {
                body
            };
            Self::draw_files(frame, list, detail, files);
            return;
        }
        let [tree, chart] = if body.width >= 76 {
            Layout::horizontal([Percentage(48), Fill(1)]).areas(body)
        } else {
            Layout::vertical([Percentage(50), Fill(1)]).areas(body)
        };
        let tree_block = Block::bordered().title(" Folders ");
        let chart_block = Block::bordered().title(" Rings ");
        self.chart_area = chart_block.inner(chart);
        let Some(&(selected, _)) = self.rows.get(self.selected) else {
            frame.render_widget(tree_block, tree);
            frame.render_widget(chart_block, chart);
            return;
        };
        let chart_block = chart_block.title_bottom(format!(
            " {} · {} ",
            self.scan.folders[self.centre].name,
            size(self.scan.folders[self.centre].bytes)
        ));
        frame.render_widget(chart_block, chart);
        frame.render_widget(
            rings::Rings {
                scan: &self.scan,
                centre: self.centre,
                selected,
            },
            self.chart_area,
        );
        let folder = &self.scan.folders[selected];
        let path = folder
            .path
            .as_deref()
            .map_or_else(|| folder.name.clone(), |path| path.display().to_string());
        frame.render_widget(
            Paragraph::new(format!("{} · {}", size(folder.bytes), path)),
            detail,
        );

        let inner = tree_block.inner(tree);
        let height = inner.height.saturating_sub(1) as usize;
        if height == 0 {
            frame.render_widget(tree_block, tree);
            return;
        }
        let offset = self
            .selected
            .saturating_sub(height / 2)
            .min(self.rows.len().saturating_sub(height));
        let rows = self
            .rows
            .iter()
            .skip(offset)
            .take(height)
            .map(|&(id, depth)| {
                let folder = &self.scan.folders[id];
                let arrow = if folder.children.is_empty() {
                    " "
                } else if self.expanded.contains(&id) {
                    "▾"
                } else {
                    "▸"
                };
                let indent = " ".repeat((depth * 2).min((inner.width / 4) as usize));
                let percent = if self.scan.folders[0].bytes == 0 {
                    0.0
                } else {
                    100.0 * folder.bytes as f64 / self.scan.folders[0].bytes as f64
                };
                Row::new([
                    Cell::from(format!("{indent}{arrow} {}", folder.name)),
                    Cell::from(format!("{percent:5.1}%")),
                    Cell::from(size(folder.bytes)),
                ])
            });
        let table = Table::new(rows, [Fill(1), Length(6), Length(10)])
            .header(Row::new(["Folder", "Usage", "Size"]).bold())
            .row_highlight_style(Style::new().reversed())
            .block(tree_block);
        frame.render_stateful_widget(
            table,
            tree,
            &mut TableState::new().with_selected(Some(self.selected - offset)),
        );
    }

    fn footer(&self, width: u16) -> Vec<Line<'static>> {
        let mut actions = Vec::new();
        if self.help {
            actions.push(("Esc", "Close help"));
        } else if self.trash.is_some() {
            actions.extend([("Y", "Move to Trash"), ("Esc", "Cancel")]);
        } else {
            let folder_id = self.rows.get(self.selected).map(|&(id, _)| id);
            if self.worker.is_some() {
                actions.push(("Esc", "Cancel scan"));
            }
            actions.push((
                "R",
                if folder_id.unwrap_or(0) == 0 {
                    "Refresh all"
                } else {
                    "Refresh folder"
                },
            ));
            if let Some(files) = &self.files {
                actions.push(("Tab", "Tree"));
                if !files.entries.is_empty() {
                    actions.push((
                        "V",
                        if files.preview.is_some() {
                            "Close preview"
                        } else {
                            "Preview"
                        },
                    ));
                }
            } else if self
                .selected_folder()
                .is_some_and(|folder| folder.path.is_some())
            {
                actions.push(("Tab", "Files"));
            }
            if self.files.as_ref().map_or_else(
                || {
                    self.selected_folder()
                        .is_some_and(|folder| folder.path.is_some())
                },
                |files| !files.entries.is_empty(),
            ) {
                actions.push(("O", "Finder"));
                if self.worker.is_none() && (self.files.is_some() || self.can_trash_folder()) {
                    actions.push(("X", "Trash"));
                }
            }
            actions.push(("?", "All keys"));
        }
        let mut lines = vec![Line::default()];
        for (key, label) in actions {
            let mut line = lines.last_mut().unwrap();
            if line.width() > 0 && line.width() + key.len() + label.len() + 6 > usize::from(width) {
                lines.push(Line::default());
                line = lines.last_mut().unwrap();
            }
            if !line.spans.is_empty() {
                line.spans.push(Span::raw("   "));
            }
            line.spans.push(Span::styled(
                format!("[{key}]"),
                Style::new().fg(Color::Cyan).bold(),
            ));
            line.spans.push(Span::raw(format!(" {label}")));
        }
        lines
    }

    fn draw_files(frame: &mut Frame, body: Rect, detail: Rect, files: &FileView) {
        let block = Block::bordered().title(" Files in selected folder · Tab/Esc back ");
        if files.entries.is_empty() {
            frame.render_widget(
                Paragraph::new("No readable regular files in this folder").block(block),
                body,
            );
            return;
        }
        let height = block.inner(body).height.saturating_sub(1) as usize;
        let offset = files
            .selected
            .saturating_sub(height / 2)
            .min(files.entries.len().saturating_sub(height));
        let rows = files.entries.iter().skip(offset).take(height).map(|entry| {
            Row::new([
                entry
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                size(entry.bytes),
            ])
        });
        let table = Table::new(rows, [Constraint::Fill(1), Constraint::Length(12)])
            .header(Row::new(["File", "Size"]).bold())
            .row_highlight_style(Style::new().reversed())
            .block(block);
        frame.render_stateful_widget(
            table,
            body,
            &mut TableState::new().with_selected(Some(files.selected - offset)),
        );
        frame.render_widget(
            Paragraph::new(files.entries[files.selected].path.display().to_string()),
            detail,
        );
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
