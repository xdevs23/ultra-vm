use super::config::{Config, Remembered};
use super::keys::Input;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use std::time::SystemTime;
use vm_auxiliary::proto::ConnectionRequest;
use vm_dialog::{answer_keys, footer, key, Dialog};

const ACCESS: &str = "Approving lets whoever holds this key log in to this VM as root over \
                      ssh. That VM can then mount files from its own host here and run \
                      builds on this machine.";

fn other_keys<'a>() -> Vec<Span<'a>> {
    vec![
        key("Tab", Style::default().fg(Color::DarkGray)),
        Span::raw(" folders    "),
        key("Ctrl+\\", Style::default().fg(Color::DarkGray)),
        Span::raw(" detach"),
    ]
}

pub struct Connections {
    name: String,
    config: Result<Config, String>,
    selected: usize,
    status: Option<Result<String, String>>,
}

impl Connections {
    pub fn new(name: String) -> Self {
        Self {
            name,
            config: Config::open(),
            selected: 0,
            status: None,
        }
    }

    fn remembered(&self) -> Vec<Remembered> {
        self.config
            .as_ref()
            .map(|config| config.remembered(&self.name))
            .unwrap_or_default()
    }

    pub fn approved(&mut self, request: &ConnectionRequest) {
        let remembered = Remembered {
            key: request.key.clone(),
            from: request.from.clone(),
            approved: humantime::format_rfc3339_seconds(SystemTime::now())
                .to_string()
                .chars()
                .take("YYYY-MM-DD".len())
                .collect(),
        };
        self.status = Some(
            self.change(|config, name| {
                config.remember(name, &remembered);
                Ok(format!("{name} remembers the key of {}", remembered.from))
            })
            .map_err(|error| format!("approved, but not remembered: {error}")),
        );
    }

    pub fn typed(&mut self, input: Input) -> Option<String> {
        let remembered = self.remembered();
        match input {
            Input::Up | Input::Char('k') => self.selected = self.selected.saturating_sub(1),
            Input::Down | Input::Char('j') => {
                self.selected = (self.selected + 1).min(remembered.len().saturating_sub(1));
            }
            Input::Char('x') => {
                let forgotten = remembered.get(self.selected)?.clone();
                let result = self.change(|config, name| {
                    config.forget(name, &forgotten.key);
                    Ok(format!("forgot the key of {}", forgotten.from))
                });
                let done = result.is_ok();
                self.status = Some(result);
                self.selected = self.selected.min(self.remembered().len().saturating_sub(1));
                return done.then_some(forgotten.key);
            }
            _ => {}
        }
        None
    }

    fn change(
        &mut self,
        apply: impl FnOnce(&mut Config, &str) -> Result<String, String>,
    ) -> Result<String, String> {
        let config = self.config.as_mut().map_err(|error| error.clone())?;
        config.change(|config| apply(config, &self.name))
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, waiting: &[ConnectionRequest]) {
        match waiting.first() {
            Some(request) => self.draw_request(frame, area, request, waiting.len()),
            None => self.draw_remembered(frame, area),
        }
    }

    fn draw_request(
        &self,
        frame: &mut Frame,
        area: Rect,
        request: &ConnectionRequest,
        waiting: usize,
    ) {
        let name = &self.name;
        let title = match waiting {
            1 => format!(" {name}: allow this connection? "),
            n => format!(" {name}: allow this connection? ({n} waiting) "),
        };
        let access = format!(
            "{ACCESS} {name} remembers the key, also after a relaunch, until you forget it \
             on this tab."
        );
        let mut keys = answer_keys();
        keys.extend(other_keys());
        let dialog = Dialog {
            title,
            warning: None,
            facts: vec![("from", &request.from), ("as", "root")],
            prose: vec![(" what this allows ", &access)],
            subject: (" key ", &request.fingerprint),
            input: None,
            keys,
        };
        vm_dialog::draw(frame, area, &dialog);
    }

    fn draw_remembered(&self, frame: &mut Frame, area: Rect) {
        let [list, status_line, foot] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .areas(area);

        let remembered = self.remembered();
        let comment = |entry: &Remembered| {
            entry
                .key
                .split_whitespace()
                .skip(2)
                .collect::<Vec<_>>()
                .join(" ")
        };
        let from_width = remembered.iter().map(|e| e.from.len()).max().unwrap_or(0);
        let comment_width = remembered
            .iter()
            .map(|e| comment(e).len())
            .max()
            .unwrap_or(0);
        let width = usize::from(list.width.saturating_sub(2));
        let mut lines: Vec<Line> = remembered
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let text = format!(
                    " {:from_width$}  {:comment_width$}  {} ",
                    entry.from,
                    comment(entry),
                    entry.approved
                );
                let mut style = Style::default();
                if index == self.selected {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                Line::styled(text.chars().take(width).collect::<String>(), style)
            })
            .collect();
        let dim = Style::default().fg(Color::DarkGray);
        match &self.config {
            Err(error) => {
                lines = vec![Line::styled(error.clone(), Style::default().fg(Color::Red))]
            }
            Ok(_) if remembered.is_empty() => {
                lines.push(Line::styled(" No machines remembered yet.", dim));
            }
            Ok(_) => {}
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled("No connection requests waiting", dim).centered());
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {}: remembered machines ", self.name))
                    .border_style(Style::default().fg(Color::Yellow)),
            ),
            list,
        );

        if let Some(status) = &self.status {
            let (text, color) = match status {
                Ok(done) => (done, Color::Green),
                Err(problem) => (problem, Color::Red),
            };
            frame.render_widget(
                Paragraph::new(Span::styled(format!(" {text}"), Style::default().fg(color))),
                status_line,
            );
        }

        let mut keys = Vec::new();
        if !remembered.is_empty() {
            keys.extend([
                key("\u{2191}\u{2193}", Style::default().fg(Color::DarkGray)),
                Span::raw(" select    "),
                key("x", Style::default().fg(Color::DarkGray)),
                Span::raw(" forget    "),
            ]);
        }
        keys.extend(other_keys());
        footer(frame, foot, keys);
    }
}
