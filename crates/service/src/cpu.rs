use serde::{Deserialize, Serialize};
use std::fs;
use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct Times {
    taken: Instant,
    ticks: [u64; STATES],
}

const STATES: usize = 8;

impl Times {
    pub fn read() -> Option<Self> {
        let text = fs::read_to_string("/proc/stat").ok()?;
        Some(Times {
            taken: Instant::now(),
            ticks: parse_ticks(&text)?,
        })
    }
}

fn parse_ticks(text: &str) -> Option<[u64; STATES]> {
    let mut fields = text
        .lines()
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace();
    let mut ticks = [0; STATES];
    for tick in &mut ticks {
        *tick = fields.next()?.parse().ok()?;
    }
    Some(ticks)
}

pub fn cores() -> Option<u32> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let count = text
        .lines()
        .filter(|line| {
            line.strip_prefix("cpu")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .count();
    u32::try_from(count).ok().filter(|count| *count > 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub user: f64,
    pub nice: f64,
    pub system: f64,
    pub idle: f64,
    pub iowait: f64,
    pub irq: f64,
    pub softirq: f64,
    pub steal: f64,
    pub seconds: f64,
}

impl Usage {
    pub fn between(earlier: &Times, later: &Times) -> Option<Self> {
        let spent: [u64; STATES] =
            std::array::from_fn(|state| later.ticks[state].saturating_sub(earlier.ticks[state]));
        let total: u64 = spent.iter().sum();
        if total == 0 {
            return None;
        }
        let pct = |state: usize| spent[state] as f64 * 100.0 / total as f64;
        Some(Usage {
            user: pct(0),
            nice: pct(1),
            system: pct(2),
            idle: pct(3),
            iowait: pct(4),
            irq: pct(5),
            softirq: pct(6),
            steal: pct(7),
            seconds: later.taken.duration_since(earlier.taken).as_secs_f64(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Load {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

impl Load {
    pub fn read() -> Option<Self> {
        parse_load(&fs::read_to_string("/proc/loadavg").ok()?)
    }
}

fn parse_load(text: &str) -> Option<Load> {
    let mut fields = text.split_whitespace().map(str::parse);
    Some(Load {
        one: fields.next()?.ok()?,
        five: fields.next()?.ok()?,
        fifteen: fields.next()?.ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn times(taken: Instant, line: &str) -> Times {
        Times {
            taken,
            ticks: parse_ticks(line).unwrap(),
        }
    }

    #[test]
    fn usage_is_the_share_of_the_ticks_spent_between_readings() {
        let start = Instant::now();
        let earlier = times(start, "cpu  100 0 50 800 10 0 0 0 0 0\ncpu0 1 2 3");
        let later = times(
            start + Duration::from_secs(5),
            "cpu  160 0 70 910 20 0 0 0 0 0\n",
        );
        let usage = Usage::between(&earlier, &later).unwrap();
        assert_eq!(usage.user, 30.0);
        assert_eq!(usage.system, 10.0);
        assert_eq!(usage.idle, 55.0);
        assert_eq!(usage.iowait, 5.0);
        assert_eq!(usage.seconds, 5.0);
    }

    #[test]
    fn no_ticks_between_readings_is_no_usage() {
        let start = Instant::now();
        let reading = times(start, "cpu  1 2 3 4 5 6 7 8\n");
        assert_eq!(Usage::between(&reading, &reading), None);
    }

    #[test]
    fn the_load_average_takes_the_first_three_fields() {
        assert_eq!(
            parse_load("5.20 4.80 3.90 2/1234 5678\n"),
            Some(Load {
                one: 5.2,
                five: 4.8,
                fifteen: 3.9
            })
        );
    }
}
