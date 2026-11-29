use super::alias::Home;
use super::overview::{Line, Mount, Overview};
use super::peer::{Fault, Peer};
use super::say;
use crate::name::Name;
use crate::proto::{Unmount, Unshare};
use crate::{host, mount};
use std::path::Path;

pub fn unshare(name: &Name, path: &Path) -> Result<(), String> {
    let path = super::guest_path(path)?;
    let me = super::hostname()?;
    let mut peer = Peer::new(name);
    let overview = Overview::take(&mut peer, &me);
    let shared = overview.shared.iter().find(|line| line.path == path);
    let mounted = overview.mounted.iter().find(|line| line.path == path);
    if shared.is_none() && mounted.is_none() {
        return Err(match overview.unknown.first() {
            None => format!("{path} is neither shared with {name} nor mounted from it"),
            Some((what, reason)) => format!(
                "{path} is neither shared with {name} nor mounted from it, as far as can \
                 be found out; {what} is unknown: {reason}"
            ),
        });
    }
    let mut withdrawal = Withdrawal::new(&mut peer, &me);
    shared.into_iter().for_each(|line| withdrawal.share(line));
    mounted.into_iter().for_each(|line| withdrawal.mount(line));
    withdrawal.finish()
}

pub fn disconnect(name: &Name) -> Result<(), String> {
    let home = Home::from_env();
    home.target(name)?;
    let me = super::hostname()?;
    let mut peer = Peer::new(name);
    let overview = Overview::take(&mut peer, &me);
    let mut withdrawal = Withdrawal::new(&mut peer, &me);
    overview
        .shared
        .iter()
        .for_each(|line| withdrawal.share(line));
    overview
        .mounted
        .iter()
        .for_each(|line| withdrawal.mount(line));
    withdrawal.unknown(&overview.unknown);
    if !withdrawal.failures.is_empty() || withdrawal.peer.unreachable().is_some() {
        withdrawal.failures.push(format!(
            "the ssh alias {name} stays, so disconnect can run again"
        ));
        return withdrawal.finish();
    }
    home.forget(name)
        .map_err(|error| format!("removing the ssh alias {name}: {error}"))?;
    say(format!("removed the ssh alias {name}"));
    say(format!(
        "{name} still knows the key, so connect goes through again without asking"
    ));
    Ok(())
}

struct Withdrawal<'p, 'n> {
    peer: &'p mut Peer<'n>,
    me: &'p str,
    failures: Vec<String>,
}

impl<'p, 'n> Withdrawal<'p, 'n> {
    fn new(peer: &'p mut Peer<'n>, me: &'p str) -> Self {
        Self {
            peer,
            me,
            failures: Vec::new(),
        }
    }

    fn share(&mut self, line: &Line) {
        let name = self.peer.name;
        let path = &line.path;
        if line.mount != Mount::Absent {
            let request = Unmount {
                path: path.clone(),
                peer: self.me.to_owned(),
            };
            match self.peer.call::<_, ()>("unmount", &request) {
                Ok(()) => say(format!("unmounted {path} on {name}")),
                Err(fault) => self.failed(
                    line.mount != Mount::Unknown,
                    fault,
                    format!("{path} stays mounted on {name}"),
                ),
            }
        }
        if line.served != Some(false) {
            match host::unshare(name, path) {
                Ok(()) => say(format!("{path} is no longer shared with {name}")),
                Err(reason) => self
                    .failures
                    .push(format!("{path} is still shared with {name}: {reason}")),
            }
        }
    }

    fn mount(&mut self, line: &Line) {
        let name = self.peer.name;
        let path = &line.path;
        if line.mount != Mount::Absent {
            match mount::unmount(path, name.as_str()) {
                Ok(()) => say(format!("unmounted {path} here")),
                Err(reason) => self
                    .failures
                    .push(format!("{path} stays mounted here: {reason}")),
            }
        }
        if line.served != Some(false) {
            let request = Unshare {
                name: name.clone(),
                path: path.clone(),
            };
            match self.peer.call::<_, ()>("unexport", &request) {
                Ok(()) => say(format!("{name} no longer serves {path}")),
                Err(fault) => self.failed(
                    line.served.is_some(),
                    fault,
                    format!("{name} still serves {path}"),
                ),
            }
        }
    }

    fn failed(&mut self, known: bool, fault: Fault, outcome: String) {
        match fault {
            Fault::Refused(_) if !known => {}
            Fault::Refused(reason) => self.failures.push(format!("{outcome}: {reason}")),
            Fault::Unreachable(_) => self.failures.push(outcome),
        }
    }

    fn unknown(&mut self, unknown: &[(String, String)]) {
        let unreachable = self.peer.unreachable();
        let unexplained = unknown
            .iter()
            .filter(|(_, reason)| Some(reason.as_str()) != unreachable)
            .map(|(what, reason)| format!("{what} is unknown: {reason}"));
        self.failures.extend(unexplained.collect::<Vec<_>>());
    }

    fn finish(mut self) -> Result<(), String> {
        if self.failures.is_empty() {
            return Ok(());
        }
        if let Some(reason) = self.peer.unreachable() {
            let reached = format!("{} cannot be reached: {reason}", self.peer.name);
            self.failures.insert(0, reached);
        }
        Err(self.failures.join("\n  "))
    }
}
