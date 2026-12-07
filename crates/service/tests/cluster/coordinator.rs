use crate::member::{answering, job, Behaviour, Member, Registry, GIB};
use isolated_vm_service::cluster::{CallFailure, PeerOp, PeerResult, SERVICE_VERSION};
use isolated_vm_service::coordinator::{Coordinator, OwnVm, Reach};
use isolated_vm_service::forecast::{Decision, HostSample, KillReason, ReclaimReason};
use std::time::{Duration, Instant};

const SAMPLE_EVERY: Duration = Duration::from_millis(200);

const HALF_A_SECOND: Duration = Duration::from_millis(500);

#[derive(Default)]
struct LeaderVm {
    performed: Vec<PeerOp>,
}

impl OwnVm for LeaderVm {
    fn perform(&mut self, op: PeerOp, within: Duration) -> Result<PeerResult, CallFailure> {
        assert!(!within.is_zero());
        self.performed.push(op);
        Ok(match op {
            PeerOp::Inspect => PeerResult::Inspected {
                largest_job: None,
                vm_resident: 0,
            },
            PeerOp::Reclaim => PeerResult::Reclaimed { started: true },
            PeerOp::StopJob => PeerResult::Stopped {
                stopped: Vec::new(),
                total_resident: 0,
            },
        })
    }
}

struct Leading {
    coordinator: Coordinator,
    leader: Member,
    own: LeaderVm,
    started: Instant,
}

impl Leading {
    fn new(registry: &Registry, peers: &[&Member]) -> Self {
        let leader = Member::join(registry, "a", SERVICE_VERSION, Behaviour::Answers(None));
        leader.wait_for_peers(peers.len());
        leader.wait_to_lead();
        let others_and_the_leader = peers.len();
        for peer in peers {
            peer.wait_for_peers(others_and_the_leader);
            peer.wait_to_follow();
        }
        Leading {
            coordinator: Coordinator::default(),
            leader,
            own: LeaderVm::default(),
            started: Instant::now(),
        }
    }

    fn sample(&mut self, after: Duration, available: u64, total: u64) -> Decision {
        let now = self.started + after;
        let sample = HostSample {
            available,
            total,
            pressure: false,
        };
        let outlook = self.coordinator.observe(sample, now, SAMPLE_EVERY);
        let led = self.leader.cluster.lead(|cluster| {
            self.coordinator
                .act(&outlook, now, Reach::Cluster(cluster), &mut self.own);
        });
        assert_eq!(led, Some(()));
        outlook.decision
    }
}

fn taken(member: &Member) -> Vec<PeerOp> {
    member.taken.try_iter().collect()
}

const TOTAL: u64 = 64 * GIB;

const AT_THE_FLOOR: u64 = 2 * GIB;

fn at_the_floor() -> Decision {
    Decision::Kill(KillReason::Floor {
        available: AT_THE_FLOOR,
    })
}

#[test]
fn half_a_second_after_a_stop_the_next_heaviest_job_is_stopped_while_the_host_stays_at_the_floor() {
    let registry = Registry::new();
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(2 * GIB, 2));
    let c = Member::join(&registry, "c", SERVICE_VERSION, answering(3 * GIB, 3));
    let mut leading = Leading::new(&registry, &[&b, &c]);

    assert_eq!(
        leading.sample(Duration::ZERO, AT_THE_FLOOR, TOTAL),
        at_the_floor()
    );
    assert_eq!(taken(&b), [PeerOp::Inspect]);
    assert_eq!(taken(&c), [PeerOp::Inspect, PeerOp::StopJob]);

    let sooner = HALF_A_SECOND - Duration::from_millis(1);
    assert_eq!(leading.sample(sooner, AT_THE_FLOOR, TOTAL), at_the_floor());
    assert_eq!(taken(&b), []);
    assert_eq!(taken(&c), []);

    assert_eq!(
        leading.sample(HALF_A_SECOND, AT_THE_FLOOR, TOTAL),
        at_the_floor()
    );
    assert_eq!(taken(&b), [PeerOp::Inspect, PeerOp::StopJob]);
    assert_eq!(taken(&c), [PeerOp::Inspect]);
    assert_eq!(leading.own.performed, [PeerOp::Inspect, PeerOp::Inspect]);
}

#[test]
fn a_vm_whose_job_ended_before_its_stop_rests_while_the_next_vm_stops_its_job() {
    let registry = Registry::new();
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(2 * GIB, 2));
    let c = Member::join(
        &registry,
        "c",
        SERVICE_VERSION,
        Behaviour::JobEndsBeforeItsStop(job(3 * GIB, 3)),
    );
    let mut leading = Leading::new(&registry, &[&b, &c]);

    leading.sample(Duration::ZERO, AT_THE_FLOOR, TOTAL);
    assert_eq!(taken(&c), [PeerOp::Inspect, PeerOp::StopJob]);
    assert_eq!(taken(&b), [PeerOp::Inspect]);

    leading.sample(HALF_A_SECOND, AT_THE_FLOOR, TOTAL);
    assert_eq!(taken(&c), [PeerOp::Inspect]);
    assert_eq!(taken(&b), [PeerOp::Inspect, PeerOp::StopJob]);
}

#[test]
fn a_reclaim_is_repeated_ten_seconds_later_or_as_soon_as_the_host_lost_another_two_percent() {
    let registry = Registry::new();
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    let mut leading = Leading::new(&registry, &[&b]);
    let total = 100 * GIB;
    let reclaim = |available| Decision::Reclaim(ReclaimReason::Low { available });
    let secs = Duration::from_secs;
    let millis = Duration::from_millis;

    assert_eq!(leading.sample(secs(0), 14 * GIB, total), reclaim(14 * GIB));
    assert_eq!(taken(&b), [PeerOp::Reclaim]);

    let short_of_two_percent = 14 * GIB - 2 * GIB + 1;
    assert_eq!(
        leading.sample(secs(1), short_of_two_percent, total),
        reclaim(short_of_two_percent)
    );
    assert_eq!(taken(&b), []);

    assert_eq!(leading.sample(secs(2), 12 * GIB, total), reclaim(12 * GIB));
    assert_eq!(taken(&b), [PeerOp::Reclaim]);

    assert_eq!(
        leading.sample(millis(11_999), 12 * GIB, total),
        reclaim(12 * GIB)
    );
    assert_eq!(taken(&b), []);

    assert_eq!(leading.sample(secs(12), 12 * GIB, total), reclaim(12 * GIB));
    assert_eq!(taken(&b), [PeerOp::Reclaim]);
    assert_eq!(
        leading.own.performed,
        [PeerOp::Reclaim, PeerOp::Reclaim, PeerOp::Reclaim]
    );
}
