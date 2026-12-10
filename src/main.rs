mod actions;
mod app;
mod preview;
mod rings;
mod scan;

use std::{env, io};

use ratatui::{
    crossterm::{
        event::{
            self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, MouseButton,
            MouseEventKind,
        },
        execute,
    },
    layout::Position,
};
use ratatui_image::picker::{Picker, ProtocolType};

use app::{App, SCAN_TICK};
use scan::Scope;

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
            let busy = app.poll();
            terminal.draw(|frame| app.draw(frame))?;
            if busy && !event::poll(SCAN_TICK)? {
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

pub(crate) fn home() -> io::Result<Scope> {
    env::home_dir()
        .map(Scope::Folder)
        .ok_or_else(|| io::Error::other("Home folder not found"))
}
