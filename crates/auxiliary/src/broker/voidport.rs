use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;

pub struct Control {
    program: PathBuf,
    leading: Vec<OsString>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Envelope<T> {
    Ok { result: T },
    Error { error: Failure },
}

#[derive(Deserialize)]
struct Failure {
    message: String,
}

#[derive(Deserialize)]
struct Ignored {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareMode {
    Rw,
    Ro,
    Hidden,
    Immutable,
}

impl ShareMode {
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Rw => &["--mode", "rw"],
            Self::Ro => &["--mode", "ro"],
            Self::Hidden => &["--mode", "hidden"],
            Self::Immutable => &["--immutable"],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Rule {
    pub path: String,
    pub mode: ShareMode,
    #[serde(default, rename = "match")]
    pub pattern: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub names_file: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Resolution {
    Host { mode: ShareMode, host_path: String },
    Synthesized {},
    Absent {},
}

#[derive(Deserialize)]
struct Resolved {
    resolution: Resolution,
}

#[derive(Deserialize)]
struct Shown {
    namespace: Namespace,
}

#[derive(Deserialize)]
struct Namespace {
    #[serde(default)]
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
struct Listening {
    listener: Listener,
}

#[derive(Deserialize)]
struct Listener {
    endpoint: String,
}

impl Control {
    pub fn new(socket: impl AsRef<OsStr>) -> Self {
        Self {
            program: "voidport-ctl".into(),
            leading: vec!["--socket".into(), socket.as_ref().into()],
        }
    }

    pub fn file_server(tool: impl Into<PathBuf>) -> Self {
        Self {
            program: tool.into(),
            leading: vec!["ctl".into()],
        }
    }

    fn call<T: DeserializeOwned>(&self, arguments: &[&str]) -> Result<T, String> {
        let program = self.program.display();
        let output = Command::new(&self.program)
            .args(&self.leading)
            .arg("--json")
            .args(arguments)
            .output()
            .map_err(|error| format!("{program}: {error}"))?;
        match serde_json::from_slice(&output.stdout) {
            Ok(Envelope::Ok { result }) => Ok(result),
            Ok(Envelope::Error { error }) => Err(error.message),
            Err(error) => Err(format!(
                "{program} {}: {error}: {}",
                arguments[..arguments.len().min(2)].join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        }
    }

    pub fn answers(&self) -> bool {
        self.call::<Ignored>(&["info"]).is_ok()
    }

    pub fn resolve(&self, namespace: &str, path: &str) -> Result<Resolution, String> {
        self.call::<Resolved>(&["resolve", namespace, path])
            .map(|resolved| resolved.resolution)
    }

    pub fn rules(&self, namespace: &str) -> Result<Vec<Rule>, String> {
        self.call::<Shown>(&["namespace", "show", namespace])
            .map(|shown| shown.namespace.rules)
    }

    pub fn create_namespace(&self, namespace: &str) -> Result<(), String> {
        self.call::<Ignored>(&[
            "namespace",
            "create",
            "--ownership",
            "map",
            "--uid-map",
            "uid:0",
            "--gid-map",
            "gid:0",
            "--unmapped",
            "passthrough",
            namespace,
        ])
        .map(drop)
    }

    pub fn add_rule(&self, namespace: &str, rule: &Rule) -> Result<(), String> {
        let mut arguments = vec!["rule", "add", namespace, &rule.path];
        arguments.extend(rule.mode.arguments());
        if let Some(pattern) = &rule.pattern {
            arguments.extend(["--match", pattern]);
        }
        if let Some(target) = &rule.target {
            arguments.extend(["--target", target]);
        }
        if let Some(names_file) = &rule.names_file {
            arguments.extend(["--names-file", names_file]);
        }
        self.call::<Ignored>(&arguments).map(drop)
    }

    pub fn remove_rule(&self, namespace: &str, rule: &Rule) -> Result<(), String> {
        let mut arguments = vec!["rule", "remove", namespace, &rule.path];
        if let Some(pattern) = &rule.pattern {
            arguments.extend(["--match", pattern]);
        }
        if let Some(names_file) = &rule.names_file {
            arguments.extend(["--names-file", names_file]);
        }
        self.call::<Ignored>(&arguments).map(drop)
    }

    pub fn listen(&self, address: SocketAddr) -> Result<u16, String> {
        let address = address.to_string();
        let listening: Listening = self.call(&["listener", "add", "--addr", &address])?;
        listening
            .listener
            .endpoint
            .parse::<SocketAddr>()
            .map(|address| address.port())
            .map_err(|error| format!("{}: {error}", listening.listener.endpoint))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_file_server_is_reached_through_the_ctl_command_of_its_tool() {
        let root = std::env::temp_dir().join(format!("voidport-tool-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let tool = root.join("isolated-vm-file-server");
        fs::write(
            &tool,
            r#"#!/bin/sh
[ "$*" = "ctl --json namespace show ns" ] || { echo "unexpected: $*" >&2; exit 1; }
echo '{"status":"ok","result":{"namespace":{"rules":[{"path":"/p","mode":"ro"}]}}}'
"#,
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let rules = Control::file_server(&tool).rules("ns");
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(rules.unwrap()[0].mode, ShareMode::Ro);
    }

    fn arguments_received_by_the_tool(name: &str, call: impl FnOnce(&Control)) -> String {
        let root = std::env::temp_dir().join(format!("voidport-{name}-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let tool = root.join("isolated-vm-file-server");
        let received = root.join("received");
        fs::write(
            &tool,
            format!(
                "#!/bin/sh\nprintf '%s' \"$*\" > {}\necho '{{\"status\":\"ok\",\"result\":{{}}}}'\n",
                received.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        call(&Control::file_server(&tool));
        let arguments = fs::read_to_string(&received).unwrap();
        fs::remove_dir_all(&root).unwrap();
        arguments
    }

    fn allowlist() -> Rule {
        Rule {
            path: "/nix/store".into(),
            mode: ShareMode::Immutable,
            pattern: None,
            target: Some("/nix/store".into()),
            names_file: Some("/closure/store-paths".into()),
        }
    }

    #[test]
    fn an_allowlist_rule_is_added_immutable_with_its_names_file() {
        let arguments = arguments_received_by_the_tool("add-allowlist", |control| {
            control.add_rule("ns", &allowlist()).unwrap();
        });
        assert_eq!(
            arguments,
            "ctl --json rule add ns /nix/store --immutable --target /nix/store \
             --names-file /closure/store-paths"
        );
    }

    #[test]
    fn a_rule_of_any_other_mode_is_added_with_that_mode() {
        for (mode, name) in [
            (ShareMode::Rw, "rw"),
            (ShareMode::Ro, "ro"),
            (ShareMode::Hidden, "hidden"),
        ] {
            let rule = Rule {
                path: "/p".into(),
                mode,
                pattern: None,
                target: None,
                names_file: None,
            };
            let arguments = arguments_received_by_the_tool(&format!("add-{name}"), |control| {
                control.add_rule("ns", &rule).unwrap();
            });
            assert_eq!(
                arguments,
                format!("ctl --json rule add ns /p --mode {name}")
            );
        }
    }

    #[test]
    fn an_allowlist_rule_is_removed_by_its_names_file() {
        let arguments = arguments_received_by_the_tool("remove-allowlist", |control| {
            control.remove_rule("ns", &allowlist()).unwrap();
        });
        assert_eq!(
            arguments,
            "ctl --json rule remove ns /nix/store --names-file /closure/store-paths"
        );
    }

    #[test]
    fn the_replies_of_the_server_are_read_as_it_writes_them() {
        let resolved: Envelope<Resolved> = serde_json::from_str(
            r#"{"status":"ok","result":{"reply":"resolution","resolution":{"kind":"host","mode":"ro","host_path":"/srv/p/src"}}}"#,
        )
        .unwrap();
        let Envelope::Ok { result } = resolved else {
            panic!("an ok envelope")
        };
        assert_eq!(
            result.resolution,
            Resolution::Host {
                mode: ShareMode::Ro,
                host_path: "/srv/p/src".into()
            }
        );

        let immutable: Envelope<Resolved> = serde_json::from_str(
            r#"{"status":"ok","result":{"reply":"resolution","resolution":{"kind":"host","mode":"immutable","host_path":"/nix/store/abc-listed"}}}"#,
        )
        .unwrap();
        let Envelope::Ok { result } = immutable else {
            panic!("an ok envelope")
        };
        assert_eq!(
            result.resolution,
            Resolution::Host {
                mode: ShareMode::Immutable,
                host_path: "/nix/store/abc-listed".into()
            }
        );

        let shown: Envelope<Shown> = serde_json::from_str(
            r#"{"status":"ok","result":{"reply":"namespace","namespace":{"name":"share","rules":[{"path":"/p","mode":"rw","target":"/p"},{"path":"/p","mode":"hidden","match":".env*"}]}}}"#,
        )
        .unwrap();
        let Envelope::Ok { result } = shown else {
            panic!("an ok envelope")
        };
        assert_eq!(result.namespace.rules[1].pattern.as_deref(), Some(".env*"));

        let allowlisted: Envelope<Shown> = serde_json::from_str(
            r#"{"status":"ok","result":{"reply":"namespace","namespace":{"name":"vm","rules":[{"path":"/nix/store","mode":"rw","target":"/vms/a/nix-store"},{"path":"/nix/store","mode":"immutable","target":"/nix/store","names_file":"/closure/store-paths"}]}}}"#,
        )
        .unwrap();
        let Envelope::Ok { result } = allowlisted else {
            panic!("an ok envelope")
        };
        assert_eq!(result.namespace.rules[0].names_file, None);
        assert_eq!(result.namespace.rules[1].mode, ShareMode::Immutable);
        assert_eq!(
            result.namespace.rules[1].names_file.as_deref(),
            Some("/closure/store-paths")
        );

        let empty: Envelope<Shown> = serde_json::from_str(
            r#"{"status":"ok","result":{"reply":"namespace","namespace":{"name":"x","auth":"none"}}}"#,
        )
        .unwrap();
        assert!(matches!(empty, Envelope::Ok { result } if result.namespace.rules.is_empty()));

        let refused: Envelope<Ignored> = serde_json::from_str(
            r#"{"status":"error","error":{"code":"not-found","message":"no namespace \"x\""}}"#,
        )
        .unwrap();
        assert!(
            matches!(refused, Envelope::Error { error } if error.message.contains("no namespace"))
        );
    }
}
