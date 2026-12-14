// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;

use vm_registry::retention::{
    prune_retained_vms, retain_vm_logs, ExitInfo, ExitReason, ParseExitReasonError,
    ParseVmRoleError, VmRole, DEFAULT_RETENTION,
};

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Retain { vm_dir: PathBuf, info: ExitInfo },
    Prune { vms_dir: PathBuf },
}

#[derive(Debug, PartialEq, Eq)]
enum ArgError {
    MissingCommand,
    UnknownCommand(String),
    MissingOperand(&'static str),
    MissingOption(&'static str),
    MissingValue(&'static str),
    EmptyValue(&'static str),
    InvalidUtf8(&'static str),
    InvalidNumber { flag: &'static str, value: String },
    InvalidRole(ParseVmRoleError),
    InvalidReason(ParseExitReasonError),
    UnknownOption(String),
}

const USAGE: &str = "usage:\n  \
  isolated-vm-logs retain <vm_dir> --vm-id ID --reason REASON [--project PATH] [--role ROLE] [--status CODE]\n  \
  isolated-vm-logs prune <vms_dir>";

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCommand => f.write_str(USAGE),
            Self::UnknownCommand(cmd) => write!(f, "unknown subcommand: {cmd}\n{USAGE}"),
            Self::MissingOperand(name) => write!(f, "missing {name}\n{USAGE}"),
            Self::MissingOption(flag) => write!(f, "missing required option {flag}\n{USAGE}"),
            Self::MissingValue(flag) => write!(f, "missing value for {flag}"),
            Self::EmptyValue(flag) => write!(f, "empty value for {flag}"),
            Self::InvalidUtf8(item) => write!(f, "invalid UTF-8 for {item}"),
            Self::InvalidNumber { flag, value } => write!(f, "invalid {flag} value: {value}"),
            Self::InvalidRole(error) => write!(f, "{error}"),
            Self::InvalidReason(error) => write!(f, "{error}"),
            Self::UnknownOption(opt) => write!(f, "unknown option: {opt}\n{USAGE}"),
        }
    }
}

fn next_utf8(
    args: &mut impl Iterator<Item = OsString>,
    flag: &'static str,
) -> Result<String, ArgError> {
    let raw = args.next().ok_or(ArgError::MissingValue(flag))?;
    raw.into_string().map_err(|_| ArgError::InvalidUtf8(flag))
}

fn parse_retain_args(mut args: impl Iterator<Item = OsString>) -> Result<Action, ArgError> {
    let vm_dir = PathBuf::from(args.next().ok_or(ArgError::MissingOperand("<vm_dir>"))?);
    let mut vm_id = None;
    let mut project = None;
    let mut role = None;
    let mut exit_status = None;
    let mut reason = None;

    while let Some(flag_os) = args.next() {
        let flag = flag_os
            .into_string()
            .map_err(|_| ArgError::InvalidUtf8("option"))?;
        match flag.as_str() {
            "--vm-id" => {
                let value = next_utf8(&mut args, "--vm-id")?;
                if value.is_empty() {
                    return Err(ArgError::EmptyValue("--vm-id"));
                }
                vm_id = Some(value);
            }
            "--project" => {
                let value = next_utf8(&mut args, "--project")?;
                project = (!value.is_empty()).then_some(value);
            }
            "--role" => {
                let value = next_utf8(&mut args, "--role")?;
                role = Some(VmRole::from_str(&value).map_err(ArgError::InvalidRole)?);
            }
            "--status" => {
                let value = next_utf8(&mut args, "--status")?;
                let code = value.parse::<i32>().map_err(|_| ArgError::InvalidNumber {
                    flag: "--status",
                    value,
                })?;
                exit_status = Some(code);
            }
            "--reason" => {
                let value = next_utf8(&mut args, "--reason")?;
                reason = Some(ExitReason::from_str(&value).map_err(ArgError::InvalidReason)?);
            }
            other => return Err(ArgError::UnknownOption(other.to_owned())),
        }
    }

    let vm_id = vm_id.ok_or(ArgError::MissingOption("--vm-id"))?;
    let reason = reason.ok_or(ArgError::MissingOption("--reason"))?;

    Ok(Action::Retain {
        vm_dir,
        info: ExitInfo {
            vm_id,
            project,
            role,
            exit_status,
            reason,
        },
    })
}

fn parse_prune_args(mut args: impl Iterator<Item = OsString>) -> Result<Action, ArgError> {
    let vms_dir = PathBuf::from(args.next().ok_or(ArgError::MissingOperand("<vms_dir>"))?);
    if let Some(extra) = args.next() {
        let flag = extra
            .into_string()
            .map_err(|_| ArgError::InvalidUtf8("option"))?;
        return Err(ArgError::UnknownOption(flag));
    }
    Ok(Action::Prune { vms_dir })
}

fn parse_args(mut args: impl Iterator<Item = OsString>) -> Result<Action, ArgError> {
    let command = args
        .next()
        .ok_or(ArgError::MissingCommand)?
        .into_string()
        .map_err(|_| ArgError::InvalidUtf8("subcommand"))?;

    match command.as_str() {
        "retain" => parse_retain_args(args),
        "prune" => parse_prune_args(args),
        other => Err(ArgError::UnknownCommand(other.to_owned())),
    }
}

fn main() -> ExitCode {
    let action = match parse_args(std::env::args_os().skip(1)) {
        Ok(action) => action,
        Err(error) => {
            eprintln!("isolated-vm-logs: {error}");
            return ExitCode::from(2);
        }
    };

    let result = match action {
        Action::Retain { vm_dir, info } => retain_vm_logs(&vm_dir, &info),
        Action::Prune { vms_dir } => prune_retained_vms(&vms_dir, DEFAULT_RETENTION).map(|_| ()),
    };

    if let Err(error) = result {
        eprintln!("isolated-vm-logs: {error}");
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(items: &[&str]) -> impl Iterator<Item = OsString> {
        items
            .iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_retain_with_all_options() {
        let action = parse_args(os_args(&[
            "retain",
            "/tmp/vms/abc",
            "--vm-id",
            "abc",
            "--project",
            "/work/app",
            "--role",
            "project",
            "--status",
            "143",
            "--reason",
            "terminated",
        ]));
        assert_eq!(
            action,
            Ok(Action::Retain {
                vm_dir: PathBuf::from("/tmp/vms/abc"),
                info: ExitInfo {
                    vm_id: "abc".to_owned(),
                    project: Some("/work/app".to_owned()),
                    role: Some(VmRole::Project),
                    exit_status: Some(143),
                    reason: ExitReason::Terminated,
                },
            })
        );
    }

    #[test]
    fn rejects_unknown_reason_role_and_missing_vm_id() {
        assert!(matches!(
            parse_args(os_args(&[
                "retain",
                "/tmp/vms/abc",
                "--vm-id",
                "abc",
                "--reason",
                "unknown-reason",
            ])),
            Err(ArgError::InvalidReason(_))
        ));
        assert!(matches!(
            parse_args(os_args(&[
                "retain",
                "/tmp/vms/abc",
                "--vm-id",
                "abc",
                "--role",
                "unknown-role",
                "--reason",
                "exited",
            ])),
            Err(ArgError::InvalidRole(_))
        ));
        assert!(matches!(
            parse_args(os_args(&["retain", "/tmp/vms/abc", "--reason", "exited"])),
            Err(ArgError::MissingOption("--vm-id"))
        ));
        assert!(matches!(
            parse_args(os_args(&[
                "retain",
                "/tmp/vms/abc",
                "--vm-id",
                "",
                "--reason",
                "exited",
            ])),
            Err(ArgError::EmptyValue("--vm-id"))
        ));
    }

    #[test]
    fn parses_prune_and_rejects_extra_options() {
        assert_eq!(
            parse_args(os_args(&["prune", "/tmp/vms"])),
            Ok(Action::Prune {
                vms_dir: PathBuf::from("/tmp/vms"),
            })
        );
        assert!(matches!(
            parse_args(os_args(&["prune", "/tmp/vms", "--max-age-secs", "60"])),
            Err(ArgError::UnknownOption(_))
        ));
    }
}
