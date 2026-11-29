use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Debug, Clone, Copy)]
pub enum Resource {
    Cpu,
    Memory,
    Io,
}

impl Resource {
    fn path(self) -> &'static str {
        match self {
            Resource::Cpu => "/proc/pressure/cpu",
            Resource::Memory => "/proc/pressure/memory",
            Resource::Io => "/proc/pressure/io",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stall {
    pub some: f64,
    pub full: Option<f64>,
}

impl Stall {
    pub fn read(resource: Resource) -> Option<Self> {
        parse(&fs::read_to_string(resource.path()).ok()?)
    }
}

pub fn every_task_stalled_micros(resource: Resource) -> Option<u64> {
    full_total(&fs::read_to_string(resource.path()).ok()?)
}

fn full_total(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("full "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("total="))?
        .parse()
        .ok()
}

fn parse(text: &str) -> Option<Stall> {
    let avg10 = |kind: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(kind))?
            .split_whitespace()
            .find_map(|field| field.strip_prefix("avg10="))?
            .parse()
            .ok()
    };
    Some(Stall {
        some: avg10("some ")?,
        full: avg10("full "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_lines_are_read() {
        let text = "some avg10=12.50 avg60=3.00 avg300=1.00 total=10\n\
                    full avg10=0.25 avg60=0.00 avg300=0.00 total=2\n";
        assert_eq!(
            parse(text),
            Some(Stall {
                some: 12.5,
                full: Some(0.25)
            })
        );
    }

    #[test]
    fn a_missing_full_line_leaves_full_absent() {
        let text = "some avg10=1.00 avg60=0.00 avg300=0.00 total=1\n";
        assert_eq!(parse(text).and_then(|stall| stall.full), None);
    }

    #[test]
    fn the_total_stall_of_every_task_is_read_in_microseconds() {
        let text = "some avg10=12.50 avg60=3.00 avg300=1.00 total=10\n\
                    full avg10=0.25 avg60=0.00 avg300=0.00 total=2\n";
        assert_eq!(full_total(text), Some(2));
    }
}
