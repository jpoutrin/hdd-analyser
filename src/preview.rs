use std::{
    fs::{self, File},
    io::{self, BufRead, Cursor, Read, Seek, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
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

const FILE_BYTES: usize = 32 * 1024 * 1024;
const FILE_TOO_LARGE: &str = "File too large to preview (32 MiB limit).";
const TEXT_BYTES: usize = 256 * 1024;
const TEXT_LINES: usize = 4_000;
const PDF_INFO_BYTES: usize = 64 * 1024;
const PDF_PAGE_BYTES: usize = 8 * 1024 * 1024;
const PDF_ERROR_BYTES: usize = 64 * 1024;
const PDF_TIMEOUT: Duration = Duration::from_secs(10);
const PDF_TICK_MS: libc::c_int = 10;

// The app keeps this slot even while the preview pane is closed.
#[derive(Default)]
pub struct Worker {
    active: Option<Active>,
}

struct Active {
    cancelled: Arc<Cancellation>,
    handle: JoinHandle<Result<Content, String>>,
}

impl Worker {
    pub fn poll(&mut self, mut preview: Option<&mut Preview>) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|job| job.handle.is_finished())
        {
            let job = self.active.take().unwrap();
            let result = job.handle.join();
            if let Some(preview) = preview.as_deref_mut()
                && matches!(&preview.state, State::Loading(token) if Arc::ptr_eq(token, &job.cancelled))
            {
                preview.state = match result {
                    Ok(Ok(content)) => State::Ready(content),
                    Ok(Err(err)) => State::Failed(err),
                    Err(_) => State::Failed("Preview worker failed".into()),
                };
            }
        }
        let Some(preview) = preview else {
            return self.active.is_some();
        };
        if self.active.is_none() && matches!(preview.state, State::Queued(_)) {
            let cancelled = Arc::new(Cancellation::default());
            let State::Queued(request) =
                std::mem::replace(&mut preview.state, State::Loading(cancelled.clone()))
            else {
                unreachable!()
            };
            let token = cancelled.clone();
            match thread::Builder::new().spawn(move || {
                let content = request.load(&token)?;
                token.check()?;
                Ok(content)
            }) {
                Ok(handle) => self.active = Some(Active { cancelled, handle }),
                Err(err) => preview.state = State::Failed(message(err)),
            }
        }
        matches!(preview.state, State::Queued(_) | State::Loading(_))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(job) = self.active.take() {
            job.cancelled.request();
            // Wait for subprocess cleanup without joining a blocked file read or image decode.
            let _poppler = job.cancelled.poppler.lock();
        }
    }
}

pub struct Preview {
    path: PathBuf,
    state: State,
    scroll: (u16, u16),
    height: u16,
}

enum State {
    Queued(Request),
    Loading(Arc<Cancellation>),
    Ready(Content),
    Failed(String),
}

enum Request {
    File(PathBuf),
    Pdf(PdfPage),
}

impl Request {
    fn load(self, cancelled: &Cancellation) -> Result<Content, String> {
        match self {
            Self::File(path) => load(&path, cancelled),
            Self::Pdf(page) => pdf_page(page, cancelled),
        }
    }
}

struct PdfPage {
    bytes: Vec<u8>,
    number: usize,
    count: usize,
}

enum Content {
    Text(String),
    Raster {
        image: DynamicImage,
        pdf: Option<PdfPage>,
        graphics: Option<Box<StatefulProtocol>>,
    },
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Preview {
    pub fn new(path: PathBuf) -> Self {
        Self {
            state: State::Queued(Request::File(path.clone())),
            path,
            scroll: (0, 0),
            height: 1,
        }
    }

    fn cancel(&self) {
        if let State::Loading(cancelled) = &self.state {
            cancelled.request();
        }
    }

    pub fn select(&mut self, path: PathBuf) {
        self.cancel();
        self.state = State::Queued(Request::File(path.clone()));
        self.path = path;
        self.scroll = (0, 0);
    }

    pub fn key(&mut self, key: KeyCode) {
        match &mut self.state {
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
            State::Ready(Content::Raster { pdf, .. }) => {
                let Some(page) = pdf.as_mut() else { return };
                page.number = match key {
                    KeyCode::Left | KeyCode::PageUp if page.number > 1 => page.number - 1,
                    KeyCode::Right | KeyCode::PageDown if page.number < page.count => {
                        page.number + 1
                    }
                    _ => return,
                };
                self.state = State::Queued(Request::Pdf(pdf.take().unwrap()));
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
            State::Queued(_) | State::Loading(_) => {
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
                let footer = if let Some(page) = pdf {
                    format!(" Page {}/{} · ←→ Page · {mode} ", page.number, page.count)
                } else {
                    format!(" {mode} ")
                };
                frame.render_widget(block.title_bottom(footer), area);
            }
        }
    }
}

fn snapshot(path: &Path, cancelled: &Cancellation) -> Result<Vec<u8>, String> {
    cancelled.check()?;
    let not_regular = "The selected path is no longer a regular file";
    if !fs::symlink_metadata(path).map_err(message)?.is_file() {
        return Err(not_regular.into());
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(message)?;
    let metadata = file.metadata().map_err(message)?;
    if !metadata.is_file() {
        return Err(not_regular.into());
    }
    if metadata.len() > FILE_BYTES as u64 {
        return Err(FILE_TOO_LARGE.into());
    }
    read_snapshot(file, cancelled)
}

fn read_snapshot(reader: impl Read, cancelled: &Cancellation) -> Result<Vec<u8>, String> {
    let mut reader = reader.take(FILE_BYTES as u64 + 1);
    let mut bytes = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        cancelled.check()?;
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(bytes),
            Ok(n) if bytes.len() + n > FILE_BYTES => return Err(FILE_TOO_LARGE.into()),
            Ok(n) => bytes.extend_from_slice(&buffer[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(message(err)),
        }
    }
}

fn load(path: &Path, cancelled: &Cancellation) -> Result<Content, String> {
    let bytes = snapshot(path, cancelled)?;
    if bytes.starts_with(b"%PDF-")
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
    {
        let info = poppler("pdfinfo", &[], &bytes, PDF_INFO_BYTES, cancelled)?;
        let count = String::from_utf8_lossy(&info)
            .lines()
            .find_map(|line| {
                line.strip_prefix("Pages:")?
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|&count| count > 0)
            })
            .ok_or_else(|| "Could not read the PDF page count".to_owned())?;
        return pdf_page(
            PdfPage {
                bytes,
                number: 1,
                count,
            },
            cancelled,
        );
    }
    let image = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(message)?;
    if image.format().is_some() {
        cancelled.check()?;
        return Ok(Content::Raster {
            image: decode(image)?,
            pdf: None,
            graphics: None,
        });
    }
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

fn pdf_page(page: PdfPage, cancelled: &Cancellation) -> Result<Content, String> {
    let number = page.number.to_string();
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
        &page.bytes,
        PDF_PAGE_BYTES,
        cancelled,
    )?;
    cancelled.check()?;
    let image = decode(ImageReader::with_format(
        Cursor::new(bytes),
        image::ImageFormat::Png,
    ))?;
    Ok(Content::Raster {
        image,
        pdf: Some(page),
        graphics: None,
    })
}

fn poppler(
    tool: &str,
    args: &[&str],
    input: &[u8],
    output_limit: usize,
    cancelled: &Cancellation,
) -> Result<Vec<u8>, String> {
    let _running = cancelled.poppler.lock().map_err(message)?;
    cancelled.check()?;
    let mut child = Command::new(tool)
        .args(args)
        .arg("-")
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                "PDF previews require Poppler (brew install poppler)".into()
            } else {
                message(err)
            }
        })?;
    let output = collect_output(&mut child, input, output_limit, PDF_TIMEOUT, cancelled)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(error
        .lines()
        .next()
        .filter(|line| !line.is_empty())
        .unwrap_or("Could not render PDF")
        .chars()
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect())
}

fn collect_output(
    child: &mut Child,
    mut input: &[u8],
    output_limit: usize,
    timeout: Duration,
    cancelled: &Cancellation,
) -> Result<Output, String> {
    let started = Instant::now();
    let result = (|| {
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut pipes = [
            pipe_events(&stdin, libc::POLLOUT),
            pipe_events(&stdout, libc::POLLIN),
            pipe_events(&stderr, libc::POLLIN),
        ];
        for fd in pipes.iter().map(|pipe| pipe.fd).filter(|&fd| fd >= 0) {
            // SAFETY: Each fd is owned by a live pipe above.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags == -1 {
                return Err(message(io::Error::last_os_error()));
            }
            // SAFETY: The same live fd and its flags are valid for F_SETFL.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
                return Err(message(io::Error::last_os_error()));
            }
        }
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            cancelled.check()?;
            if started.elapsed() >= timeout {
                return Err("PDF preview timed out".into());
            }
            let status = child.try_wait().map_err(message)?;
            if let Some(status) = status
                && stdout.is_none()
                && stderr.is_none()
            {
                return Ok(Output {
                    status,
                    stdout: output,
                    stderr: errors,
                });
            }
            if input.is_empty() || status.is_some() {
                stdin = None;
                pipes[0].fd = -1;
            }
            // SAFETY: poll gets the live array; negative fds are ignored.
            if unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as _, PDF_TICK_MS) } == -1 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(message(err));
            }
            if pipes[0].revents != 0
                && let Some(pipe) = &mut stdin
            {
                match pipe.write(&input[..input.len().min(buffer.len())]) {
                    Ok(n) => input = &input[n..],
                    Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                        stdin = None;
                        pipes[0].fd = -1;
                    }
                    Err(err) if retry_io(&err) => {}
                    Err(err) => return Err(message(err)),
                }
            }
            if pipes[1].revents != 0 {
                drain_pipe(&mut stdout, &mut buffer, &mut output, output_limit)?;
                if stdout.is_none() {
                    pipes[1].fd = -1;
                }
            }
            if pipes[2].revents != 0 {
                drain_pipe(&mut stderr, &mut buffer, &mut errors, PDF_ERROR_BYTES)?;
                if stderr.is_none() {
                    pipes[2].fd = -1;
                }
            }
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn pipe_events(pipe: &Option<impl AsRawFd>, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
        events,
        revents: 0,
    }
}

fn drain_pipe(
    pipe: &mut Option<impl Read>,
    buffer: &mut [u8],
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), String> {
    if let Some(reader) = pipe {
        match reader.read(buffer) {
            Ok(0) => *pipe = None,
            Ok(n) if output.len() + n > limit => {
                return Err("PDF preview output exceeded its limit".into());
            }
            Ok(n) => output.extend_from_slice(&buffer[..n]),
            Err(err) if retry_io(&err) => {}
            Err(err) => return Err(message(err)),
        }
    }
    Ok(())
}

fn retry_io(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[derive(Default)]
struct Cancellation {
    requested: AtomicBool,
    poppler: Mutex<()>,
}

impl Cancellation {
    fn request(&self) {
        self.requested.store(true, Ordering::Relaxed);
    }

    fn check(&self) -> Result<(), String> {
        if self.requested.load(Ordering::Relaxed) {
            return Err("Preview cancelled".into());
        }
        Ok(())
    }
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
    use std::{
        os::unix::{fs::symlink, process::ExitStatusExt},
        sync::mpsc,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn snapshot_rejects_symlinks_and_bounds_reads() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("hdd-preview-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("text");
        let link = dir.join("link");
        fs::write(&path, b"preview").unwrap();
        symlink(&path, &link).unwrap();
        let cancelled = Cancellation::default();
        let bytes = snapshot(&path, &cancelled);
        let symlink_preview = snapshot(&link, &cancelled);
        let directory_preview = snapshot(&dir, &cancelled);
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(bytes.unwrap(), b"preview");
        assert!(symlink_preview.is_err());
        assert!(directory_preview.is_err());
        assert_eq!(
            read_snapshot(io::repeat(b'x'), &cancelled).unwrap_err(),
            FILE_TOO_LARGE
        );
    }

    #[test]
    fn pdf_page_turn_queues_the_same_bytes() {
        let mut preview = Preview::new(PathBuf::from("report.pdf"));
        preview.state = State::Ready(Content::Raster {
            image: DynamicImage::new_rgb8(1, 1),
            pdf: Some(PdfPage {
                bytes: b"snapshot".to_vec(),
                number: 1,
                count: 2,
            }),
            graphics: None,
        });
        preview.key(KeyCode::PageUp);
        assert!(matches!(preview.state, State::Ready(_)));
        preview.key(KeyCode::PageDown);
        let State::Queued(Request::Pdf(page)) = &preview.state else {
            panic!("expected a page job using the existing snapshot");
        };
        assert_eq!(
            (page.number, page.count, page.bytes.as_slice()),
            (2, 2, b"snapshot".as_slice())
        );
    }

    #[test]
    fn worker_waits_for_closed_job_and_discards_its_result() {
        let mut worker = Worker::default();
        let (release, wait) = mpsc::channel();
        let cancelled = Arc::new(Cancellation::default());
        worker.active = Some(Active {
            cancelled: cancelled.clone(),
            handle: thread::spawn(move || {
                let _ = wait.recv();
                Ok(Content::Text("obsolete".into()))
            }),
        });
        let mut first = Preview::new(PathBuf::new());
        first.state = State::Loading(cancelled.clone());
        drop(first);
        assert!(cancelled.check().is_err());

        let mut reopened = Preview::new(PathBuf::new());
        assert!(worker.poll(Some(&mut reopened)));
        assert!(matches!(reopened.state, State::Queued(_)));
        release.send(()).unwrap();
        let started = Instant::now();
        while worker.poll(Some(&mut reopened)) {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(reopened.state, State::Failed(_)));
    }

    fn test_child(command: &mut Command) -> Child {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[test]
    fn collect_output_streams_input_and_caps_both_outputs() {
        let input = vec![b'x'; 1024 * 1024];
        let timeout = Duration::from_secs(5);
        let cancelled = Cancellation::default();
        let mut child = test_child(&mut Command::new("/bin/cat"));
        let output = collect_output(&mut child, &input, input.len(), timeout, &cancelled).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, input);
        assert!(output.stderr.is_empty());

        for mut command in [Command::new("/bin/cat"), {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "exec /bin/cat >&2"]);
            command
        }] {
            let mut child = test_child(&mut command);
            let err = collect_output(&mut child, &input, 32, timeout, &cancelled).unwrap_err();
            assert!(err.contains("output exceeded"));
            assert!(child.try_wait().unwrap().is_some());
        }
    }

    fn assert_child_killed_and_reaped(child: &mut Child) {
        // SAFETY: The pid is from this test's child and WNOHANG cannot block.
        let waited = unsafe { libc::waitpid(child.id() as _, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(waited, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_eq!(
            child.try_wait().unwrap().unwrap().signal(),
            Some(libc::SIGKILL)
        );
    }

    #[test]
    fn collect_output_kills_and_reaps_on_timeout() {
        let mut child = test_child(Command::new("/bin/sleep").arg("30"));
        let err = collect_output(
            &mut child,
            b"",
            32,
            Duration::from_millis(20),
            &Cancellation::default(),
        )
        .unwrap_err();
        assert!(err.contains("timed out"));
        assert_child_killed_and_reaped(&mut child);
    }

    #[test]
    fn worker_shutdown_waits_for_child_cleanup() {
        let mut worker = Worker::default();
        let cancelled = Arc::new(Cancellation::default());
        let token = cancelled.clone();
        let (started, running) = mpsc::channel();
        let (reaped, finished) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _running = token.poppler.lock().unwrap();
            let mut child = test_child(Command::new("/bin/sleep").arg("30"));
            started.send(()).unwrap();
            let err = collect_output(&mut child, b"", 32, PDF_TIMEOUT, &token).unwrap_err();
            assert_child_killed_and_reaped(&mut child);
            assert!(err.contains("cancelled"));
            reaped.send(()).unwrap();
            Err(err)
        });
        worker.active = Some(Active { cancelled, handle });
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(worker);
        finished.try_recv().unwrap();
    }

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
