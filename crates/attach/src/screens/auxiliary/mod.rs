mod config;
mod connections;
mod folders;
mod keys;

use super::{Event, Exit, Screen};
use crate::keys::Typed;
use crate::registry::Vm;
use crate::terminal::Terminal;
use connections::Connections;
use folders::{Folders, Namespace};
use isolated_vm_service::session::Size;
use keys::Input;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, TerminalOptions, Viewport};
use std::io::{self, Read, Stdout, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use vm_auxiliary::broker::voidport::Control;
use vm_auxiliary::proto::{ConnectionRequest, Decision, ManagerFrame, ScreenFrame};
use vm_auxiliary::SCREEN_PORT;
use vm_channel::frame::{self, ReadError};
use vm_channel::vsock;

const SETTLE: Duration = Duration::from_millis(400);

const CONNECT_WITHIN: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Connections,
    Folders,
}

pub struct Auxiliary {
    manager: vsock::Stream,
    updates: Receiver<Result<ManagerFrame, ReadError>>,
    woken: UnixStream,
    waiting: Vec<ConnectionRequest>,
    mounted: Vec<String>,
    tab: Tab,
    connections: Connections,
    folders: Folders,
    view: Option<ratatui::Terminal<CrosstermBackend<Stdout>>>,
    shown_at: Instant,
}

fn connect(vm: &Vm) -> io::Result<vsock::Stream> {
    let token = String::from_utf8(vm.session_token()?).map_err(io::Error::other)?;
    let started = Instant::now();
    let mut manager = loop {
        match vsock::Stream::connect(vm.vsock_cid, SCREEN_PORT) {
            Ok(manager) => break manager,
            Err(_) if started.elapsed() < CONNECT_WITHIN => {
                thread::sleep(Duration::from_millis(500));
            }
            Err(error) => {
                return Err(io::Error::other(format!(
                    "the auxiliary's manager did not answer: {error}"
                )))
            }
        }
    };
    frame::write_frame(&mut manager, &ScreenFrame::Hello { token })?;
    Ok(manager)
}

fn follow(
    mut manager: vsock::Stream,
    mut wake: UnixStream,
) -> Receiver<Result<ManagerFrame, ReadError>> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || loop {
        let update = frame::read_frame::<_, ManagerFrame>(&mut manager);
        let last = update.is_err();
        let taken = send.send(update).is_ok();
        let _ = wake.write_all(b"!");
        if last || !taken {
            return;
        }
    });
    receive
}

impl Auxiliary {
    pub fn new(vm: &Vm) -> io::Result<Self> {
        let manager = connect(vm)?;
        let (woken, wake) = UnixStream::pair()?;
        woken.set_nonblocking(true)?;
        let updates = follow(manager.try_clone()?, wake);
        let namespace = vm
            .file_server
            .as_ref()
            .map(|tool| Namespace {
                control: Control::file_server(tool),
                name: vm.voidport_namespace.clone(),
            })
            .ok_or_else(|| {
                "this auxiliary was launched before its registry entry named its file \
                 server tool. Relaunch it to change its folders."
                    .to_string()
            });
        Ok(Self {
            manager,
            updates,
            woken,
            waiting: Vec::new(),
            mounted: Vec::new(),
            tab: Tab::Connections,
            connections: Connections::new(vm.name.clone()),
            folders: Folders::new(namespace),
            view: None,
            shown_at: Instant::now(),
        })
    }

    fn open_view(&mut self, size: Size, terminal: &mut Terminal) -> io::Result<()> {
        terminal.write(b"\x1b[2J")?;
        let options = TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, size.cols, size.rows)),
        };
        self.view = Some(ratatui::Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            options,
        )?);
        self.draw()
    }

    fn draw(&mut self) -> io::Result<()> {
        let Some(view) = self.view.as_mut() else {
            return Ok(());
        };
        let (tab, waiting, mounted, connections, folders) = (
            self.tab,
            &self.waiting,
            &self.mounted,
            &self.connections,
            &self.folders,
        );
        view.draw(|frame| {
            let [bar, body] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(frame.area());
            draw_tabs(frame, bar, tab, waiting.len());
            match tab {
                Tab::Connections => connections.draw(frame, body, waiting),
                Tab::Folders => folders.draw(frame, body, mounted),
            }
        })?;
        Ok(())
    }

    fn take_updates(&mut self) -> io::Result<Option<Exit>> {
        let mut drained = [0u8; 64];
        while matches!(self.woken.read(&mut drained), Ok(read) if read > 0) {}
        loop {
            match self.updates.try_recv() {
                Ok(Ok(ManagerFrame::Waiting(waiting))) => {
                    if self.waiting.first().map(|r| r.id) != waiting.first().map(|r| r.id) {
                        self.shown_at = Instant::now();
                    }
                    self.waiting = waiting;
                }
                Ok(Ok(ManagerFrame::Mounted(mounted))) => self.mounted = mounted,
                Ok(Err(error)) => return Exit::after_failed_read(error).map(Some),
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Ok(Some(Exit::Ended)),
            }
        }
    }

    fn answer(&mut self, approve: bool) -> io::Result<()> {
        let Some(request) = self.waiting.first() else {
            return Ok(());
        };
        if self.shown_at.elapsed() < SETTLE {
            return Ok(());
        }
        let decision = Decision {
            id: request.id,
            approve,
        };
        frame::write_frame(&mut self.manager, &ScreenFrame::Decide(decision))?;
        if approve {
            let request = request.clone();
            self.connections.approved(&request);
        }
        Ok(())
    }

    fn forget(&mut self, input: Input) -> io::Result<()> {
        match self.connections.typed(input) {
            Some(key) => frame::write_frame(&mut self.manager, &ScreenFrame::Forget { key }),
            None => Ok(()),
        }
    }
}

fn draw_tabs(frame: &mut Frame, area: Rect, tab: Tab, waiting: usize) {
    let connections = match waiting {
        0 => " Connections ".to_owned(),
        n => format!(" Connections ({n}) "),
    };
    let style = |shown: bool| {
        if shown {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(connections, style(tab == Tab::Connections)),
            Span::raw(" "),
            Span::styled(" Folders ", style(tab == Tab::Folders)),
        ])),
        area,
    );
}

impl Screen for Auxiliary {
    fn start(&mut self, terminal: &mut Terminal) -> io::Result<Vec<Event>> {
        self.show(terminal)?;
        Ok(Vec::new())
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.woken.as_fd()]
    }

    fn ready(
        &mut self,
        _source: usize,
        _shown: bool,
        _terminal: &mut Terminal,
    ) -> io::Result<Vec<Event>> {
        if let Some(exit) = self.take_updates()? {
            return Ok(vec![Event::Exit(exit)]);
        }
        self.draw()?;
        Ok(Vec::new())
    }

    fn typed(&mut self, typed: Typed, terminal: &mut Terminal) -> io::Result<Vec<Event>> {
        let input = Input::from(&typed);
        if input == Input::Repaint {
            self.open_view(terminal.size(), terminal)?;
            return Ok(Vec::new());
        }
        match (self.tab, input) {
            (Tab::Folders, _) if self.folders.is_editing() => self.folders.typed(input),
            (Tab::Connections, Input::Tab | Input::BackTab) => self.tab = Tab::Folders,
            (Tab::Folders, Input::Tab | Input::BackTab) => {
                self.tab = Tab::Connections;
                self.shown_at = Instant::now();
            }
            (Tab::Connections, Input::Char('a')) => self.answer(true)?,
            (Tab::Connections, Input::Char('d')) => self.answer(false)?,
            (Tab::Connections, _) if self.waiting.is_empty() => self.forget(input)?,
            (Tab::Folders, _) => self.folders.typed(input),
            _ => {}
        }
        self.draw()?;
        Ok(Vec::new())
    }

    fn show(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        self.shown_at = Instant::now();
        terminal.write(b"\x1b[?1049h")?;
        self.open_view(terminal.size(), terminal)
    }

    fn hide(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        self.view = None;
        terminal.write(b"\x1b[0m\x1b[?25h\x1b[?1049l")
    }

    fn resize(&mut self, size: Size, shown: bool, terminal: &mut Terminal) -> io::Result<()> {
        if shown {
            self.open_view(size, terminal)?;
        }
        Ok(())
    }

    fn finish(&mut self, shown: bool, terminal: &mut Terminal) -> io::Result<()> {
        if shown {
            self.hide(terminal)?;
        }
        Ok(())
    }
}
