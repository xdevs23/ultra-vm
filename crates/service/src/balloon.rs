use crate::host;
use crate::log;
use crate::qmp::Qmp;
use crate::release::Requester;
use serde_json::json;
use std::time::{Duration, Instant};

const MIB: i64 = 1 << 20;

const MIN_STEP: i64 = 512 * MIB;

const MIN_GAIN: i64 = 256 * MIB;

const MAX_STEP: i64 = 8 * 1024 * MIB;

const INFLIGHT_TICKS: u32 = 8;

const HOLD_TICKS: u32 = 20;

const DEFLATE_EVERY: Duration = Duration::from_secs(600);

pub const STATS_EVERY: Duration = Duration::from_secs(5);

const BALLOON_PATH: &str = "/machine/peripheral/balloon0";

pub struct Config {
    pub qemu_pid: u32,
    pub ceiling: i64,
    pub headroom: i64,
    pub inflate_pct: i64,
}

pub struct Balloon {
    config: Config,
    prev_target: i64,
    prev_step: i64,
    prev_rss: i64,
    prev_used: i64,
    inflight: u32,
    hold_ticks: u32,
    yield_pct: i64,
    next_deflate: Instant,
    started: bool,
    actual: Option<i64>,
}

struct GuestStats {
    free: i64,
    total: i64,
    available: Option<i64>,
    updated: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Release {
    Stale,
    Nothing,
    Target(i64),
}

struct Gap {
    rss: i64,
    guest_used: i64,
    resident_slack: i64,
}

impl Balloon {
    pub fn new(config: Config) -> Self {
        Balloon {
            config,
            prev_target: 0,
            prev_step: 0,
            prev_rss: 0,
            prev_used: 0,
            inflight: 0,
            hold_ticks: 0,
            yield_pct: 100,
            next_deflate: Instant::now() + DEFLATE_EVERY,
            started: false,
            actual: None,
        }
    }

    pub fn monitor(&mut self, control: &str) -> Option<Qmp> {
        let mut qmp = Qmp::connect(control).ok()?;
        if !self.started {
            self.start(&mut qmp);
            self.started = true;
        }
        Some(qmp)
    }

    fn start(&self, qmp: &mut Qmp) {
        let set = json!({ "path": BALLOON_PATH, "property": "guest-stats-polling-interval", "value": STATS_EVERY.as_secs() });
        if let Err(error) = qmp.execute("qom-set", set) {
            log!("balloon: could not start the guest statistics: {error}");
        }
    }

    pub fn actual(&mut self, qmp: &mut Qmp) -> Option<i64> {
        let actual = qmp
            .execute("query-balloon", json!({}))
            .ok()?
            .get("actual")?
            .as_i64()?;
        self.actual = Some(actual);
        Some(actual)
    }

    pub fn ballooned(&self) -> Option<i64> {
        self.actual
            .map(|actual| (self.config.ceiling - actual).max(0))
    }

    pub fn give_back(&mut self, qmp: &mut Qmp, amount: i64, below: Option<i64>) -> Option<i64> {
        let current = self.actual(qmp)?;
        let base = below.map_or(current, |below| below.min(current));
        let target = (base - amount).max(self.config.headroom * 2);
        if target >= current {
            return None;
        }
        log!(
            "balloon: inflating by {} MiB to take back the memory of a process stopped for the host",
            (current - target) / MIB
        );
        self.set(qmp, target);
        Some(target)
    }

    pub fn release(&mut self, qmp: &mut Qmp, after: i64, requester: &Requester) -> Release {
        let Some(stats) = guest_stats(qmp) else {
            return Release::Stale;
        };
        if stats.updated <= after {
            return Release::Stale;
        }
        let Some(current) = self.actual(qmp) else {
            return Release::Stale;
        };
        let basis = stats.available.unwrap_or(stats.free);
        let slack = basis - self.config.headroom;
        let Some(gap) = self.gap(&stats, current, basis) else {
            return Release::Nothing;
        };
        let step = gap.resident_slack.min(slack).min(MAX_STEP);
        if step < MIN_STEP {
            return Release::Nothing;
        }
        let target = (current - step).max(self.config.headroom * 2);
        if target >= current {
            return Release::Nothing;
        }
        let releasing = (current - target) / MIB;
        let gap_mib = gap.resident_slack / MIB;
        match requester {
            Requester::Session(_) => {
                log!("balloon: releasing {releasing} MiB of a {gap_mib} MiB gap, as the session asked")
            }
            Requester::Rescue(_) => log!(
                "balloon: releasing {releasing} MiB of a {gap_mib} MiB gap, after a process was stopped for the host"
            ),
        }
        self.inflate(qmp, target, current - target, &gap);
        Release::Target(target)
    }

    fn gap(&self, stats: &GuestStats, current: i64, basis: i64) -> Option<Gap> {
        let rss = host::resident_bytes(self.config.qemu_pid)?;
        let ballooned = (self.config.ceiling - current).max(0);
        let guest_used = (stats.total - basis - ballooned).max(0);
        Some(Gap {
            rss,
            guest_used,
            resident_slack: rss - guest_used,
        })
    }

    fn inflate(&mut self, qmp: &mut Qmp, target: i64, step: i64, gap: &Gap) {
        self.set(qmp, target);
        self.prev_target = target;
        self.prev_step = step;
        self.prev_rss = gap.rss;
        self.prev_used = gap.guest_used;
        self.inflight = 0;
    }

    pub fn note_pressure(&mut self, pressure: bool, now: Instant) {
        if pressure {
            self.next_deflate = now + DEFLATE_EVERY;
        }
    }

    pub fn tick(&mut self, qmp: &mut Qmp, now: Instant) {
        let Some(stats) = guest_stats(qmp) else {
            return;
        };
        let Some(current) = self.actual(qmp) else {
            return;
        };
        let Config {
            ceiling, headroom, ..
        } = self.config;

        let basis = stats.available.unwrap_or(stats.free);

        if stats.free < headroom / 2 {
            if current < ceiling {
                log!(
                    "balloon: guest tight ({} MiB free); deflating to the full ceiling",
                    stats.free / MIB
                );
                self.set(qmp, ceiling);
            }
            return;
        }

        if now >= self.next_deflate {
            self.next_deflate = now + DEFLATE_EVERY;
            let ballooned = ceiling - current;
            if ballooned > 0 {
                log!(
                    "balloon: host calm for ten minutes; deflating by {} MiB, half of the {} MiB ballooned",
                    ballooned / 2 / MIB,
                    ballooned / MIB
                );
                self.set(qmp, current + ballooned / 2);
                self.prev_target = 0;
                self.prev_step = 0;
                self.inflight = 0;
                return;
            }
        }

        let slack = basis - headroom;
        if slack < MIN_STEP {
            return;
        }

        let Some(gap) = self.gap(&stats, current, basis) else {
            return;
        };
        let Gap {
            rss,
            guest_used,
            resident_slack,
        } = gap;

        if self.prev_target > 0 {
            if current <= self.prev_target + MIN_STEP {
                let gain = (self.prev_rss - rss) + (guest_used - self.prev_used);
                let observed = (gain * 100 / self.prev_step).clamp(0, 100);
                self.yield_pct = ((self.yield_pct + observed) / 2).max(5);
                self.prev_target = 0;
                self.prev_step = 0;
                self.inflight = 0;
            } else {
                self.inflight += 1;
                if self.inflight >= INFLIGHT_TICKS {
                    self.prev_target = 0;
                    self.inflight = 0;
                    log!(
                        "balloon: the guest did not hand over what was asked; {} MiB of gap left",
                        resident_slack / MIB
                    );
                }
                return;
            }
        }

        if host::used_pct().is_none_or(|used| used < self.config.inflate_pct) {
            return;
        }
        if resident_slack < MIN_STEP {
            return;
        }

        let step = (resident_slack * self.yield_pct / 100)
            .max(MIN_GAIN * 100 / self.yield_pct)
            .min(resident_slack)
            .min(slack)
            .min(MAX_STEP);

        if step * self.yield_pct / 100 < MIN_GAIN {
            self.hold_ticks += 1;
            if self.hold_ticks < HOLD_TICKS {
                return;
            }
            self.hold_ticks = 0;
            self.yield_pct = (self.yield_pct * 2).min(100);
            log!(
                "balloon: held at {} MiB of gap; re-probing at an assumed {}% yield",
                resident_slack / MIB,
                self.yield_pct
            );
            return;
        }
        self.hold_ticks = 0;

        let target = (current - step).max(headroom * 2);
        if target >= current {
            return;
        }

        log!(
            "balloon: trimming {} MiB of a {} MiB gap (guest uses {} MiB, qemu holds {} MiB, yield {}%)",
            step / MIB,
            resident_slack / MIB,
            guest_used / MIB,
            rss / MIB,
            self.yield_pct
        );
        self.inflate(qmp, target, step, &gap);
    }

    fn set(&self, qmp: &mut Qmp, target: i64) {
        if let Err(error) = qmp.execute("balloon", json!({ "value": target })) {
            log!("balloon: setting the target failed: {error}");
        }
    }
}

fn guest_stats(qmp: &mut Qmp) -> Option<GuestStats> {
    let reply = qmp
        .execute(
            "qom-get",
            json!({ "path": BALLOON_PATH, "property": "guest-stats" }),
        )
        .ok()?;
    let updated = reply.get("last-update")?.as_i64()?;
    if updated <= 0 {
        return None;
    }
    let stats = reply.get("stats")?;
    let read = |key: &str| stats.get(key).and_then(|value| value.as_i64());
    let total = read("stat-total-memory")?;
    let free = read("stat-free-memory")?;
    (total > 0).then(|| GuestStats {
        free,
        total,
        available: read("stat-available-memory"),
        updated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    const GIB: i64 = 1 << 30;

    fn fake_monitor(actual: i64) -> (String, Arc<Mutex<Vec<i64>>>) {
        let path =
            std::env::temp_dir().join(format!("balloon-test-{}-{actual}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind the fake monitor");
        let targets = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&targets);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let reader = BufReader::new(stream.try_clone().expect("clone"));
                writeln!(stream, r#"{{"QMP": {{}}}}"#).unwrap();
                for line in reader.lines() {
                    let request: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
                    let reply = match request["execute"].as_str().unwrap() {
                        "qom-get" => json!({ "last-update": 1, "stats": {
                            "stat-free-memory": 20 * GIB,
                            "stat-total-memory": 64 * GIB,
                            "stat-available-memory": 30 * GIB } }),
                        "query-balloon" => json!({ "actual": actual }),
                        "balloon" => {
                            recorded
                                .lock()
                                .unwrap()
                                .push(request["arguments"]["value"].as_i64().unwrap());
                            json!({})
                        }
                        _ => json!({}),
                    };
                    writeln!(stream, "{}", json!({ "return": reply })).unwrap();
                }
            }
        });
        (path.to_string_lossy().into_owned(), targets)
    }

    fn balloon() -> Balloon {
        Balloon::new(Config {
            qemu_pid: std::process::id(),
            ceiling: 64 * GIB,
            headroom: 8 * GIB,
            inflate_pct: 101,
        })
    }

    #[test]
    fn ten_calm_minutes_give_back_half_of_the_balloon() {
        let (path, targets) = fake_monitor(32 * GIB);
        let mut balloon = balloon();
        let start = Instant::now();

        let mut qmp = Qmp::connect(&path).unwrap();
        balloon.tick(&mut qmp, start + Duration::from_secs(599));
        assert!(targets.lock().unwrap().is_empty());

        balloon.tick(&mut qmp, start + Duration::from_secs(601));
        assert_eq!(*targets.lock().unwrap(), vec![48 * GIB]);

        balloon.tick(&mut qmp, start + Duration::from_secs(1100));
        assert_eq!(targets.lock().unwrap().len(), 1);
    }

    #[test]
    fn what_the_balloon_holds_is_read_off_its_size() {
        let (path, _) = fake_monitor(40 * GIB);
        let mut balloon = balloon();
        assert_eq!(balloon.ballooned(), None);
        let mut qmp = Qmp::connect(&path).unwrap();
        balloon.actual(&mut qmp);
        assert_eq!(balloon.ballooned(), Some(24 * GIB));
    }

    #[test]
    fn a_release_waits_for_statistics_taken_after_the_cache_drop() {
        let (path, targets) = fake_monitor(64 * GIB + 2);
        let mut balloon = balloon();
        let mut qmp = Qmp::connect(&path).unwrap();
        assert_eq!(
            balloon.release(&mut qmp, 1, &Requester::Session(1)),
            Release::Stale
        );
        assert!(targets.lock().unwrap().is_empty());
    }

    #[test]
    fn a_release_takes_nothing_the_host_is_not_holding() {
        let (path, targets) = fake_monitor(64 * GIB + 1);
        let mut balloon = balloon();
        let mut qmp = Qmp::connect(&path).unwrap();
        assert_eq!(
            balloon.release(&mut qmp, 0, &Requester::Session(1)),
            Release::Nothing
        );
        assert!(targets.lock().unwrap().is_empty());
    }

    #[test]
    fn pressure_restarts_the_ten_minutes() {
        let (path, targets) = fake_monitor(32 * GIB + 1);
        let mut balloon = balloon();
        let start = Instant::now();

        balloon.note_pressure(true, start + Duration::from_secs(300));
        let mut qmp = Qmp::connect(&path).unwrap();
        balloon.tick(&mut qmp, start + Duration::from_secs(601));
        assert!(targets.lock().unwrap().is_empty());

        balloon.tick(&mut qmp, start + Duration::from_secs(901));
        assert_eq!(targets.lock().unwrap().len(), 1);
    }
}
