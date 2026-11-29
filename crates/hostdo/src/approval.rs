use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approved,
    Denied { reason: Option<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum Prompt {
    Input(String),
    Notification(String),
}

impl Prompt {
    pub fn text(&self) -> &str {
        match self {
            Self::Input(text) | Self::Notification(text) => text,
        }
    }

    pub fn needs_answer(&self) -> bool {
        matches!(self, Self::Input(_))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub id: String,
    pub vm_id: String,
    pub project: String,
    pub cwd: String,
    pub description: String,
    pub reason: String,
    pub command: String,
    #[serde(default)]
    pub detached: bool,
    #[serde(default)]
    pub prompt: Option<Prompt>,
}

#[derive(Clone)]
pub struct Inbox {
    dir: PathBuf,
}

pub struct PromptRequest {
    inbox: Inbox,
    id: String,
    _lease: Flock<fs::File>,
}

impl Drop for PromptRequest {
    fn drop(&mut self) {
        self.inbox.withdraw(&self.id);
    }
}

impl Inbox {
    pub fn open(vm_dir: &Path) -> io::Result<Self> {
        let dir = vm_dir.join("hostdo");
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(".lock"))
        {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn mark_ready(&self) -> io::Result<()> {
        fs::write(self.dir.join("ready"), "ready\n")
    }

    pub fn publish(&self, pending: &Pending) -> io::Result<()> {
        let _lock = self.lock()?;
        self.publish_locked(pending)
    }

    pub fn publish_prompt(&self, pending: &Pending, context: &Path) -> io::Result<PromptRequest> {
        let lock = self.lock()?;
        fs::metadata(context)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.lease_path(&pending.id))?;
        let lease = Flock::lock(file, FlockArg::LockExclusive)
            .map_err(|(_, error)| io::Error::from(error))?;
        let request = PromptRequest {
            inbox: self.clone(),
            id: pending.id.clone(),
            _lease: lease,
        };
        let result = self.publish_locked(pending);
        drop(lock);
        result?;
        Ok(request)
    }

    fn prompt_alive(&self, id: &str) -> io::Result<bool> {
        let file = match fs::File::open(self.lease_path(id)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match Flock::lock(file, FlockArg::LockSharedNonblock) {
            Ok(_) => Ok(false),
            Err((_, nix::errno::Errno::EWOULDBLOCK)) => Ok(true),
            Err((_, error)) => Err(error.into()),
        }
    }

    fn publish_locked(&self, pending: &Pending) -> io::Result<()> {
        let path = self.request_path(&pending.id);
        let temporary = self.dir.join(format!(".{}.partial", pending.id));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        serde_json::to_writer(&mut file, pending).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &path)
    }

    pub fn decision(&self, id: &str) -> Option<Decision> {
        serde_json::from_str(&fs::read_to_string(self.decision_path(id)).ok()?).ok()
    }

    pub fn withdraw(&self, id: &str) {
        let Ok(_lock) = self.lock() else { return };
        self.withdraw_locked(id);
    }

    fn withdraw_locked(&self, id: &str) {
        let _ = fs::remove_file(self.request_path(id));
        let _ = fs::remove_file(self.decision_path(id));
        let _ = fs::remove_file(self.lease_path(id));
        let _ = fs::remove_file(self.dir.join(format!(".{id}.answer")));
    }

    pub fn pending(&self) -> Vec<Pending> {
        let Ok(_lock) = self.lock() else {
            return Vec::new();
        };
        let mut found: Vec<(SystemTime, Pending)> = Vec::new();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|e| e.as_bytes()) != Some(b"json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(pending) = serde_json::from_str::<Pending>(&text) else {
                continue;
            };
            if pending.prompt.is_some() && self.prompt_alive(&pending.id).is_ok_and(|alive| !alive)
            {
                self.withdraw_locked(&pending.id);
                continue;
            }
            if self.decision_path(&pending.id).exists() {
                continue;
            }
            let at = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            found.push((at, pending));
        }
        found.sort_by_key(|(at, _)| *at);
        found.into_iter().map(|(_, pending)| pending).collect()
    }

    fn lock(&self) -> io::Result<Flock<fs::File>> {
        let file = fs::File::open(self.dir.join(".lock"))?;
        Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, error)| error.into())
    }

    pub fn withdraw_commands(&self) {
        let Ok(_lock) = self.lock() else { return };
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let requests = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|path| fs::read(path).ok())
            .filter_map(|text| serde_json::from_slice::<Pending>(&text).ok());
        for request in requests.filter(|request| request.prompt.is_none()) {
            self.withdraw_locked(&request.id);
        }
    }

    pub(crate) fn withdraw_group(&self, prefix: &str) {
        let Ok(_lock) = self.lock() else { return };
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.trim_start_matches('.').starts_with(prefix) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    pub fn decide(&self, id: &str, decision: &Decision) -> io::Result<bool> {
        self.record(
            id,
            &serde_json::to_string(decision).map_err(io::Error::other)?,
        )
    }

    fn record(&self, id: &str, outcome: &str) -> io::Result<bool> {
        let _lock = self.lock()?;
        if !self.request_path(id).is_file() || self.decision_path(id).exists() {
            return Ok(false);
        }
        let pending: Pending =
            serde_json::from_slice(&fs::read(self.request_path(id))?).map_err(io::Error::other)?;
        if pending.prompt.is_some() && !self.prompt_alive(id)? {
            self.withdraw_locked(id);
            return Ok(false);
        }
        let temporary = self.dir.join(format!(".{id}.answer"));
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(outcome.as_bytes())?;
            file.write_all(b"\n")?;
            fs::rename(&temporary, self.decision_path(id))?;
            Ok(true)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }

    pub fn answer(&self, id: &str, answer: Option<&str>) -> io::Result<bool> {
        self.record(
            id,
            &serde_json::to_string(&answer).map_err(io::Error::other)?,
        )
    }

    pub fn response(&self, id: &str) -> Option<Option<String>> {
        serde_json::from_str(&fs::read_to_string(self.decision_path(id)).ok()?).ok()
    }

    fn lease_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.lease"))
    }

    fn request_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn decision_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.decision"))
    }
}

pub fn quote(arg: &[u8]) -> String {
    let printable = |byte: &u8| (0x20..=0x7e).contains(byte);
    let bare = arg
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(byte));

    if bare && !arg.is_empty() {
        return String::from_utf8_lossy(arg).into_owned();
    }
    if arg.iter().all(printable) {
        return format!("'{}'", String::from_utf8_lossy(arg).replace('\'', r"'\''"));
    }
    let escaped: String = arg
        .iter()
        .map(|byte| match byte {
            b'\'' => r"\'".to_owned(),
            b'\\' => r"\\".to_owned(),
            byte if printable(byte) => (*byte as char).to_string(),
            byte => format!("\\x{byte:02x}"),
        })
        .collect();
    format!("$'{escaped}'")
}

pub fn plain(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            '\\' => r"\\".to_owned(),
            ' '..='~' => character.to_string(),
            other => other.escape_unicode().to_string(),
        })
        .collect()
}

pub fn render_command(argv: &[Vec<u8>]) -> String {
    argv.iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn request_id(counter: u64) -> String {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    format!("{micros:x}-{}-{counter:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_arguments_are_shown_as_themselves() {
        assert_eq!(quote(b"git"), "git");
        assert_eq!(quote(b"/srv/data-1.txt"), "/srv/data-1.txt");
    }

    #[test]
    fn spaces_and_quotes_are_quoted() {
        assert_eq!(quote(b"two words"), "'two words'");
        assert_eq!(quote(b"it's"), r"'it'\''s'");
        assert_eq!(quote(b""), "''");
    }

    #[test]
    fn control_bytes_never_reach_the_terminal() {
        let rendered = quote(b"a\x1b[2Jb\nc");
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\n'));
        assert_eq!(rendered, r"$'a\x1b[2Jb\x0ac'");
    }

    #[test]
    fn bytes_that_are_not_text_are_escaped() {
        assert_eq!(quote(b"caf\xff"), r"$'caf\xff'");
    }

    #[test]
    fn prose_is_shown_as_written() {
        assert_eq!(
            plain("Push the fix, it's reviewed"),
            "Push the fix, it's reviewed"
        );
    }

    #[test]
    fn control_characters_in_prose_never_reach_the_terminal() {
        let rendered = plain("a\x1b[2Jb\nc\u{202e}d\\u{1b}");
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\n'));
        assert!(!rendered.contains('\u{202e}'));
        assert_eq!(rendered, r"a\u{1b}[2Jb\u{a}c\u{202e}d\\u{1b}");
    }

    #[test]
    fn a_command_is_rendered_argument_by_argument() {
        let argv = vec![b"git".to_vec(), b"push".to_vec(), b"my remote".to_vec()];
        assert_eq!(render_command(&argv), "git push 'my remote'");
    }
}
