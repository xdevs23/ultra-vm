// SPDX-License-Identifier: MIT
use std::fmt::Arguments;
use std::io::{self, Write};

pub fn write_line(line: Arguments) {
    write_line_to(&mut io::stderr(), line);
}

pub fn write_line_to(log: &mut impl Write, line: Arguments) {
    let an_unwritable_log_stops_nothing = writeln!(log, "{line}");
    drop(an_unwritable_log_stops_nothing);
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::write_line(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    #[test]
    fn a_line_ends_with_a_newline() {
        let mut log = Vec::new();
        write_line_to(&mut log, format_args!("{} and {}", "one", 2));
        assert_eq!(log, b"one and 2\n");
    }

    #[test]
    fn a_full_disk_under_the_log_loses_the_line_and_nothing_else() {
        let mut full = OpenOptions::new().write(true).open("/dev/full").unwrap();
        assert!(writeln!(full, "a line").is_err());
        write_line_to(&mut full, format_args!("a line"));
    }

    #[test]
    fn a_full_standard_error_does_not_stop_the_program() {
        let ended = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::writes_a_line_to_standard_error"])
            .args(["--include-ignored", "--nocapture"])
            .stderr(OpenOptions::new().write(true).open("/dev/full").unwrap())
            .status()
            .unwrap();
        assert!(ended.success());
    }

    #[test]
    #[ignore = "run by a_full_standard_error_does_not_stop_the_program"]
    fn writes_a_line_to_standard_error() {
        log!("a line for a log that takes {}", "nothing");
    }
}
