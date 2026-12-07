use crate::member::{answering, job, Behaviour, Member, RawPeer, Registry, StalledListener, GIB};
use isolated_vm_service::cluster::{
    CallFailure, Inspected, Leadership, PeerOp, PeerResult, SERVICE_VERSION,
};
use isolated_vm_service::rescue;
use std::fs::{self, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn three_peers_agree_that_the_lowest_id_leads() {
    let registry = Registry::new();
    let c = Member::join(&registry, "c", SERVICE_VERSION, answering(GIB, 3));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    for member in [&a, &b, &c] {
        member.wait_for_peers(2);
    }
    a.wait_to_lead();
    b.wait_to_follow();
    c.wait_to_follow();
    assert_eq!(a.cluster.peers(), vec!["b", "c"]);
    assert_eq!(c.cluster.peers(), vec!["a", "b"]);
}

#[test]
fn a_newer_service_takes_over_from_the_old_leader_as_soon_as_it_joins() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    a.wait_for_peers(1);
    a.wait_to_lead();
    b.wait_to_follow();
    let z = Member::join(&registry, "z", SERVICE_VERSION + 1, answering(GIB, 26));
    a.wait_to_follow();
    z.wait_to_lead();
    b.wait_to_follow();
    z.wait_for_peers(2);
    assert_eq!(z.cluster.peers(), vec!["a", "b"]);
}

#[test]
fn the_next_peer_leads_as_soon_as_the_leader_is_gone() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    let c = Member::join(&registry, "c", SERVICE_VERSION, answering(GIB, 3));
    for member in [&a, &b, &c] {
        member.wait_for_peers(2);
    }
    a.wait_to_lead();
    drop(a);
    assert!(!registry.socket("a").exists());
    b.wait_to_lead();
    c.wait_to_follow();
    assert_eq!(b.cluster.peers(), vec!["c"]);
}

const LEADER_REGISTRY: &str = "CLUSTER_TEST_LEADER_REGISTRY";

const LEADING: &str = "leading";

#[test]
#[ignore = "runs only as the leader process of a_killed_leader_is_succeeded_by_the_next_peer"]
fn leader_process() {
    let base = PathBuf::from(std::env::var_os(LEADER_REGISTRY).unwrap());
    let a = Member::join_at(&base, "a", SERVICE_VERSION, answering(GIB, 1));
    a.wait_to_lead();
    println!("{LEADING}");
    loop {
        std::thread::park();
    }
}

#[test]
fn a_killed_leader_is_succeeded_by_the_next_peer() {
    let registry = Registry::new();
    let mut leader = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "peers::leader_process",
            "--nocapture",
        ])
        .env(LEADER_REGISTRY, &registry.base)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let output = BufReader::new(leader.stdout.take().unwrap());
    let led = output
        .lines()
        .map(Result::unwrap)
        .any(|line| line == LEADING);
    assert!(led, "the leader process ended before it led");
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    let c = Member::join(&registry, "c", SERVICE_VERSION, answering(GIB, 3));
    b.wait_for_peers(2);
    c.wait_for_peers(2);
    leader.kill().unwrap();
    leader.wait().unwrap();
    b.wait_to_lead();
    c.wait_to_follow();
    assert_eq!(b.cluster.peers(), vec!["c"]);
}

#[test]
fn a_wedged_peer_times_out_while_the_heaviest_healthy_peer_stops_its_job() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(2 * GIB, 2));
    let c = Member::join(&registry, "c", SERVICE_VERSION, Behaviour::Wedged);
    let d = Member::join(&registry, "d", SERVICE_VERSION, answering(3 * GIB, 4));
    for member in [&a, &b, &c, &d] {
        member.wait_for_peers(3);
    }
    a.wait_to_lead();

    let inspections = a.cluster.inspect_all(Duration::from_millis(200));
    let outcomes: Vec<(&str, Result<Option<u64>, &CallFailure>)> = inspections
        .iter()
        .map(|inspection| {
            let total = inspection.outcome.as_ref().map(|inspected: &Inspected| {
                inspected.largest_job.as_ref().map(|job| job.total_resident)
            });
            (inspection.vm_id.as_str(), total)
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ("b", Ok(Some(2 * GIB))),
            ("c", Err(&CallFailure::TimedOut)),
            ("d", Ok(Some(3 * GIB))),
        ]
    );

    let target = rescue::heaviest_job(&inspections).unwrap();
    assert_eq!(target.vm_id, "d");
    let answer = a
        .cluster
        .stop_job(&target.vm_id, Duration::from_millis(200));
    assert_eq!(
        answer.outcome,
        Ok(PeerResult::Stopped {
            stopped: vec![job(3 * GIB, 4).largest],
            total_resident: 3 * GIB,
        })
    );
    assert_eq!(
        d.taken.try_iter().collect::<Vec<_>>(),
        [PeerOp::Inspect, PeerOp::StopJob]
    );
    assert_eq!(b.taken.try_iter().collect::<Vec<_>>(), [PeerOp::Inspect]);
    assert_eq!(c.taken.try_iter().collect::<Vec<_>>(), [PeerOp::Inspect]);
}

#[test]
fn a_reclaim_reaches_every_peer() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    let c = Member::join(&registry, "c", SERVICE_VERSION, answering(GIB, 3));
    for member in [&a, &b, &c] {
        member.wait_for_peers(2);
    }
    let answers = a.cluster.reclaim_all(Duration::from_millis(200));
    assert!(answers
        .iter()
        .all(|answer| answer.outcome == Ok(PeerResult::Reclaimed { started: true })));
    assert_eq!(answers.len(), 2);
    assert_eq!(b.taken.try_iter().collect::<Vec<_>>(), [PeerOp::Reclaim]);
    assert_eq!(c.taken.try_iter().collect::<Vec<_>>(), [PeerOp::Reclaim]);
}

#[test]
fn two_peers_joining_back_to_back_share_exactly_one_connection() {
    let registry = Registry::new();
    for round in 0..20 {
        let (first, second) = (format!("p{round}a"), format!("p{round}b"));
        let one = Member::join(&registry, &first, SERVICE_VERSION, answering(GIB, 1));
        let two = Member::join(&registry, &second, SERVICE_VERSION, answering(GIB, 2));
        one.wait_for_peers(1);
        two.wait_for_peers(1);
        let asked = one.cluster.inspect_all(Duration::from_millis(500));
        assert!(asked.iter().all(|inspection| inspection.outcome.is_ok()));
        let asked = two.cluster.inspect_all(Duration::from_millis(500));
        assert!(asked.iter().all(|inspection| inspection.outcome.is_ok()));
        assert_eq!(one.cluster.peers(), vec![second]);
        assert_eq!(two.cluster.peers(), vec![first]);
    }
}

#[test]
fn auxiliaries_are_never_dialled() {
    let registry = Registry::new();
    let auxiliary = registry.register("x", "build-server");
    let socket = registry.socket("x");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    a.wait_to_lead();
    assert!(listener.accept().is_err());
    assert!(auxiliary.exists());
}

#[test]
fn the_peer_socket_is_private_to_its_owner() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let mode = fs::metadata(registry.socket(&a.id))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_stale_socket_left_by_a_crash_is_replaced() {
    let registry = Registry::new();
    registry.register("a", "");
    let stale = std::os::unix::net::UnixListener::bind(registry.socket("a")).unwrap();
    drop(stale);
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    a.wait_for_peers(1);
    b.wait_for_peers(1);
    assert_eq!(b.cluster.peers(), vec!["a"]);
}

#[test]
fn a_dropped_connection_between_live_peers_is_dialled_again() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    a.wait_for_peers(1);
    b.wait_for_peers(1);
    a.wait_to_lead();

    let impostor = RawPeer::greet(&registry.socket("b"), "a", SERVICE_VERSION);
    impostor.wait_to_be_hung_up();

    a.wait_for_peers(1);
    b.wait_for_peers(1);
    a.wait_to_lead();
    b.wait_to_follow();
    let from_a = a.cluster.inspect_all(Duration::from_millis(500));
    assert_eq!(from_a.len(), 1);
    assert!(from_a[0].outcome.is_ok(), "{from_a:?}");
    let from_b = b.cluster.inspect_all(Duration::from_millis(500));
    assert_eq!(from_b.len(), 1);
    assert!(from_b[0].outcome.is_ok(), "{from_b:?}");
}

#[test]
fn a_sibling_whose_listener_accepts_no_more_holds_up_no_other_peer() {
    let registry = Registry::new();
    registry.register("z", "");
    let _stalled = StalledListener::bind(&registry.socket("z"));
    let b = Member::join(&registry, "b", SERVICE_VERSION, answering(GIB, 2));
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    a.wait_for_peers(1);
    b.wait_for_peers(1);
    a.wait_to_lead();
    assert_eq!(a.cluster.peers(), vec!["b"]);
    assert_eq!(b.cluster.peers(), vec!["a"]);
    let from_a = a.cluster.inspect_all(Duration::from_millis(500));
    assert!(
        from_a.iter().all(|inspection| inspection.outcome.is_ok()),
        "{from_a:?}"
    );
    let from_b = b.cluster.inspect_all(Duration::from_millis(500));
    assert!(
        from_b.iter().all(|inspection| inspection.outcome.is_ok()),
        "{from_b:?}"
    );
}

#[test]
fn a_dialled_socket_that_answers_as_another_peer_is_hung_up() {
    let registry = Registry::new();
    registry.register("z", "");
    let impostor = std::os::unix::net::UnixListener::bind(registry.socket("z")).unwrap();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    let (dialled, _) = impostor.accept().unwrap();
    let hello = serde_json::json!({ "hello": {
        "vmId": "y",
        "serviceVersion": SERVICE_VERSION + 1,
        "protocolVersion": isolated_vm_service::cluster::PEER_PROTOCOL_VERSION,
    } });
    writeln!(&dialled, "{hello}").unwrap();
    RawPeer::from_stream(dialled).wait_to_be_hung_up();
    a.wait_to_lead();
    assert!(a.cluster.peers().is_empty());
}

#[test]
fn a_leader_outranked_in_the_middle_of_an_act_holds_the_lock_until_the_act_ends() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    a.wait_to_lead();
    let lock = registry.leader_lock();

    let newer = a
        .cluster
        .lead(|_| {
            let newer = RawPeer::greet(&registry.socket("a"), "z", SERVICE_VERSION + 1);
            a.wait_to_follow();
            assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
            newer
        })
        .unwrap();

    lock.lock().unwrap();
    assert_eq!(a.cluster.leadership(), Leadership::Following);
    assert_eq!(a.cluster.lead(|_| ()), None);
    drop(newer);
}

#[test]
fn a_connection_that_never_greets_is_closed() {
    let registry = Registry::new();
    let a = Member::join(&registry, "a", SERVICE_VERSION, answering(GIB, 1));
    a.wait_to_lead();
    RawPeer::connect(&registry.socket("a")).wait_to_be_hung_up();
}
