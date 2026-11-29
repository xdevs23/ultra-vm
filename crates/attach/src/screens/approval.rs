use super::{Event, Notice, Screen};
use crate::keys::{Key, Typed};
use crate::terminal::Terminal;
use hostdo::approval::{Decision, Inbox, Pending, Prompt};
use isolated_vm_service::session::Size;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::{Frame, TerminalOptions, Viewport};
use std::collections::HashSet;
use std::io::{self, Stdout};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::time::{Duration, Instant};
use vm_dialog::{answer_keys, draw_idle, footer, key, prose, Dialog};

const SETTLE: Duration = Duration::from_millis(400);

pub struct Approval {
    inbox: Inbox,
    watch: Inotify,
    announced: HashSet<String>,
    view: Option<ratatui::Terminal<CrosstermBackend<Stdout>>>,
    shown_at: Option<Instant>,
    took_over: bool,
    current: Option<Pending>,
    line: String,
    denying: bool,
    session: String,
}

impl Approval {
    pub fn new(vm_dir: &Path, session: String) -> io::Result<Self> {
        let inbox = Inbox::open(vm_dir)?;
        let watch = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        watch.add_watch(
            inbox.dir(),
            AddWatchFlags::IN_CREATE
                | AddWatchFlags::IN_MOVED_TO
                | AddWatchFlags::IN_DELETE
                | AddWatchFlags::IN_MOVED_FROM
                | AddWatchFlags::IN_CLOSE_WRITE,
        )?;
        Ok(Self {
            inbox,
            watch,
            announced: HashSet::new(),
            view: None,
            shown_at: None,
            took_over: false,
            current: None,
            line: String::new(),
            denying: false,
            session,
        })
    }

    fn refresh(&mut self, shown: bool) -> io::Result<Vec<Event>> {
        let pending = self.inbox.pending();
        let mut events = vec![Event::Notice(Notice::Waiting(pending.len()))];
        let mut unseen = false;
        for request in &pending {
            unseen |= self.announced.insert(request.id.clone());
        }
        if shown {
            self.draw(&pending)?;
        }
        if !shown && unseen {
            self.took_over = true;
            events.push(Event::TakeOver);
        } else if shown && self.current.is_none() && self.took_over {
            events.push(Event::Release);
        }
        Ok(events)
    }

    fn open_view(&mut self, size: Size, terminal: &mut Terminal) -> io::Result<()> {
        terminal.write(b"\x1b[2J")?;
        let options = TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, size.cols, size.rows)),
        };
        let backend = CrosstermBackend::new(io::stdout());
        self.view = Some(ratatui::Terminal::with_options(backend, options)?);
        let pending = self.inbox.pending();
        self.draw(&pending)
    }

    fn draw(&mut self, pending: &[Pending]) -> io::Result<()> {
        let editing = self.denying
            || self
                .current
                .as_ref()
                .is_some_and(|r| r.prompt.as_ref().is_some_and(Prompt::needs_answer));
        if !editing {
            let next = pending.first();
            if self.current.as_ref().map(|r| &r.id) != next.map(|r| &r.id) {
                self.current = next.cloned();
                self.line.clear();
                self.shown_at = Some(Instant::now());
            }
        }
        let ended = self
            .current
            .as_ref()
            .is_some_and(|r| !pending.iter().any(|p| p.id == r.id));
        if let Some(view) = self.view.as_mut() {
            view.draw(|frame| {
                if let Some(request) = self.current.as_ref().filter(|r| r.prompt.is_some()) {
                    draw_prompt(frame, request, &self.line, ended);
                } else {
                    let reason = self.denying.then_some(Reason {
                        text: &self.line,
                        ended,
                    });
                    draw(
                        frame,
                        self.current.as_ref(),
                        pending.len(),
                        reason,
                        &self.session,
                    );
                }
            })?;
        }
        Ok(())
    }

    fn take_key(&mut self, typed: Typed) -> io::Result<Vec<Event>> {
        if self.shown_at.is_none_or(|at| at.elapsed() < SETTLE) {
            return Ok(Vec::new());
        }
        let Some(request) = self.current.as_ref() else {
            return self.refresh(true);
        };
        let id = request.id.clone();
        if let Some(prompt) = &request.prompt {
            if !prompt.needs_answer() {
                return Ok(Vec::new());
            }
            match edit(&mut self.line, &typed) {
                Edit::Submit => self.inbox.answer(&id, Some(&self.line))?,
                Edit::Cancel => self.inbox.answer(&id, None)?,
                Edit::Typed => return self.refresh(true),
            };
        } else if self.denying {
            match edit(&mut self.line, &typed) {
                Edit::Submit => {
                    let reason = Some(self.line.trim())
                        .filter(|reason| !reason.is_empty())
                        .map(str::to_owned);
                    self.inbox.decide(&id, &Decision::Denied { reason })?
                }
                Edit::Cancel => {
                    self.denying = false;
                    self.line.clear();
                    return self.refresh(true);
                }
                Edit::Typed => return self.refresh(true),
            };
        } else {
            match typed.key {
                Key::Char('a') => self.inbox.decide(&id, &Decision::Approved)?,
                Key::Char('d') => {
                    self.denying = true;
                    return self.refresh(true);
                }
                _ => return Ok(Vec::new()),
            };
        }
        self.line.clear();
        self.denying = false;
        self.current = None;
        self.took_over = true;
        self.refresh(true)
    }
}

impl Screen for Approval {
    fn start(&mut self, _terminal: &mut Terminal) -> io::Result<Vec<Event>> {
        self.refresh(false)
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.watch.as_fd()]
    }

    fn ready(
        &mut self,
        _source: usize,
        shown: bool,
        _terminal: &mut Terminal,
    ) -> io::Result<Vec<Event>> {
        while matches!(self.watch.read_events(), Ok(events) if !events.is_empty()) {}
        self.refresh(shown)
    }

    fn typed(&mut self, typed: Typed, _terminal: &mut Terminal) -> io::Result<Vec<Event>> {
        self.take_key(typed)
    }

    fn show(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        self.shown_at = Some(Instant::now());
        terminal.write(b"\x1b[?1049h")?;
        self.open_view(terminal.size(), terminal)
    }

    fn hide(&mut self, terminal: &mut Terminal) -> io::Result<()> {
        self.shown_at = None;
        self.took_over = false;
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

enum Edit {
    Submit,
    Cancel,
    Typed,
}

fn edit(line: &mut String, typed: &Typed) -> Edit {
    match typed.bytes.as_slice() {
        b"\r" | b"\n" => Edit::Submit,
        b"\x1b" | b"\x03" => Edit::Cancel,
        b"\x7f" | b"\x08" => {
            line.pop();
            Edit::Typed
        }
        _ => {
            if let Key::Char(c) = typed.key {
                if !c.is_control() {
                    line.push(c);
                }
            }
            Edit::Typed
        }
    }
}

pub struct Reason<'a> {
    text: &'a str,
    ended: bool,
}

fn switch_key() -> Span<'static> {
    key("Ctrl+Z \u{2192}", Style::default().fg(Color::DarkGray))
}

fn title(waiting: usize) -> String {
    if waiting > 1 {
        format!(" run this on the host? ({waiting} waiting) ")
    } else {
        " run this on the host? ".to_owned()
    }
}

pub fn draw(
    frame: &mut Frame,
    request: Option<&Pending>,
    waiting: usize,
    reason: Option<Reason>,
    session: &str,
) {
    let Some(request) = request else {
        draw_empty(frame, session);
        return;
    };
    let dim = Style::default().fg(Color::DarkGray);
    let (input, keys) = match reason {
        None => {
            let mut keys = answer_keys();
            keys.extend([
                switch_key(),
                Span::raw(format!(" answer later, back to {session}")),
            ]);
            (None, keys)
        }
        Some(Reason { ended: true, .. }) => (
            Some((
                " request ended ",
                "This request no longer accepts an answer.",
            )),
            vec![key("Enter or Esc", dim), Span::raw(" close")],
        ),
        Some(Reason { text, ended: false }) => (
            Some((" deny reason (optional) ", text)),
            vec![
                key("Enter", Style::default().add_modifier(Modifier::REVERSED)),
                Span::raw(" deny    "),
                key("Esc", dim),
                Span::raw(" back to the request"),
            ],
        ),
    };
    let dialog = Dialog {
        title: title(waiting),
        warning: request
            .detached
            .then_some("keeps running after this VM stops"),
        facts: vec![
            ("project", &request.project),
            ("vm", &request.vm_id),
            ("in", &request.cwd),
        ],
        prose: vec![
            (" description ", &request.description),
            (" reason ", &request.reason),
        ],
        subject: (" command ", &request.command),
        input,
        keys,
    };
    vm_dialog::draw(frame, frame.area(), &dialog);
}

fn draw_prompt(frame: &mut Frame, request: &Pending, answer: &str, ended: bool) {
    let [context, prompt, input, foot] = Layout::vertical([
        Constraint::Length(5),
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(3),
    ])
    .areas(frame.area());
    frame.render_widget(
        prose(" host command needs an answer ", &request.command),
        context,
    );
    frame.render_widget(
        prose(
            " SSH prompt ",
            request
                .prompt
                .as_ref()
                .map(Prompt::text)
                .unwrap_or_default(),
        ),
        prompt,
    );
    let needs_answer = request.prompt.as_ref().is_some_and(Prompt::needs_answer);
    if ended {
        frame.render_widget(
            prose(
                " request ended ",
                "This request no longer accepts an answer. Press Enter or Esc to close.",
            ),
            input,
        );
    } else if needs_answer {
        frame.render_widget(
            prose(" answer (hidden) ", &"*".repeat(answer.chars().count())),
            input,
        );
    }
    footer(
        frame,
        foot,
        vec![
            Span::raw(if ended {
                "Enter or Esc: close    "
            } else if needs_answer {
                "Enter: send answer    Esc: cancel    "
            } else {
                "No typed answer needed    "
            }),
            switch_key(),
        ],
    );
}

fn draw_empty(frame: &mut Frame, session: &str) {
    draw_idle(
        frame,
        frame.area(),
        &title(0),
        "No requests waiting",
        vec![switch_key(), Span::raw(format!(" back to {session}"))],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    const SESSION: &str = "isolated-vm";

    fn request(description: &str, reason: &str) -> Pending {
        Pending {
            id: "request".into(),
            vm_id: "7c3e91a2".into(),
            project: "/srv/projects/invoice-sync".into(),
            cwd: "/srv/projects/invoice-sync".into(),
            description: description.into(),
            reason: reason.into(),
            command: "git push origin main".into(),
            detached: false,
            prompt: None,
        }
    }

    fn screen(request: Option<&Pending>, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(TestBackend::new(width, height)).expect("a terminal");
        terminal
            .draw(|frame| draw(frame, request, 1, None, SESSION))
            .expect("draw the dialog");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    struct Fixture {
        path: std::path::PathBuf,
        screen: Approval,
        request: Option<hostdo::approval::PromptRequest>,
    }

    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("hostdo-ui-{}", hostdo::approval::request_id(0)));
            let screen = Approval::new(&path, SESSION.into()).unwrap();
            Self {
                path,
                screen,
                request: None,
            }
        }
        fn publish(&mut self, prompt: Prompt) {
            let mut pending = request("Test", "Test");
            pending.prompt = Some(prompt);
            let context = self.path.join("context");
            std::fs::write(&context, "test").unwrap();
            self.request = Some(
                self.screen
                    .inbox
                    .publish_prompt(&pending, &context)
                    .unwrap(),
            );
            self.screen.took_over = true;
            self.screen.refresh(true).unwrap();
            self.screen.shown_at = Some(Instant::now() - SETTLE);
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.request.take();
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn a_withdrawn_password_prompt_keeps_input_until_explicit_dismissal() {
        for answered_elsewhere in [false, true] {
            let mut fixture = Fixture::new();
            fixture.publish(Prompt::Input("Password:".into()));
            let screen = &mut fixture.screen;
            screen
                .take_key(Typed {
                    key: Key::Char('x'),
                    bytes: b"x".to_vec(),
                })
                .unwrap();
            if answered_elsewhere {
                screen.inbox.answer("request", Some("synthetic")).unwrap();
            } else {
                screen.inbox.withdraw("request");
            }
            let events = screen.refresh(true).unwrap();
            assert!(!events.iter().any(|event| matches!(event, Event::Release)));
            assert_eq!(screen.current.as_ref().unwrap().id, "request");
            screen
                .take_key(Typed {
                    key: Key::Char('y'),
                    bytes: b"y".to_vec(),
                })
                .unwrap();
            assert_eq!(screen.line, "xy");
            let events = screen
                .take_key(Typed {
                    key: Key::Other,
                    bytes: b"\r".to_vec(),
                })
                .unwrap();
            assert!(events.iter().any(|event| matches!(event, Event::Release)));
            assert!(screen.line.is_empty());
            if !answered_elsewhere {
                assert!(screen.inbox.response("request").is_none());
            }
        }
    }

    fn press(screen: &mut Approval, bytes: &[u8]) -> Vec<Event> {
        let key = match bytes {
            [byte] if byte.is_ascii_graphic() || *byte == b' ' => Key::Char(char::from(*byte)),
            _ => Key::Other,
        };
        screen
            .take_key(Typed {
                key,
                bytes: bytes.to_vec(),
            })
            .unwrap()
    }

    impl Fixture {
        fn publish_command(&mut self) {
            self.screen
                .inbox
                .publish(&request("Push", "Asked"))
                .unwrap();
            self.screen.took_over = true;
            self.screen.refresh(true).unwrap();
            self.screen.shown_at = Some(Instant::now() - SETTLE);
        }
    }

    #[test]
    fn a_deny_carries_the_typed_reason() {
        let mut fixture = Fixture::new();
        fixture.publish_command();
        let screen = &mut fixture.screen;
        for byte in b"dnot yet " {
            press(screen, &[*byte]);
        }
        assert!(screen.inbox.decision("request").is_none());
        let events = press(screen, b"\r");
        assert_eq!(
            screen.inbox.decision("request"),
            Some(Decision::Denied {
                reason: Some("not yet".into())
            })
        );
        assert!(events.iter().any(|event| matches!(event, Event::Release)));
    }

    #[test]
    fn an_empty_reason_denies_without_one() {
        let mut fixture = Fixture::new();
        fixture.publish_command();
        press(&mut fixture.screen, b"d");
        press(&mut fixture.screen, b"\r");
        assert_eq!(
            fixture.screen.inbox.decision("request"),
            Some(Decision::Denied { reason: None })
        );
    }

    #[test]
    fn escape_returns_to_the_request_undecided() {
        let mut fixture = Fixture::new();
        fixture.publish_command();
        let screen = &mut fixture.screen;
        press(screen, b"d");
        press(screen, b"a");
        press(screen, b"\x1b");
        assert!(screen.inbox.decision("request").is_none());
        assert!(!screen.denying);
        assert!(screen.line.is_empty());
        assert_eq!(screen.current.as_ref().unwrap().id, "request");
    }

    #[test]
    fn the_reason_field_replaces_the_answer_keys() {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(90, 24)).unwrap();
        let pending = request("Push", "Asked");
        terminal
            .draw(|frame| {
                let reason = Reason {
                    text: "not yet",
                    ended: false,
                };
                draw(frame, Some(&pending), 1, Some(reason), SESSION)
            })
            .unwrap();
        let shown: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(shown.contains("git push origin main"));
        assert!(shown.contains("deny reason (optional)"));
        assert!(shown.contains("not yet"));
        assert!(shown.contains("Esc  back to the request"));
        assert!(!shown.contains("a  approve"));
    }

    #[test]
    fn a_notification_disappears_when_ssh_finishes_it() {
        let mut fixture = Fixture::new();
        fixture.publish(Prompt::Notification("Touch the security key".into()));
        let screen = &mut fixture.screen;
        screen.inbox.withdraw("request");
        assert!(screen
            .refresh(true)
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::Release)));
        assert!(screen.current.is_none());
    }

    #[test]
    fn ssh_prompt_shows_the_command_and_masks_the_answer() {
        let mut request = request("Copy", "Asked");
        request.prompt = Some(Prompt::Input(
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?".into(),
        ));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| draw_prompt(frame, &request, "private-answer", false))
            .unwrap();
        let shown = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(shown.contains("git push origin main"));
        assert!(shown.contains("continue connecting"));
        assert!(shown.contains("**************"));
        assert!(!shown.contains("private-answer"));
        assert!(shown.contains("Enter: send answer"));
        assert!(shown.contains("Esc: cancel"));
    }

    #[test]
    fn the_description_and_the_reason_are_shown_above_the_command() {
        let shown = screen(
            Some(&request(
                "Push the reviewed fix to the shared repository",
                "The user asked for the branch to be published",
            )),
            70,
            20,
        );
        let at = |text: &str| {
            shown
                .find(text)
                .unwrap_or_else(|| panic!("{text} is not shown"))
        };
        assert!(at("Push the reviewed fix") < at("The user asked"));
        assert!(at("The user asked") < at("git push origin main"));
    }

    #[test]
    fn a_long_description_never_pushes_the_command_off_the_screen() {
        let long = "word ".repeat(400);
        let shown = screen(Some(&request(&long, &long)), 70, 20);
        assert!(shown.contains("git push origin main"));
        assert!(shown.contains("answer later"));
    }

    #[test]
    fn the_footer_names_the_answers_and_the_way_back() {
        let shown = screen(Some(&request("Push", "Asked")), 90, 20);
        assert!(shown.contains("d  deny"));
        assert!(shown.contains("a  approve"));
        assert!(shown.contains("Ctrl+Z \u{2192}  answer later, back to isolated-vm"));
        assert!(!shown.contains("leave it waiting"));
    }

    #[test]
    fn with_nothing_waiting_the_screen_says_so() {
        let shown = screen(None, 70, 12);
        assert!(shown.contains("No requests waiting"));
        assert!(shown.contains("Ctrl+Z \u{2192}  back to isolated-vm"));
    }
}
