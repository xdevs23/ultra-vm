use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

pub struct Dialog<'a> {
    pub title: String,
    pub warning: Option<&'a str>,
    pub facts: Vec<(&'a str, &'a str)>,
    pub prose: Vec<(&'a str, &'a str)>,
    pub subject: (&'a str, &'a str),
    pub input: Option<(&'a str, &'a str)>,
    pub keys: Vec<Span<'a>>,
}

pub fn draw(frame: &mut Frame, area: Rect, dialog: &Dialog) {
    let width = area.width;
    let prose: Vec<Paragraph> = dialog
        .prose
        .iter()
        .map(|(title, text)| self::prose(title, text))
        .collect();
    let input = dialog
        .input
        .map(|(title, text)| self::input(title, format!("{text}\u{258f}")));
    let header_rows = dialog.facts.len() + usize::from(dialog.warning.is_some()) + 2;
    let constraints = [Constraint::Length(
        u16::try_from(header_rows).unwrap_or(u16::MAX),
    )]
    .into_iter()
    .chain(
        prose
            .iter()
            .map(|paragraph| Constraint::Length(height(paragraph, width))),
    )
    .chain([Constraint::Min(3)])
    .chain(
        input
            .as_ref()
            .map(|paragraph| Constraint::Length(height(paragraph, width))),
    )
    .chain([Constraint::Length(3)]);
    let areas = Layout::vertical(constraints).split(area);
    let (header, rest) = areas.split_first().expect("a header area");
    let (foot, rest) = rest.split_last().expect("a footer area");
    let (input_area, rest) = if input.is_some() {
        let (input, rest) = rest.split_last().expect("an input area");
        (Some(*input), rest)
    } else {
        (None, rest)
    };
    let (body, prose_areas) = rest.split_last().expect("a body area");

    let mut lines = vec![];
    if let Some(warning) = dialog.warning {
        lines.push(Line::from(Span::styled(
            warning,
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }
    let label_width = dialog
        .facts
        .iter()
        .map(|(label, _)| label.len())
        .max()
        .unwrap_or(0)
        + 2;
    lines.extend(dialog.facts.iter().map(|(label, value)| {
        Line::from(vec![
            Span::styled(
                format!("{label:<label_width$}"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw(*value),
        ])
    }));
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(dialog.title.as_str())
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        *header,
    );
    for (paragraph, area) in prose.into_iter().zip(prose_areas) {
        frame.render_widget(paragraph, *area);
    }
    let (subject_title, subject) = dialog.subject;
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            subject,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )))
        .wrap(Wrap { trim: false })
        .block(Block::default().borders(Borders::ALL).title(subject_title)),
        *body,
    );
    if let (Some(paragraph), Some(area)) = (input, input_area) {
        let hidden = height(&paragraph, width).saturating_sub(area.height);
        frame.render_widget(paragraph.scroll((hidden, 0)), area);
    }
    footer(frame, *foot, dialog.keys.clone());
}

fn input<'a>(title: &'a str, text: String) -> Paragraph<'a> {
    Paragraph::new(text).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::Yellow)),
    )
}

pub fn prose<'a>(title: &'a str, text: &'a str) -> Paragraph<'a> {
    Paragraph::new(text).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::DarkGray)),
    )
}

pub fn height(paragraph: &Paragraph, width: u16) -> u16 {
    let inside = width.saturating_sub(2);
    u16::try_from(paragraph.line_count(inside)).unwrap_or(u16::MAX)
}

pub fn key(label: &str, style: Style) -> Span<'_> {
    Span::styled(format!(" {label} "), style)
}

pub fn answer_keys<'a>() -> Vec<Span<'a>> {
    vec![
        key("d", Style::default().add_modifier(Modifier::REVERSED)),
        Span::raw(" deny    "),
        key("a", Style::default().fg(Color::Yellow)),
        Span::raw(" approve    "),
    ]
}

pub fn footer(frame: &mut Frame, area: Rect, spans: Vec<Span>) {
    frame.render_widget(
        Paragraph::new(Line::from(spans)).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

pub fn draw_idle(frame: &mut Frame, area: Rect, title: &str, message: &str, keys: Vec<Span>) {
    let [body, foot] = Layout::vertical([Constraint::Min(3), Constraint::Length(3)]).areas(area);
    let inside = body.height.saturating_sub(2);
    let mut lines = vec![Line::raw(""); usize::from(inside / 2).saturating_sub(1)];
    lines.push(Line::from(Span::styled(
        message,
        Style::default().fg(Color::DarkGray),
    )));
    frame.render_widget(
        Paragraph::new(lines).centered().block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        body,
    );
    footer(frame, foot, keys);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn screen(dialog: &Dialog, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(TestBackend::new(width, height)).expect("a terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), dialog))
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

    fn dialog<'a>(prose: &'a str) -> Dialog<'a> {
        Dialog {
            title: " allow this? ".into(),
            warning: None,
            facts: vec![("from", "workstation"), ("name", "build-server")],
            prose: vec![(" reason ", prose)],
            subject: (" key ", "SHA256:abc"),
            input: None,
            keys: answer_keys(),
        }
    }

    #[test]
    fn labels_are_aligned_and_everything_is_shown_in_order() {
        let shown = screen(&dialog("Builds need the server"), 60, 16);
        assert!(shown.contains("from  workstation"));
        assert!(shown.contains("name  build-server"));
        let at = |text: &str| shown.find(text).expect(text);
        assert!(at("Builds need") < at("SHA256:abc"));
        assert!(shown.contains("d  deny"));
    }

    #[test]
    fn long_prose_never_pushes_the_subject_off_the_screen() {
        let long = "word ".repeat(400);
        let shown = screen(&dialog(&long), 60, 16);
        assert!(shown.contains("SHA256:abc"));
        assert!(shown.contains("a  approve"));
    }

    fn typing<'a>(text: &'a str) -> Dialog<'a> {
        Dialog {
            input: Some((" deny reason ", text)),
            ..dialog("Builds need the server")
        }
    }

    #[test]
    fn a_long_typed_line_wraps_and_is_shown_whole() {
        let typed: String = (0..12).map(|n| format!("part{n:02} ")).collect();
        let shown = screen(&typing(typed.trim_end()), 40, 24);
        for n in 0..12 {
            assert!(shown.contains(&format!("part{n:02}")), "part{n:02}");
        }
        assert!(shown.contains("SHA256:abc"));
    }

    #[test]
    fn a_typed_line_too_long_for_the_screen_keeps_its_end_in_view() {
        let typed: String = (0..200).map(|n| format!("part{n:03} ")).collect();
        let shown = screen(&typing(typed.trim_end()), 40, 20);
        assert!(shown.contains("part199\u{258f}"));
        assert!(shown.contains("SHA256:abc"));
        assert!(shown.contains("d  deny"));
    }
}
