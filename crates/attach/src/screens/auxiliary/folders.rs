use super::config::{Config, Folder};
use super::keys::Input;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use std::path::Path;
use vm_auxiliary::broker::voidport::{Control, Rule, ShareMode};
use vm_auxiliary::proto::Mode;
use vm_dialog::{footer, key};

const SHOWN_COMPLETIONS: usize = 6;

pub struct Namespace {
    pub control: Control,
    pub name: String,
}

impl Namespace {
    fn rule(folder: &Folder) -> Rule {
        Rule {
            path: folder.path.clone(),
            mode: match folder.mode {
                Mode::Rw => ShareMode::Rw,
                Mode::Ro => ShareMode::Ro,
            },
            pattern: None,
            target: Some(folder.path.clone()),
            names_file: None,
        }
    }

    fn add(&self, folder: &Folder) -> Result<(), String> {
        self.control.add_rule(&self.name, &Self::rule(folder))
    }

    fn remove(&self, folder: &Folder) -> Result<(), String> {
        self.control.remove_rule(&self.name, &Self::rule(folder))
    }
}

pub struct Folders {
    config: Result<Config, String>,
    namespace: Result<Namespace, String>,
    selected: usize,
    adding: Option<Adding>,
    status: Option<Result<String, String>>,
}

struct Adding {
    path: String,
    mode: Mode,
    completions: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Check {
    Empty,
    Problem(&'static str),
    Directory,
}

const RESERVED_FOR_THE_VM_STORE: &str =
    "a path the VM reserves for its Nix store, or a folder above one";

fn vm_store_paths() -> impl Iterator<Item = &'static Path> {
    env!("ISOLATED_VM_RESERVED_PATHS").split(':').map(Path::new)
}

fn overlaps_the_vm_store(path: &Path) -> bool {
    vm_store_paths().any(|reserved| path.starts_with(reserved) || reserved.starts_with(path))
}

fn check(path: &str) -> Check {
    if path.is_empty() {
        return Check::Empty;
    }
    if !path.starts_with('/') {
        return Check::Problem("an absolute path, starting with /");
    }
    if overlaps_the_vm_store(Path::new(path))
        || std::fs::canonicalize(path).is_ok_and(|resolved| overlaps_the_vm_store(&resolved))
    {
        return Check::Problem(RESERVED_FOR_THE_VM_STORE);
    }
    match std::fs::metadata(path) {
        Err(_) => Check::Problem("nothing at this path on this host"),
        Ok(found) if !found.is_dir() => Check::Problem("not a directory"),
        Ok(_) => Check::Directory,
    }
}

fn carried(path: &str) -> bool {
    path.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+@,=".contains(c))
}

fn complete(typed: &str) -> (String, Vec<String>) {
    let Some((directory, prefix)) = typed.rsplit_once('/') else {
        return (typed.to_owned(), Vec::new());
    };
    let parent = if directory.is_empty() { "/" } else { directory };
    let mut names: Vec<String> = std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            name.starts_with(prefix) && (prefix.starts_with('.') || !name.starts_with('.'))
        })
        .collect();
    names.sort();
    let Some(first) = names.first() else {
        return (typed.to_owned(), names);
    };
    let common = names.iter().fold(first.clone(), |common, name| {
        common
            .chars()
            .zip(name.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a)
            .collect()
    });
    let completed = if names.len() == 1 {
        format!("{directory}/{common}/")
    } else {
        format!("{directory}/{common}")
    };
    (completed, names)
}

impl Folders {
    pub fn new(namespace: Result<Namespace, String>) -> Self {
        Self {
            config: Config::open(),
            namespace,
            selected: 0,
            adding: None,
            status: None,
        }
    }

    pub fn is_editing(&self) -> bool {
        self.adding.is_some()
    }

    fn folders(&self) -> Vec<Folder> {
        self.config
            .as_ref()
            .map(Config::folders)
            .unwrap_or_default()
    }

    pub fn typed(&mut self, input: Input) {
        if let Some(adding) = self.adding.as_mut() {
            match input {
                Input::Char(c) if !c.is_control() => {
                    adding.path.push(c);
                    adding.completions.clear();
                }
                Input::Backspace => {
                    adding.path.pop();
                    adding.completions.clear();
                }
                Input::Tab => {
                    let (completed, names) = complete(&adding.path);
                    adding.path = completed;
                    adding.completions = names;
                }
                Input::Up | Input::Down => {
                    adding.mode = match adding.mode {
                        Mode::Rw => Mode::Ro,
                        Mode::Ro => Mode::Rw,
                    };
                }
                Input::Enter => self.finish_adding(),
                Input::Escape => self.adding = None,
                _ => {}
            }
            return;
        }
        let count = self.folders().len();
        match input {
            Input::Up | Input::Char('k') => self.selected = self.selected.saturating_sub(1),
            Input::Down | Input::Char('j') => {
                self.selected = (self.selected + 1).min(count.saturating_sub(1));
            }
            Input::Char('n') => {
                self.status = None;
                self.adding = Some(Adding {
                    path: String::from("/"),
                    mode: Mode::Rw,
                    completions: Vec::new(),
                });
            }
            Input::Char('m') => self.toggle_mode(),
            Input::Char('x') => self.remove(),
            _ => {}
        }
    }

    fn finish_adding(&mut self) {
        let Some(adding) = self.adding.as_ref() else {
            return;
        };
        if check(&adding.path) != Check::Directory {
            return;
        }
        let path = match std::fs::canonicalize(&adding.path) {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(error) => {
                self.status = Some(Err(format!("{}: {error}", adding.path)));
                return;
            }
        };
        if path == "/" || !carried(&path) {
            self.status = Some(Err(format!(
                "{path} cannot be shared: use a folder below / whose path has only letters, \
                 digits and /._-+@,="
            )));
            return;
        }
        if self.folders().iter().any(|folder| folder.path == path) {
            self.status = Some(Err(format!("{path} is already in the list")));
            return;
        }
        let folder = Folder {
            path,
            mode: adding.mode,
        };
        self.adding = None;
        self.status = Some(self.change(|config, namespace| {
            namespace.add(&folder)?;
            config.add(&folder);
            Ok(format!("added {} {}", folder.mode, folder.path))
        }));
        self.selected = self.folders().len().saturating_sub(1);
    }

    fn toggle_mode(&mut self) {
        let Some(folder) = self.folders().get(self.selected).cloned() else {
            return;
        };
        let mode = match folder.mode {
            Mode::Rw => Mode::Ro,
            Mode::Ro => Mode::Rw,
        };
        self.status = Some(self.change(|config, namespace| {
            let changed = Folder {
                path: folder.path.clone(),
                mode,
            };
            namespace.remove(&folder)?;
            if let Err(error) = namespace.add(&changed) {
                let _ = namespace.add(&folder);
                return Err(error);
            }
            config.set_mode(&folder.path, mode);
            Ok(format!("{} is {mode} now", folder.path))
        }));
    }

    fn remove(&mut self) {
        let Some(folder) = self.folders().get(self.selected).cloned() else {
            return;
        };
        self.status = Some(self.change(|config, namespace| {
            let _ = namespace.remove(&folder);
            config.remove(&folder.path);
            Ok(format!("removed {}", folder.path))
        }));
        self.selected = self.selected.min(self.folders().len().saturating_sub(1));
    }

    fn change(
        &mut self,
        apply: impl FnOnce(&mut Config, &Namespace) -> Result<String, String>,
    ) -> Result<String, String> {
        let config = self.config.as_mut().map_err(|error| error.clone())?;
        let namespace = self.namespace.as_ref().map_err(|error| error.clone())?;
        config.change(|config| apply(config, namespace))
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, mounted: &[String]) {
        let [list, status_line, foot] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .areas(area);

        let folders = self.folders();
        let width = usize::from(list.width.saturating_sub(4));
        let mut lines: Vec<Line> = folders
            .iter()
            .enumerate()
            .map(|(index, folder)| {
                let (state, color) = if !Path::new(&folder.path).is_dir() {
                    ("missing on this host", Color::Red)
                } else if mounted.contains(&folder.path) {
                    ("mounted", Color::Green)
                } else {
                    ("not mounted yet", Color::Yellow)
                };
                let text = format!(" {}  {}", folder.mode, folder.path);
                let gap = width.saturating_sub(text.chars().count() + state.len() + 1);
                let mut style = Style::default();
                if index == self.selected {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                Line::from(vec![
                    Span::styled(format!("{text}{}", " ".repeat(gap)), style),
                    Span::styled(format!("{state} "), style.fg(color)),
                ])
            })
            .collect();
        match &self.config {
            Err(error) => {
                lines = vec![Line::styled(error.clone(), Style::default().fg(Color::Red))]
            }
            Ok(_) if folders.is_empty() => lines.push(Line::styled(
                "No folders yet. Press n to add a folder of this host.",
                Style::default().fg(Color::DarkGray),
            )),
            Ok(_) => {}
        }
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" folders of this host, mounted at the same path ")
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
        let accent = Style::default().fg(Color::Yellow);
        footer(
            frame,
            foot,
            vec![
                key("n", accent),
                Span::raw(" add    "),
                key("m", accent),
                Span::raw(" ro/rw    "),
                key("x", accent),
                Span::raw(" remove    "),
                key("Tab", Style::default().fg(Color::DarkGray)),
                Span::raw(" connections    "),
                key("Ctrl+\\", Style::default().fg(Color::DarkGray)),
                Span::raw(" detach"),
            ],
        );
        if let Some(adding) = &self.adding {
            draw_adding(frame, area, adding);
        }
    }
}

fn draw_adding(frame: &mut Frame, area: Rect, adding: &Adding) {
    let width = area.width.saturating_sub(8).clamp(20, 90);
    let height = 8;
    let dialog = Rect::new(
        area.x + (area.width.saturating_sub(width)) / 2,
        area.y + (area.height.saturating_sub(height)) / 3,
        width.min(area.width),
        height.min(area.height),
    );
    let label = |text| Span::styled(text, Style::default().fg(Color::DarkGray));
    let mode = |shown: Mode| {
        let style = if adding.mode == shown {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        Span::styled(format!(" {shown} "), style)
    };
    let completions = if adding.completions.len() > 1 {
        let mut shown: Vec<String> = adding
            .completions
            .iter()
            .take(SHOWN_COMPLETIONS)
            .map(|name| format!("{name}/"))
            .collect();
        if adding.completions.len() > SHOWN_COMPLETIONS {
            shown.push(format!(
                "and {} more",
                adding.completions.len() - SHOWN_COMPLETIONS
            ));
        }
        shown.join("  ")
    } else {
        String::new()
    };
    let (said, color) = match check(&adding.path) {
        Check::Empty => ("", Color::DarkGray),
        Check::Problem(problem) => (problem, Color::Red),
        Check::Directory => ("a directory on this host", Color::Green),
    };
    let lines = vec![
        Line::from(vec![
            label("path  "),
            Span::raw(adding.path.as_str()),
            Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
        ]),
        Line::from(vec![label("      "), label(&completions)]),
        Line::from(vec![
            label("mode  "),
            mode(Mode::Rw),
            Span::raw(" "),
            mode(Mode::Ro),
        ]),
        Line::styled(said, Style::default().fg(color)),
        Line::raw(""),
        Line::from(label(
            "Tab complete   \u{2191}\u{2193} rw/ro   Enter add   Esc cancel",
        )),
    ];
    frame.render_widget(Clear, dialog);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" add a folder of this host ")
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        dialog,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("attach-aux-folders-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_typed_path_is_checked_as_it_is_typed() {
        let dir = scratch("check");
        std::fs::write(dir.join("file"), "").unwrap();
        assert_eq!(check(""), Check::Empty);
        assert!(matches!(check("relative"), Check::Problem(_)));
        assert!(matches!(
            check(&format!("{}/none", dir.display())),
            Check::Problem(_)
        ));
        assert!(matches!(
            check(&format!("{}/file", dir.display())),
            Check::Problem(_)
        ));
        assert_eq!(check(&dir.display().to_string()), Check::Directory);
    }

    #[test]
    fn a_store_path_of_the_vm_what_lies_beneath_it_and_every_folder_above_it_are_refused() {
        let reserved = Check::Problem(RESERVED_FOR_THE_VM_STORE);
        for store_path in vm_store_paths() {
            let store_path = store_path.display().to_string();
            let (parent, name) = store_path.rsplit_once('/').unwrap();
            for path in [
                store_path.clone(),
                format!("{store_path}/"),
                format!("{store_path}/sub"),
                format!("{parent}//{name}"),
                format!("{parent}/./{name}/sub"),
                parent.to_owned(),
                "/".to_owned(),
            ] {
                assert_eq!(check(&path), reserved, "{path}");
            }
            assert_eq!(
                check(&format!("{store_path}-lookalike-{}", std::process::id())),
                Check::Problem("nothing at this path on this host")
            );
        }
        let dir = scratch("outside-store");
        assert_eq!(check(&dir.display().to_string()), Check::Directory);
    }

    #[test]
    fn a_symlink_to_a_store_path_of_the_vm_is_refused() {
        let dir = scratch("store-link");
        let link = dir.join("store");
        let present = vm_store_paths()
            .find(|store_path| store_path.is_dir())
            .unwrap();
        std::os::unix::fs::symlink(present, &link).unwrap();
        assert_eq!(
            check(&link.display().to_string()),
            Check::Problem(RESERVED_FOR_THE_VM_STORE)
        );
    }

    #[test]
    fn completion_fills_one_match_and_shares_the_prefix_of_many() {
        let dir = scratch("complete");
        for name in ["cache", "caches-old", "out", ".hidden"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("cachefile"), "").unwrap();
        let base = dir.display().to_string();

        let (completed, names) = complete(&format!("{base}/ca"));
        assert_eq!(completed, format!("{base}/cache"));
        assert_eq!(names, vec!["cache", "caches-old"]);

        let (completed, _) = complete(&format!("{base}/o"));
        assert_eq!(completed, format!("{base}/out/"));

        let (_, names) = complete(&format!("{base}/"));
        assert!(!names.contains(&".hidden".to_owned()));
        let (completed, _) = complete(&format!("{base}/.h"));
        assert_eq!(completed, format!("{base}/.hidden/"));
    }

    #[test]
    fn only_paths_the_guest_can_carry_are_accepted() {
        assert!(carried("/srv/build-cache/v1.2"));
        assert!(!carried("/srv/my cache"));
        assert!(!carried("/srv/a\tb"));
    }
}
