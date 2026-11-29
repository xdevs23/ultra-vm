pub mod over_ssh;
pub mod relays;
pub mod screens;
pub mod ssh;

use crate::name::Name;
use crate::proto::{Reply, Request};
use crate::relay::splice;
use relays::Relays;
use screens::Screens;
use std::io::{self, Read};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::time::Duration;
use vm_channel::frame;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Manager {
    pub name: Name,
    pub sshd: ssh::Sshd,
    pub screens: Arc<Screens>,
    pub relays: Arc<Relays>,
}

impl Manager {
    pub fn serve(&self, mut peer: TcpStream) -> io::Result<()> {
        peer.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let request: Request = frame::read_frame(&mut peer)?;
        peer.set_read_timeout(None)?;
        let asked_for = match &request {
            Request::Connect { name, .. }
            | Request::Proxy { name }
            | Request::Attach { name, .. }
            | Request::Carry { name, .. } => name,
        };
        if *asked_for != self.name {
            let reply = Reply::Failed(format!(
                "this is the auxiliary {}, not {asked_for}",
                self.name
            ));
            return frame::write_frame(&mut peer, &reply);
        }
        match request {
            Request::Connect { from, key, .. } => {
                let reply = self.connect(&peer, shown(&from), key.trim())?;
                frame::write_frame(&mut peer, &reply)
            }
            Request::Proxy { .. } => {
                let sshd = TcpStream::connect(("127.0.0.1", 22))?;
                frame::write_frame(&mut peer, &Reply::Proxying)?;
                splice(peer, sshd)
            }
            Request::Attach { token, .. } => {
                if !self.relays.knows(&token) {
                    let reply = Reply::Failed("this auxiliary has no such relay".into());
                    return frame::write_frame(&mut peer, &reply);
                }
                frame::write_frame(&mut peer, &Reply::Attached)?;
                self.relays.attach(&token, peer)
            }
            Request::Carry { token, id, .. } => match self.relays.carry(&token, id) {
                Some(mount) => {
                    frame::write_frame(&mut peer, &Reply::Carrying)?;
                    splice(peer, mount)
                }
                None => frame::write_frame(
                    &mut peer,
                    &Reply::Failed(format!("no mount connection {id} is waiting")),
                ),
            },
        }
    }

    fn connect(&self, peer: &TcpStream, from: String, key: &str) -> io::Result<Reply> {
        if key.contains('\n') {
            return Ok(Reply::Failed("the key is more than one line".into()));
        }
        let Some(fingerprint) = ssh::fingerprint(key) else {
            return Ok(Reply::Failed("that is not an ssh public key".into()));
        };
        if ssh::is_authorized(&self.sshd.authorized_keys, key) {
            return Ok(Reply::Approved {
                host_key: ssh::host_key(&self.sshd.host_key)?,
                remembered: true,
            });
        }
        let (id, decided) = self.screens.ask(from, shown(key), shown(&fingerprint));

        let mut gone = peer.try_clone()?;
        let screens = Arc::clone(&self.screens);
        std::thread::spawn(move || {
            let _ = gone.read(&mut [0; 1]);
            screens.withdraw(id);
        });

        let reply = match decided.recv() {
            Ok(true) => {
                ssh::authorize(&self.sshd.authorized_keys, key)?;
                Reply::Approved {
                    host_key: ssh::host_key(&self.sshd.host_key)?,
                    remembered: false,
                }
            }
            Ok(false) => Reply::Denied,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the asker left before an answer",
                ))
            }
        };
        let _ = peer.shutdown(Shutdown::Read);
        Ok(reply)
    }
}

fn shown(text: &str) -> String {
    text.chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Decision, ManagerFrame, ScreenFrame};
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::net::UnixStream;
    use std::process::Command;
    use std::time::Instant;

    #[test]
    fn control_characters_never_reach_the_screen() {
        assert_eq!(shown("box\x1b[2J\nnamé"), "box?[2J?nam?");
    }

    fn ask(manager: std::net::SocketAddr, key: &str) -> Reply {
        let mut peer = TcpStream::connect(manager).unwrap();
        let request = Request::Connect {
            name: "builder".parse().unwrap(),
            from: "workstation".into(),
            key: key.into(),
        };
        frame::write_frame(&mut peer, &request).unwrap();
        frame::read_frame(&mut peer).unwrap()
    }

    fn shown_request(screen: &mut UnixStream) -> crate::proto::ConnectionRequest {
        loop {
            if let ManagerFrame::Waiting(waiting) = frame::read_frame(screen).unwrap() {
                if let Some(request) = waiting.into_iter().next() {
                    return request;
                }
            }
        }
    }

    #[test]
    fn an_approved_key_is_let_in_without_asking_until_it_is_forgotten() {
        let dir = std::env::temp_dir().join(format!("auxiliary-manager-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let generated = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "agent", "-f"])
            .arg(dir.join("id"))
            .status()
            .unwrap();
        assert!(generated.success());
        let key = fs::read_to_string(dir.join("id.pub")).unwrap();
        let key = key.trim().to_owned();
        fs::write(dir.join("host.pub"), "ssh-ed25519 HOSTKEY root@builder\n").unwrap();

        let sshd = ssh::Sshd {
            authorized_keys: dir.join("authorized_keys"),
            host_key: dir.join("host.pub"),
        };
        let screens = Arc::new(Screens::new(sshd.authorized_keys.clone()));
        let (mut screen, manager_end) = UnixStream::pair().unwrap();
        screens.attach(Box::new(manager_end.try_clone().unwrap()), manager_end);
        let manager = Arc::new(Manager {
            name: "builder".parse().unwrap(),
            sshd,
            screens: Arc::clone(&screens),
            relays: Arc::new(Relays::default()),
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for peer in listener.incoming().flatten() {
                let manager = Arc::clone(&manager);
                std::thread::spawn(move || manager.serve(peer));
            }
        });

        let first = {
            let key = key.clone();
            std::thread::spawn(move || ask(address, &key))
        };
        let request = shown_request(&mut screen);
        assert!(ssh::same_key(&request.key, &key));
        let decision = Decision {
            id: request.id,
            approve: true,
        };
        frame::write_frame(&mut screen, &ScreenFrame::Decide(decision)).unwrap();
        let approved = |remembered| Reply::Approved {
            host_key: "ssh-ed25519 HOSTKEY".into(),
            remembered,
        };
        assert_eq!(first.join().unwrap(), approved(false));
        assert_eq!(ask(address, &key), approved(true));

        let forget = ScreenFrame::Forget { key: key.clone() };
        frame::write_frame(&mut screen, &forget).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while ssh::is_authorized(&dir.join("authorized_keys"), &key) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let again = {
            let key = key.clone();
            std::thread::spawn(move || ask(address, &key))
        };
        let request = shown_request(&mut screen);
        let decision = Decision {
            id: request.id,
            approve: false,
        };
        frame::write_frame(&mut screen, &ScreenFrame::Decide(decision)).unwrap();
        assert_eq!(again.join().unwrap(), Reply::Denied);
        let _ = fs::remove_dir_all(dir);
    }
}
