mod rings;
mod scan;

use std::{
    collections::HashSet,
    env, io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout},
    style::{Color, Style, Stylize},
    widgets::{Block, Cell, Paragraph, Row, Table, TableState},
};
use scan::{Scan, Scope};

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
    ratatui::run(|terminal| {
        let mut app = App::new(scope);
        loop {
            app.finish_scan();
            terminal.draw(|frame| app.draw(frame))?;
            if app.worker.is_some() && !event::poll(Duration::from_millis(120))? {
                continue;
            }
            if let Event::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
                && !app.key(key)
            {
                return Ok(());
            }
        }
    })
}

fn home() -> io::Result<Scope> {
    env::home_dir()
        .map(Scope::Folder)
        .ok_or_else(|| io::Error::other("Home folder not found"))
}

struct App {
    scope: Scope,
    worker: Option<(JoinHandle<io::Result<Scan>>, Arc<AtomicBool>)>,
    scan: Scan,
    status: String,
    expanded: HashSet<usize>,
    rows: Vec<(usize, usize)>,
    selected: usize,
    centre: usize,
}

impl App {
    fn new(scope: Scope) -> Self {
        let mut app = Self {
            scope: scope.clone(),
            worker: None,
            scan: Scan::default(),
            status: String::new(),
            expanded: HashSet::new(),
            rows: Vec::new(),
            selected: 0,
            centre: 0,
        };
        app.start(scope);
        app
    }

    fn start(&mut self, scope: Scope) {
        self.cancel();
        self.status = match &scope {
            Scope::Folder(path) => format!("Scanning {}…", path.display()),
            Scope::StartupDisk => "Scanning the System and Data volumes…".into(),
        };
        self.scope = scope.clone();
        self.scan = Scan::default();
        self.expanded = HashSet::from([0]);
        self.rows.clear();
        self.selected = 0;
        self.centre = 0;
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        self.worker = Some((thread::spawn(move || scan::scan(scope, &flag)), cancelled));
    }

    fn cancel(&mut self) {
        if let Some((_, flag)) = self.worker.take() {
            flag.store(true, Ordering::Relaxed);
            self.status = "Scan cancelled".into();
        }
    }

    fn finish_scan(&mut self) {
        if !self
            .worker
            .as_ref()
            .is_some_and(|(worker, _)| worker.is_finished())
        {
            return;
        }
        let (worker, _) = self.worker.take().unwrap();
        match worker.join() {
            Ok(Ok(scan)) => {
                self.scan = scan;
                self.rebuild_rows();
                self.status = format!(
                    "{} allocated · {} folders",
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
        match key.code {
            KeyCode::Char('q' | 'Q') => return false,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return false,
            KeyCode::Char('h' | 'H') => match home() {
                Ok(scope) => self.start(scope),
                Err(err) => self.status = err.to_string(),
            },
            KeyCode::Char('d' | 'D') => self.start(Scope::StartupDisk),
            KeyCode::Char('r' | 'R') => self.start(self.scope.clone()),
            KeyCode::Esc => self.cancel(),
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

    fn draw(&self, frame: &mut Frame) {
        use Constraint::{Fill, Length, Percentage};
        let [status, body, detail, keys] =
            Layout::vertical([Length(1), Fill(1), Length(1), Length(2)]).areas(frame.area());
        frame.render_widget(Paragraph::new(self.status.as_str()).fg(Color::Cyan), status);
        frame.render_widget(Paragraph::new("↑↓ Select   ←→ Collapse/Expand   Enter Zoom rings   Backspace Zoom out\nH Home scan   D Startup disk   R Rescan   Esc Cancel   Q Quit"), keys);
        let [tree, chart] = if body.width >= 76 {
            Layout::horizontal([Percentage(48), Fill(1)]).areas(body)
        } else {
            Layout::vertical([Percentage(50), Fill(1)]).areas(body)
        };
        let tree_block = Block::bordered().title(" Folders ");
        let chart_block = Block::bordered().title(" Rings ");
        let chart_area = chart_block.inner(chart);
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
            chart_area,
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
