use super::{Event, Exit, Notice, Screen};
use crate::keys::Typed;
use crate::session::Session;
use crate::terminal::Terminal;
use isolated_vm_service::session::modes;
use isolated_vm_service::session::{Size, ToHost};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};

const HELD_LIMIT: usize = 8 << 20;

struct Away {
    modes: Vec<u8>,
    held: Vec<u8>,
    overflowed: bool,
}

pub struct SessionScreen {
    session: Session,
    size: Size,
    away: Option<Away>,
    waiting: usize,
    title_marked: bool,
    title_owed: bool,
}

impl SessionScreen {
    pub fn new(session: Session, size: Size) -> Self {
        Self {
            session,
            size,
            away: None,
            waiting: 0,
            title_marked: false,
            title_owed: false,
        }
    }

    fn write_title(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        let Some(title) = self.session.modes.title() else {
            return Ok(());
        };
        let mut window_title = Vec::new();
        if self.waiting > 0 {
            let noun = if self.waiting == 1 {
                "request"
            } else {
                "requests"
            };
            window_title
                .extend_from_slice(format!("{} {noun} waiting \u{b7} ", self.waiting).as_bytes());
        }
        window_title.extend_from_slice(title);
        self.title_marked = self.waiting > 0;
        self.title_owed = false;
        terminal.write(&modes::title_sequence(&window_title))
    }

    fn write_owed_title(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        if self.title_owed && self.session.modes.between_sequences() {
            self.write_title(terminal)?;
        }
        Ok(())
    }

    fn output(&mut self, output: Vec<u8>, shown: bool, terminal: &mut Terminal) -> io::Result<()> {
        self.session.modes.observe(&output);
        let retitled = self.session.modes.title_changed();
        if !shown {
            if let Some(away) = self.away.as_mut() {
                if away.held.len() + output.len() > HELD_LIMIT {
                    away.held = Vec::new();
                    away.overflowed = true;
                } else if !away.overflowed {
                    away.held.extend_from_slice(&output);
                }
            }
            return Ok(());
        }
        terminal.write(&output)?;
        if retitled {
            self.title_marked = false;
            self.title_owed |= self.waiting > 0;
        }
        self.write_owed_title(terminal)
    }
}

impl Screen for SessionScreen {
    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.session.as_fd()]
    }

    fn ready(
        &mut self,
        _source: usize,
        shown: bool,
        terminal: &mut Terminal,
    ) -> io::Result<Vec<Event>> {
        Ok(match self.session.receive() {
            Ok(ToHost::Output(output)) => {
                self.output(output.into_vec(), shown, terminal)?;
                Vec::new()
            }
            Ok(ToHost::Clipboard { id, argv }) => {
                self.session.answer_clipboard(id, argv);
                Vec::new()
            }
            Ok(ToHost::Refused(reason)) => vec![Event::Exit(Exit::Refused(reason))],
            Err(error) => vec![Event::Exit(Exit::after_failed_read(error)?)],
        })
    }

    fn typed(&mut self, typed: Typed, _terminal: &mut Terminal) -> io::Result<Vec<Event>> {
        self.session.input(typed.bytes)?;
        Ok(Vec::new())
    }

    fn can_hide(&self) -> bool {
        self.session.modes.between_sequences()
    }

    fn show(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        if let Some(away) = self.away.take() {
            if away.overflowed {
                terminal.write(&self.session.modes.on())?;
            } else {
                terminal.write(&away.modes)?;
                terminal.write(&away.held)?;
            }
        }
        self.write_title(terminal)?;
        self.session.redraw(self.size)
    }

    fn hide(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        self.away = Some(Away {
            modes: self.session.modes.on(),
            held: Vec::new(),
            overflowed: false,
        });
        terminal.write(&self.session.modes.off())
    }

    fn resize(&mut self, size: Size, _shown: bool, _terminal: &mut Terminal) -> io::Result<()> {
        self.size = size;
        self.session.resize(size)
    }

    fn notice(&mut self, notice: Notice, shown: bool, terminal: &mut Terminal) -> io::Result<()> {
        let Notice::Waiting(waiting) = notice;
        self.title_owed |= waiting != self.waiting;
        self.waiting = waiting;
        if shown {
            self.write_owed_title(terminal)?;
        }
        Ok(())
    }

    fn finish(&mut self, shown: bool, terminal: &mut Terminal) -> io::Result<()> {
        if self.title_marked {
            self.waiting = 0;
            self.write_title(terminal)?;
        }
        if shown {
            terminal.write(&self.session.modes.off())?;
        }
        Ok(())
    }
}
