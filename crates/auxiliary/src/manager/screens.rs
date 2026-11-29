use super::ssh;
use crate::proto::{ConnectionRequest, Decision, ManagerFrame, ScreenFrame};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use vm_channel::frame::{self, ReadError};
use vm_log::log;

pub type Screen = Box<dyn Write + Send>;

pub struct Screens {
    state: Mutex<State>,
    authorized_keys: PathBuf,
}

#[derive(Default)]
struct State {
    next_id: u64,
    waiting: BTreeMap<u64, (ConnectionRequest, Sender<bool>)>,
    mounted: Vec<String>,
    screens: Vec<Screen>,
}

impl State {
    fn waiting(&self) -> ManagerFrame {
        ManagerFrame::Waiting(self.waiting.values().map(|(r, _)| r.clone()).collect())
    }

    fn send(&mut self, update: &ManagerFrame) {
        self.screens
            .retain_mut(|screen| frame::write_frame(screen, update).is_ok());
    }
}

impl Screens {
    pub fn new(authorized_keys: PathBuf) -> Self {
        Self {
            state: Mutex::default(),
            authorized_keys,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn ask(&self, from: String, key: String, fingerprint: String) -> (u64, Receiver<bool>) {
        let (decide, decided) = mpsc::channel();
        let mut state = self.state();
        state.next_id += 1;
        let id = state.next_id;
        let request = ConnectionRequest {
            id,
            from,
            key,
            fingerprint,
        };
        state.waiting.insert(id, (request, decide));
        let update = state.waiting();
        state.send(&update);
        (id, decided)
    }

    pub fn withdraw(&self, id: u64) {
        let mut state = self.state();
        if state.waiting.remove(&id).is_some() {
            let update = state.waiting();
            state.send(&update);
        }
    }

    pub fn decide(&self, decision: &Decision) {
        let mut state = self.state();
        if let Some((_, decide)) = state.waiting.remove(&decision.id) {
            let _ = decide.send(decision.approve);
            let update = state.waiting();
            state.send(&update);
        }
    }

    fn forget(&self, key: &str) {
        if let Err(error) = ssh::deauthorize(&self.authorized_keys, key) {
            log!(
                "isolated-vm-auxiliary-manager: forgetting a key in {}: {error}",
                self.authorized_keys.display()
            );
        }
    }

    pub fn set_mounted(&self, mounted: Vec<String>) {
        let mut state = self.state();
        if state.mounted != mounted {
            state.mounted = mounted;
            let update = ManagerFrame::Mounted(state.mounted.clone());
            state.send(&update);
        }
    }

    pub fn attach(self: &Arc<Self>, mut screen: Screen, mut decisions: impl Read + Send + 'static) {
        {
            let mut state = self.state();
            let first = [
                state.waiting(),
                ManagerFrame::Mounted(state.mounted.clone()),
            ];
            if first
                .iter()
                .any(|update| frame::write_frame(&mut screen, update).is_err())
            {
                return;
            }
            state.screens.push(screen);
        }
        let screens = Arc::clone(self);
        thread::spawn(move || loop {
            match frame::read_frame(&mut decisions) {
                Ok(ScreenFrame::Decide(decision)) => screens.decide(&decision),
                Ok(ScreenFrame::Forget { key }) => screens.forget(&key),
                Ok(ScreenFrame::Hello { .. }) | Err(ReadError::Closed | ReadError::Io(_)) => return,
                Err(error) => {
                    log!("isolated-vm-auxiliary-manager: a screen: {error}");
                    return;
                }
            }
        });
    }
}

pub fn greet(screen: &mut impl Read, token: &str) -> io::Result<()> {
    match frame::read_frame(screen)? {
        ScreenFrame::Hello { token: offered } if offered == token => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "a screen offered the wrong token",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn screens() -> Arc<Screens> {
        Arc::new(Screens::new(PathBuf::from("/nonexistent/authorized_keys")))
    }

    fn listen(screens: &Arc<Screens>) -> UnixStream {
        let (screen, manager_end) = UnixStream::pair().unwrap();
        screens.attach(Box::new(manager_end.try_clone().unwrap()), manager_end);
        screen
    }

    fn next(screen: &mut UnixStream) -> ManagerFrame {
        frame::read_frame(screen).unwrap()
    }

    fn waiting(screen: &mut UnixStream) -> Vec<u64> {
        match next(screen) {
            ManagerFrame::Waiting(list) => list.iter().map(|r| r.id).collect(),
            other => panic!("expected the waiting list, got {other:?}"),
        }
    }

    #[test]
    fn a_screen_sees_every_change_and_its_decision_reaches_the_asker() {
        let screens = screens();
        let mut screen = listen(&screens);
        assert_eq!(waiting(&mut screen), Vec::<u64>::new());
        assert_eq!(next(&mut screen), ManagerFrame::Mounted(Vec::new()));

        let (id, decided) = screens.ask(
            "workstation".into(),
            "ssh-ed25519 AAAA".into(),
            "256 SHA256:x".into(),
        );
        assert_eq!(waiting(&mut screen), vec![id]);

        frame::write_frame(
            &mut screen,
            &ScreenFrame::Decide(Decision { id, approve: true }),
        )
        .unwrap();
        assert_eq!(decided.recv(), Ok(true));
        assert_eq!(waiting(&mut screen), Vec::<u64>::new());
    }

    #[test]
    fn mounts_are_sent_only_when_they_change() {
        let screens = screens();
        let mut screen = listen(&screens);
        waiting(&mut screen);
        next(&mut screen);
        screens.set_mounted(vec!["/srv/cache".into()]);
        screens.set_mounted(vec!["/srv/cache".into()]);
        screens.set_mounted(Vec::new());
        assert_eq!(
            next(&mut screen),
            ManagerFrame::Mounted(vec!["/srv/cache".into()])
        );
        assert_eq!(next(&mut screen), ManagerFrame::Mounted(Vec::new()));
    }

    #[test]
    fn a_withdrawn_request_hangs_up_on_its_asker() {
        let screens = screens();
        let (id, decided) = screens.ask(
            "workstation".into(),
            "ssh-ed25519 AAAA".into(),
            "256 SHA256:x".into(),
        );
        screens.withdraw(id);
        assert!(decided.recv().is_err());
        screens.decide(&Decision { id, approve: true });
    }

    #[test]
    fn only_the_token_of_this_launch_is_accepted() {
        let (mut screen, mut manager) = UnixStream::pair().unwrap();
        frame::write_frame(
            &mut screen,
            &ScreenFrame::Hello {
                token: "right".into(),
            },
        )
        .unwrap();
        assert!(greet(&mut manager, "right").is_ok());
        frame::write_frame(
            &mut screen,
            &ScreenFrame::Hello {
                token: "wrong".into(),
            },
        )
        .unwrap();
        assert!(greet(&mut manager, "right").is_err());
    }
}
