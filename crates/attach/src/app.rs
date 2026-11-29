use crate::chain::{Action, Chain};
use crate::keys::{Key, Keyboard, Typed};
use crate::screens::{Detach, Event, Exit, Screen};
use crate::terminal::Terminal;
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::signal::Signal;
use nix::sys::signalfd::SignalFd;
use std::io;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

const ESCAPE_WAIT: Duration = Duration::from_millis(30);

const SWITCH_WAIT: Duration = Duration::from_millis(100);

struct ReadySource {
    screen: usize,
    source: usize,
}

struct Readiness {
    keyboard: bool,
    signal: bool,
    sources: Vec<ReadySource>,
}

pub struct App {
    terminal: Terminal,
    screens: Vec<Box<dyn Screen>>,
    shown: usize,
    before: usize,
    switching: Option<(usize, Instant)>,
    keyboard: Keyboard,
    chain: Chain,
}

impl App {
    pub fn new(terminal: Terminal, screens: Vec<Box<dyn Screen>>) -> Self {
        Self {
            terminal,
            screens,
            shown: 0,
            before: 0,
            switching: None,
            keyboard: Keyboard::new(),
            chain: Chain::default(),
        }
    }

    pub fn run(&mut self, signals: &mut SignalFd) -> io::Result<Exit> {
        let exit = self.serve(signals);
        for (index, screen) in self.screens.iter_mut().enumerate() {
            screen.finish(index == self.shown, &mut self.terminal)?;
        }
        exit
    }

    fn serve(&mut self, signals: &mut SignalFd) -> io::Result<Exit> {
        for index in 0..self.screens.len() {
            let events = self.screens[index].start(&mut self.terminal)?;
            if let Some(exit) = self.handle(index, events)? {
                return Ok(exit);
            }
        }
        let stdin = io::stdin();
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let input_screen = self.shown;
            let Readiness {
                keyboard: keyboard_ready,
                signal: signal_ready,
                sources,
            } = self.wait(&stdin, signals)?;

            if !keyboard_ready && !signal_ready && sources.is_empty() {
                if let Some(typed) = self.keyboard.flush() {
                    if let Some(exit) = self.key(typed)? {
                        return Ok(exit);
                    }
                }
            }
            if signal_ready {
                if let Some(info) = signals.read_signal()? {
                    let signal = Signal::try_from(info.ssi_signo as i32)?;
                    if signal != Signal::SIGWINCH {
                        return Ok(Exit::Detached(Detach::Signal(signal)));
                    }
                    let size = self.terminal.size();
                    for (index, screen) in self.screens.iter_mut().enumerate() {
                        screen.resize(size, index == self.shown, &mut self.terminal)?;
                    }
                }
            }
            for ReadySource { screen, source } in sources {
                let shown = screen == self.shown;
                let events = self.screens[screen].ready(source, shown, &mut self.terminal)?;
                if let Some(exit) = self.handle(screen, events)? {
                    return Ok(exit);
                }
            }
            if keyboard_ready {
                let read = match nix::unistd::read(stdin.as_fd(), &mut buffer) {
                    Ok(0) => return Ok(Exit::Detached(Detach::InputClosed)),
                    Ok(read) => read,
                    Err(Errno::EINTR | Errno::EAGAIN) => continue,
                    Err(error) => return Err(error.into()),
                };
                if input_screen == self.shown {
                    if let Some(exit) = self.input(&buffer[..read])? {
                        return Ok(exit);
                    }
                }
            }
            self.finish_switch()?;
        }
    }

    fn wait(&self, stdin: &io::Stdin, signals: &SignalFd) -> io::Result<Readiness> {
        let mut timeout: Option<Duration> = None;
        if self.keyboard.waiting() {
            timeout = Some(ESCAPE_WAIT);
        }
        if let Some((_, deadline)) = self.switching {
            let left = deadline.saturating_duration_since(Instant::now());
            timeout = Some(timeout.map_or(left, |timeout| timeout.min(left)));
        }
        let positions: Vec<ReadySource> = self
            .screens
            .iter()
            .enumerate()
            .flat_map(|(screen, s)| {
                (0..s.sources().len()).map(move |source| ReadySource { screen, source })
            })
            .collect();
        let sources: Vec<_> = self
            .screens
            .iter()
            .flat_map(|screen| screen.sources())
            .collect();
        let mut fds = vec![
            PollFd::new(stdin.as_fd(), PollFlags::POLLIN),
            PollFd::new(signals.as_fd(), PollFlags::POLLIN),
        ];
        fds.extend(sources.iter().map(|fd| PollFd::new(*fd, PollFlags::POLLIN)));
        let timeout = match timeout {
            Some(timeout) => PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX),
            None => PollTimeout::NONE,
        };
        match poll(&mut fds, timeout) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
        let ready = |fd: &PollFd| !fd.revents().unwrap_or(PollFlags::empty()).is_empty();
        let ready_sources = fds[2..]
            .iter()
            .zip(positions)
            .filter(|(fd, _)| ready(fd))
            .map(|(_, position)| position)
            .collect();
        Ok(Readiness {
            keyboard: ready(&fds[0]),
            signal: ready(&fds[1]),
            sources: ready_sources,
        })
    }

    fn input(&mut self, bytes: &[u8]) -> io::Result<Option<Exit>> {
        let target = self.shown;
        for typed in self.keyboard.feed(bytes) {
            if let Some(exit) = self.key(typed)? {
                return Ok(Some(exit));
            }
            if self.shown != target {
                break;
            }
        }
        Ok(None)
    }

    fn key(&mut self, typed: Typed) -> io::Result<Option<Exit>> {
        if typed.key == Key::CtrlBackslash {
            return Ok(Some(Exit::Detached(Detach::Key)));
        }
        let count = self.screens.len();
        match self.chain.key(typed.key, Instant::now()) {
            Action::Forward | Action::Literal => {
                let events = self.screens[self.shown].typed(typed, &mut self.terminal)?;
                return self.handle(self.shown, events);
            }
            Action::Swallow => {}
            Action::Previous => self.switch_to((self.shown + count - 1) % count)?,
            Action::Next => self.switch_to((self.shown + 1) % count)?,
        }
        Ok(None)
    }

    fn handle(&mut self, from: usize, events: Vec<Event>) -> io::Result<Option<Exit>> {
        for event in events {
            match event {
                Event::Exit(exit) => return Ok(Some(exit)),
                Event::TakeOver if from != self.shown => {
                    self.before = self.shown;
                    self.switch_to(from)?;
                }
                Event::TakeOver => {}
                Event::Release if from == self.shown && self.before != from => {
                    self.switch_to(self.before)?;
                }
                Event::Release => {}
                Event::Notice(notice) => {
                    for (index, screen) in self.screens.iter_mut().enumerate() {
                        if index != from {
                            screen.notice(notice, index == self.shown, &mut self.terminal)?;
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    fn switch_to(&mut self, target: usize) -> io::Result<()> {
        if target == self.shown {
            self.switching = None;
            return Ok(());
        }
        self.switching = Some((target, Instant::now() + SWITCH_WAIT));
        self.finish_switch()
    }

    fn finish_switch(&mut self) -> io::Result<()> {
        let Some((target, deadline)) = self.switching else {
            return Ok(());
        };
        if !self.screens[self.shown].can_hide() && Instant::now() < deadline {
            return Ok(());
        }
        self.switching = None;
        self.keyboard = Keyboard::new();
        self.screens[self.shown].hide(&mut self.terminal)?;
        self.shown = target;
        self.screens[target].show(&mut self.terminal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isolated_vm_service::session::Size;
    use std::{cell::RefCell, os::fd::BorrowedFd, rc::Rc};

    struct RecordingScreen {
        input: Rc<RefCell<Vec<u8>>>,
        release_on_enter: bool,
    }

    impl Screen for RecordingScreen {
        fn sources(&self) -> Vec<BorrowedFd<'_>> {
            Vec::new()
        }
        fn ready(&mut self, _: usize, _: bool, _: &mut Terminal) -> io::Result<Vec<Event>> {
            Ok(Vec::new())
        }
        fn typed(&mut self, typed: Typed, _: &mut Terminal) -> io::Result<Vec<Event>> {
            self.input.borrow_mut().extend_from_slice(&typed.bytes);
            Ok(if self.release_on_enter && typed.bytes == b"\r" {
                vec![Event::Release]
            } else {
                Vec::new()
            })
        }
        fn show(&mut self, _: &mut Terminal) -> io::Result<()> {
            Ok(())
        }
        fn hide(&mut self, _: &mut Terminal) -> io::Result<()> {
            Ok(())
        }
        fn resize(&mut self, _: Size, _: bool, _: &mut Terminal) -> io::Result<()> {
            Ok(())
        }
        fn finish(&mut self, _: bool, _: &mut Terminal) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn dismissing_a_dialog_does_not_forward_the_rest_of_its_input_batch() {
        let (terminal, _pty) = Terminal::test_pair();
        let dialog = Rc::new(RefCell::new(Vec::new()));
        let agent = Rc::new(RefCell::new(Vec::new()));
        let mut app = App::new(
            terminal,
            vec![
                Box::new(RecordingScreen {
                    input: Rc::clone(&dialog),
                    release_on_enter: true,
                }),
                Box::new(RecordingScreen {
                    input: Rc::clone(&agent),
                    release_on_enter: false,
                }),
            ],
        );
        app.before = 1;
        app.input(b"\rsynthetic-sensitive-input").unwrap();
        assert_eq!(&*dialog.borrow(), b"\r");
        assert!(agent.borrow().is_empty());
        assert_eq!(app.shown, 1);
    }
}
