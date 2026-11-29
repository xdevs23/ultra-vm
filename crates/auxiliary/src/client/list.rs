use super::alias::Home;
use super::overview::{Line, Mount, Overview};
use super::peer::Peer;
use crate::name::Name;
use std::fmt;
use std::net::SocketAddr;

pub fn list(only: Option<&Name>) -> Result<(), String> {
    let home = Home::from_env();
    let names = match only {
        Some(name) => vec![name.clone()],
        None => home.connected().map_err(|error| error.to_string())?,
    };
    if names.is_empty() {
        println!("not connected to any auxiliary");
        return Ok(());
    }
    let me = super::hostname()?;
    for name in &names {
        let target = home.target(name)?;
        let mut peer = Peer::new(name);
        let overview = Overview::take(&mut peer, &me);
        print!(
            "{}",
            Shown {
                name,
                target,
                unreachable: peer.unreachable(),
                overview: &overview,
            }
        );
    }
    Ok(())
}

struct Shown<'a> {
    name: &'a Name,
    target: SocketAddr,
    unreachable: Option<&'a str>,
    overview: &'a Overview,
}

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            name,
            target,
            unreachable,
            overview,
        } = self;
        match unreachable {
            None => writeln!(f, "{name}  {target}  reachable")?,
            Some(reason) => writeln!(f, "{name}  {target}  not reachable: {reason}")?,
        }
        section(f, &format!("shared to {name}"), &overview.shared)?;
        section(f, &format!("mounted from {name}"), &overview.mounted)?;
        for (what, reason) in &overview.unknown {
            if Some(reason.as_str()) != *unreachable {
                writeln!(f, "  unknown: {what}: {reason}")?;
            }
        }
        Ok(())
    }
}

fn section(f: &mut fmt::Formatter<'_>, title: &str, lines: &[Line]) -> fmt::Result {
    if lines.is_empty() {
        return writeln!(f, "  {title}: none");
    }
    writeln!(f, "  {title}")?;
    let width = lines.iter().map(|line| line.path.len()).max().unwrap_or(0);
    for line in lines {
        let mode = line
            .mode
            .map_or_else(|| "--".to_owned(), |mode| mode.to_string());
        let mount = match line.mount {
            Mount::Up => "mounted",
            Mount::Down => "waiting to mount again",
            Mount::Absent => "not mounted",
            Mount::Unknown => "unknown",
        };
        let served = if line.served == Some(false) {
            ", no longer served"
        } else {
            ""
        };
        writeln!(f, "    {mode}  {:width$}  {mount}{served}", line.path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Mode;

    fn line(path: &str, mode: Option<Mode>, served: Option<bool>, mount: Mount) -> Line {
        Line {
            path: path.into(),
            mode,
            served,
            mount,
        }
    }

    #[test]
    fn an_unreachable_auxiliary_names_its_reason_once() {
        let name: Name = "build-server".parse().unwrap();
        let overview = Overview {
            shared: vec![
                line("/home/dev/p", Some(Mode::Rw), Some(true), Mount::Unknown),
                line("/srv/old", None, Some(false), Mount::Unknown),
            ],
            mounted: Vec::new(),
            unknown: vec![
                ("what build-server has mounted".into(), "refused".into()),
                ("what is mounted here".into(), "no systemctl".into()),
            ],
        };
        let shown = Shown {
            name: &name,
            target: "192.0.2.40:47213".parse().unwrap(),
            unreachable: Some("refused"),
            overview: &overview,
        }
        .to_string();
        assert_eq!(shown.matches("refused").count(), 1);
        assert!(shown.contains("no systemctl"));
        let columns: Vec<usize> = ["/home/dev/p", "/srv/old"]
            .iter()
            .map(|path| {
                let row = shown.lines().find(|row| row.contains(path)).unwrap();
                row.find("unknown").unwrap()
            })
            .collect();
        assert_eq!(columns[0], columns[1]);
    }
}
