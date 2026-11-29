use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone)]
pub struct ExitLog {
    path: PathBuf,
}

impl ExitLog {
    pub fn in_vm_dir(vm_dir: &Path) -> Self {
        Self {
            path: vm_dir.join("attach.log"),
        }
    }

    pub fn record(&self, message: &str) {
        let line = format!(
            "{} {message}\n",
            humantime::format_rfc3339_seconds(SystemTime::now())
        );
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .and_then(|mut file| file.write_all(line.as_bytes()));
    }

    pub fn record_panics(self) {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            self.record(&info.to_string());
            report(info);
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn every_message_is_appended_with_its_time() {
        let dir = std::env::temp_dir().join(format!("exit-log-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = ExitLog::in_vm_dir(&dir);
        log.record("first");
        log.record("second");
        let text = fs::read_to_string(dir.join("attach.log")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("Z first"), "{text}");
        assert!(lines[1].ends_with("Z second"), "{text}");
    }
}
