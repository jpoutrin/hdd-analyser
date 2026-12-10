use std::sync::atomic::Ordering;

use ratatui::{
    Frame,
    layout::{
        Constraint,
        Constraint::{Fill, Length, Percentage},
        Layout, Rect,
    },
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
};

use super::{App, FileView, SCAN_TICK, size};
use crate::rings;

impl App {
    pub(crate) fn draw(&mut self, frame: &mut Frame) {
        let footer = self.footer(frame.area().width);
        let [status, body, detail, keys] =
            Layout::vertical([Length(1), Fill(1), Length(1), Length(footer.len() as u16)])
                .areas(frame.area());
        self.draw_status(frame, status);
        frame.render_widget(Paragraph::new(footer), keys);
        if self.draw_overlay(frame, body) {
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
        self.draw_tree_and_rings(frame, body, detail);
    }

    fn draw_status(&self, frame: &mut Frame, status: Rect) {
        let status_text = if self.scan.skipped > 0 {
            format!(
                "Incomplete: {} unreadable entries · {}",
                self.scan.skipped, self.status
            )
        } else {
            self.status.clone()
        };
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
                "{spinner} {action} · {entries} entries checked · {status_text}"
            ))
        } else {
            Paragraph::new(status_text)
        };
        frame.render_widget(message.fg(Color::Cyan), status);
    }

    fn draw_overlay(&self, frame: &mut Frame, body: Rect) -> bool {
        if self.help {
            frame.render_widget(
                Paragraph::new("Navigation\n↑/↓ or click a ring: Select folder  ·  ←/→: Collapse/expand\nEnter: Zoom rings  ·  Backspace: Zoom out\n\nSelected item\nTab: Files/tree  ·  V: Preview  ·  O: Finder  ·  T: Herdr tab\nDelete/X: Trash  ·  ↑/↓: Select file with preview open\nPage Up/Page Down: Scroll text or turn PDF pages  ·  ←/→: Scroll sideways or turn PDF pages\n\nScans\nR: Refresh selected folder (root: refresh all)\nH: Scan home  ·  D: Scan startup disk\n\nEsc: Back/cancel  ·  Q: Quit  ·  ?: Close help")
                    .wrap(Wrap { trim: true })
                    .block(Block::bordered().title(" Shortcuts · Esc to close ")),
                body,
            );
            return true;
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
            return true;
        }
        false
    }

    fn draw_tree_and_rings(&mut self, frame: &mut Frame, body: Rect, detail: Rect) {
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
        let mut lines = vec![Line::default()];
        for (key, label) in self.shortcuts() {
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

    fn shortcuts(&self) -> Vec<(&'static str, &'static str)> {
        let mut actions = Vec::new();
        if self.help {
            actions.push(("Esc", "Close help"));
        } else if self.trash.is_some() {
            actions.extend([("Y", "Move to Trash"), ("Esc", "Cancel")]);
        } else if self.preparing_trash() {
            actions.push(("Esc", "Cancel Move to Trash"));
        } else {
            let folder_id = self.rows.get(self.selected).map(|&(id, _)| id);
            if self.listing_active() {
                actions.push(("Esc", "Cancel file listing"));
            } else if self.worker.is_some() {
                actions.push(("Esc", "Cancel scan"));
            }
            if !self.moving_to_trash() {
                actions.push((
                    "R",
                    if folder_id.unwrap_or(0) == 0 {
                        "Refresh all"
                    } else {
                        "Refresh folder"
                    },
                ));
            }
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
            } else if self.listing.is_none()
                && self
                    .selected_folder()
                    .is_some_and(|folder| folder.path.is_some())
            {
                actions.push(("Tab", "Files"));
            }
            if self.item_job.is_none()
                && !self.listing_active()
                && self.files.as_ref().map_or_else(
                    || {
                        self.selected_folder()
                            .is_some_and(|folder| folder.path.is_some())
                    },
                    |files| !files.entries.is_empty(),
                )
            {
                actions.push(("O", "Finder"));
                if self.worker.is_none() && (self.files.is_some() || self.can_trash_folder()) {
                    actions.push(("X", "Trash"));
                }
            }
            actions.push(("?", "All keys"));
        }
        actions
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::Scope;
    use ratatui::{Terminal, backend::TestBackend};
    use ratatui_image::picker::Picker;

    #[test]
    fn ring_hit_area_follows_layout_and_help_changes_shortcuts() {
        let mut app = App::new(Scope::Folder(Default::default()), Picker::halfblocks());
        let mut wide = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut narrow = Terminal::new(TestBackend::new(50, 24)).unwrap();
        wide.draw(|frame| app.draw(frame)).unwrap();
        let wide_chart = app.chart_area;
        narrow.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.chart_area.x < wide_chart.x);
        assert!(app.chart_area.y > wide_chart.y);
        app.help = true;
        narrow.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(app.shortcuts(), [("Esc", "Close help")]);
    }
}
