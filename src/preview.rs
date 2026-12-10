use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Cursor, Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread::{self, JoinHandle},
};

use image::{DynamicImage, ImageReader, Limits, imageops::FilterType};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::KeyCode,
    layout::Rect,
    style::Color,
    widgets::{Block, Paragraph, Widget, Wrap},
};
use ratatui_image::{
    Resize, StatefulImage,
    picker::{Picker, ProtocolType},
    protocol::StatefulProtocol,
};

const FILE_BYTES: u64 = 32 * 1024 * 1024;
const TEXT_BYTES: usize = 256 * 1024;
const TEXT_LINES: usize = 4_000;

pub struct Preview {
    path: PathBuf,
    state: State,
    scroll: (u16, u16),
    height: u16,
}

enum State {
    Loading(PathBuf, JoinHandle<Result<Content, String>>),
    Ready(Content),
    Failed(String),
}

enum Content {
    Text(String),
    Raster {
        image: DynamicImage,
        pdf: Option<(usize, usize)>,
        graphics: Option<Box<StatefulProtocol>>,
    },
}

impl Preview {
    pub fn new(path: PathBuf) -> Self {
        Self {
            state: Self::loading(&path),
            path,
            scroll: (0, 0),
            height: 1,
        }
    }

    fn loading(path: &Path) -> State {
        let source = path.to_owned();
        State::Loading(source.clone(), thread::spawn(move || load(&source)))
    }

    pub fn select(&mut self, path: PathBuf) {
        self.path = path;
        self.scroll = (0, 0);
        // Finish the active decode before starting another, even during key repeat.
        if !matches!(self.state, State::Loading(..)) {
            self.state = Self::loading(&self.path);
        }
    }

    pub fn poll(&mut self) -> bool {
        if let State::Loading(_, worker) = &self.state {
            if !worker.is_finished() {
                return true;
            }
            let State::Loading(source, worker) = std::mem::replace(
                &mut self.state,
                State::Failed("Preview worker failed".into()),
            ) else {
                unreachable!()
            };
            let result = worker.join();
            if source != self.path {
                self.state = Self::loading(&self.path);
                return true;
            }
            if let Ok(result) = result {
                self.state = match result {
                    Ok(content) => State::Ready(content),
                    Err(err) => State::Failed(err),
                };
            }
        }
        false
    }

    pub fn key(&mut self, key: KeyCode) {
        match &self.state {
            State::Ready(Content::Text(text)) => {
                let last = (text.lines().count() as u16).saturating_sub(self.height);
                let (row, column) = &mut self.scroll;
                match key {
                    KeyCode::PageUp => *row = row.saturating_sub(self.height),
                    KeyCode::PageDown => *row = row.saturating_add(self.height).min(last),
                    KeyCode::Home => *row = 0,
                    KeyCode::End => *row = last,
                    KeyCode::Left => *column = column.saturating_sub(4),
                    KeyCode::Right => *column = column.saturating_add(4),
                    _ => {}
                }
            }
            State::Ready(Content::Raster {
                pdf: Some((page, pages)),
                ..
            }) => {
                let next = match key {
                    KeyCode::Left | KeyCode::PageUp if *page > 1 => page - 1,
                    KeyCode::Right | KeyCode::PageDown if page < pages => page + 1,
                    _ => return,
                };
                let pages = *pages;
                let path = self.path.clone();
                self.state = State::Loading(
                    path.clone(),
                    thread::spawn(move || pdf_page(&path, next, pages)),
                );
            }
            _ => {}
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, picker: &Picker) {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let block = Block::bordered().title(format!(" Preview: {name} "));
        let inner = block.inner(area);
        self.height = inner.height.max(1);
        match &mut self.state {
            State::Loading(..) => {
                frame.render_widget(Paragraph::new("Loading preview…").block(block), area)
            }
            State::Failed(err) => frame.render_widget(
                Paragraph::new(err.as_str())
                    .wrap(Wrap { trim: false })
                    .block(block),
                area,
            ),
            State::Ready(Content::Text(text)) => {
                self.scroll.0 = self
                    .scroll
                    .0
                    .min((text.lines().count() as u16).saturating_sub(self.height));
                let footer = " PgUp/PgDn Scroll · ←→ Sideways ";
                let text = if text.is_empty() {
                    "(empty file)"
                } else {
                    text.as_str()
                };
                frame.render_widget(
                    Paragraph::new(text)
                        .scroll(self.scroll)
                        .block(block.title_bottom(footer)),
                    area,
                );
            }
            State::Ready(Content::Raster {
                image,
                pdf,
                graphics,
            }) => {
                let mode = draw_raster(frame, inner, image, graphics, picker);
                let footer = if let Some((page, pages)) = pdf {
                    format!(" Page {page}/{pages} · ←→ Page · {mode} ")
                } else {
                    format!(" {mode} ")
                };
                frame.render_widget(block.title_bottom(footer), area);
            }
        }
    }
}

fn load(path: &Path) -> Result<Content, String> {
    let metadata = fs::symlink_metadata(path).map_err(message)?;
    if !metadata.is_file() {
        return Err("The selected path is no longer a regular file".into());
    }
    if metadata.len() > FILE_BYTES {
        return Err("File too large to preview (32 MiB limit).".into());
    }
    let mut reader = BufReader::new(File::open(path).map_err(message)?);
    if reader.fill_buf().map_err(message)?.starts_with(b"%PDF-")
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
    {
        let info = poppler("pdfinfo", &[], path)?;
        let pages = String::from_utf8_lossy(&info)
            .lines()
            .find_map(|line| {
                line.strip_prefix("Pages:")?
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|&count| count > 0)
            })
            .ok_or_else(|| "Could not read the PDF page count".to_owned())?;
        return pdf_page(path, 1, pages);
    }
    let image = ImageReader::new(&mut reader)
        .with_guessed_format()
        .map_err(message)?;
    if image.format().is_some() {
        return Ok(Content::Raster {
            image: decode(image)?,
            pdf: None,
            graphics: None,
        });
    }
    let mut bytes = Vec::new();
    reader
        .take(TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(message)?;
    text_preview(&bytes)
}

fn text_preview(bytes: &[u8]) -> Result<Content, String> {
    if bytes.len() > TEXT_BYTES {
        return Err("Text file too large to preview (256 KiB limit).".into());
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let unsupported =
        || "No preview available. Expected UTF-8 text, PNG, JPEG, GIF, WebP, or PDF.".to_owned();
    if bytes.contains(&0) {
        return Err(unsupported());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| unsupported())?;
    if text.lines().nth(TEXT_LINES).is_some() {
        return Err("Text file too large to preview (4,000 line limit).".into());
    }
    let text = text
        .lines()
        .map(|line| {
            line.replace('\t', "    ")
                .chars()
                .map(|ch| if ch.is_control() { '�' } else { ch })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Content::Text(text))
}

fn decode<R: BufRead + Seek>(mut reader: ImageReader<R>) -> Result<DynamicImage, String> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(8_192);
    limits.max_image_height = Some(8_192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|err| match err {
        image::ImageError::Limits(_) => "Image too large to preview.".into(),
        _ => message(err),
    })?;
    Ok(if image.width().max(image.height()) > 1_200 {
        image.resize(1_200, 1_200, FilterType::Triangle)
    } else {
        image
    })
}

fn pdf_page(path: &Path, page: usize, pages: usize) -> Result<Content, String> {
    let number = page.to_string();
    let bytes = poppler(
        "pdftoppm",
        &[
            "-f",
            &number,
            "-l",
            &number,
            "-singlefile",
            "-scale-to",
            "1200",
            "-png",
        ],
        path,
    )?;
    let image = decode(ImageReader::with_format(
        Cursor::new(bytes),
        image::ImageFormat::Png,
    ))?;
    Ok(Content::Raster {
        image,
        pdf: Some((page, pages)),
        graphics: None,
    })
}

fn poppler(tool: &str, args: &[&str], path: &Path) -> Result<Vec<u8>, String> {
    let output = Command::new(tool)
        .args(args)
        .arg(path)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                "PDF previews require Poppler (brew install poppler)".into()
            } else {
                message(err)
            }
        })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(error
        .lines()
        .next()
        .filter(|line| !line.is_empty())
        .unwrap_or("Could not render PDF")
        .to_owned())
}

fn message(err: impl std::fmt::Display) -> String {
    err.to_string()
}

fn draw_raster(
    frame: &mut Frame,
    area: Rect,
    image: &DynamicImage,
    graphics: &mut Option<Box<StatefulProtocol>>,
    picker: &Picker,
) -> &'static str {
    let mode = match picker.protocol_type() {
        ProtocolType::Kitty => "Kitty graphics",
        ProtocolType::Iterm2 => "iTerm2 graphics",
        ProtocolType::Sixel => "Sixel graphics",
        ProtocolType::Halfblocks => {
            frame.render_widget(Raster(image), area);
            return "Terminal blocks";
        }
    };
    if !area.is_empty() {
        let protocol =
            graphics.get_or_insert_with(|| Box::new(picker.new_resize_protocol(image.clone())));
        let resize = Resize::Fit(Some(FilterType::Triangle));
        let fit = protocol.size_for(resize.clone(), area.as_size());
        let image_area = Rect::new(
            area.x + area.width.saturating_sub(fit.width) / 2,
            area.y + area.height.saturating_sub(fit.height) / 2,
            area.width.min(fit.width),
            area.height.min(fit.height),
        );
        frame.render_stateful_widget(
            StatefulImage::default().resize(resize),
            image_area,
            protocol.as_mut(),
        );
        if protocol
            .last_encoding_result()
            .is_some_and(|result| result.is_err())
        {
            frame.render_widget(Raster(image), area);
            return "Terminal blocks";
        }
    }
    mode
}

struct Raster<'a>(&'a DynamicImage);

impl Widget for Raster<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let image = self
            .0
            .resize(
                u32::from(area.width),
                u32::from(area.height) * 2,
                FilterType::Triangle,
            )
            .into_rgba8();
        let left = area.x + (area.width - image.width() as u16) / 2;
        let top = area.y + (area.height - image.height().div_ceil(2) as u16) / 2;
        let color = |x, y| {
            image.get_pixel_checked(x, y).map_or(Color::Reset, |p| {
                if p[3] < 128 {
                    return Color::Reset;
                }
                let step = |channel: u8| ((u16::from(channel) * 5 + 127) / 255) as u8;
                Color::Indexed(16 + 36 * step(p[0]) + 6 * step(p[1]) + step(p[2]))
            })
        };
        for y in 0..image.height().div_ceil(2) {
            for x in 0..image.width() {
                let upper = color(x, y * 2);
                let lower = color(x, y * 2 + 1);
                if let Some(cell) = buf.cell_mut((left + x as u16, top + y as u16)) {
                    if upper != Color::Reset {
                        cell.set_symbol("▀").set_fg(upper).set_bg(lower);
                    } else if lower != Color::Reset {
                        cell.set_symbol("▄").set_fg(lower);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn raster_uses_native_graphics_when_available() {
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            80,
            image::Rgb([255, 0, 0]),
        ));
        let mut picker = Picker::halfblocks();
        let mut terminal = Terminal::new(TestBackend::new(30, 12)).unwrap();
        let mut graphics = None;
        terminal
            .draw(|frame| {
                assert_eq!(
                    draw_raster(frame, frame.area(), &image, &mut graphics, &picker),
                    "Terminal blocks"
                );
            })
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.fg == Color::Indexed(196))
        );

        picker.set_protocol_type(ProtocolType::Kitty);
        terminal
            .draw(|frame| {
                assert_eq!(
                    draw_raster(frame, frame.area(), &image, &mut graphics, &picker),
                    "Kitty graphics"
                );
            })
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol().contains("\x1b_G"))
        );
    }

    #[test]
    fn text_preview_rejects_binary_and_bounds_text() {
        assert!(text_preview(b"a\0b").is_err());
        let source = format!("a\t\u{1b}\n{}", "line\n".repeat(TEXT_LINES - 1));
        let Content::Text(text) = text_preview(source.as_bytes()).unwrap() else {
            panic!("expected text preview")
        };
        assert!(
            matches!(text_preview(format!("{source}one more").as_bytes()), Err(error) if error.contains("4,000 line"))
        );
        assert!(
            matches!(text_preview(&vec![b'a'; TEXT_BYTES + 1]), Err(error) if error.contains("256 KiB"))
        );
        assert!(text.starts_with("a    �\n"));
        assert_eq!(text.lines().count(), TEXT_LINES);
    }
}
