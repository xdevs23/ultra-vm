use crate::cluster::{outcome_of, CallFailure, PeerOp, PeerResult, RequestHandler, Responder};
use crate::coordinator::OwnVm;
use crate::log;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

pub trait ServedVm {
    type FollowUp;

    fn perform(&mut self, op: PeerOp) -> PeerResult;

    fn follow_up(&self, op: PeerOp, result: &PeerResult) -> Option<Self::FollowUp>;

    fn longest_stop(&self) -> Duration;
}

enum ReplyTo {
    Peer(Responder),
    Leader(Sender<PeerResult>),
}

impl ReplyTo {
    fn send(self, op: PeerOp, result: PeerResult) {
        match self {
            ReplyTo::Peer(responder) => {
                if let Err(error) = responder.respond(result) {
                    log!("the answer to a peer's {op:?} did not reach it: {error}");
                }
            }
            ReplyTo::Leader(answer) => {
                if answer.send(result).is_err() {
                    log!("this VM answered its own {op:?} after it stopped waiting");
                }
            }
        }
    }
}

pub struct Request {
    op: PeerOp,
    answer_by: Instant,
    reply: ReplyTo,
}

#[derive(Clone)]
pub struct VmRequests {
    requests: Sender<Request>,
}

pub fn channel() -> (VmRequests, Receiver<Request>) {
    let (requests, received) = mpsc::channel();
    (VmRequests { requests }, received)
}

impl RequestHandler for VmRequests {
    fn take(&self, op: PeerOp, responder: Responder) {
        let request = Request {
            op,
            answer_by: responder.answer_by(),
            reply: ReplyTo::Peer(responder),
        };
        if let Err(mpsc::SendError(refused)) = self.requests.send(request) {
            let stopping = PeerResult::Error("the host service is stopping".into());
            refused.reply.send(op, stopping);
        }
    }
}

impl OwnVm for VmRequests {
    fn perform(&mut self, op: PeerOp, within: Duration) -> Result<PeerResult, CallFailure> {
        let (answer, answered) = mpsc::channel();
        let request = Request {
            op,
            answer_by: Instant::now() + within,
            reply: ReplyTo::Leader(answer),
        };
        if self.requests.send(request).is_err() {
            return Err(CallFailure::Gone);
        }
        match answered.recv_timeout(within) {
            Ok(result) => outcome_of(result),
            Err(RecvTimeoutError::Timeout) => Err(CallFailure::TimedOut),
            Err(RecvTimeoutError::Disconnected) => Err(CallFailure::Gone),
        }
    }
}

fn time_needed(op: PeerOp, vm: &impl ServedVm) -> Duration {
    match op {
        PeerOp::StopJob => vm.longest_stop(),
        PeerOp::Inspect | PeerOp::Reclaim => Duration::ZERO,
    }
}

pub fn serve<V: ServedVm>(
    requests: Receiver<Request>,
    vm: &mut V,
    follow_ups: &Sender<V::FollowUp>,
) {
    for Request {
        op,
        answer_by,
        reply,
    } in requests
    {
        let left = answer_by.saturating_duration_since(Instant::now());
        let needed = time_needed(op, vm);
        if left.is_zero() || left < needed {
            log!(
                "skipped a {op:?}: its asker stops waiting in {} ms, before the {} ms it may take",
                left.as_millis(),
                needed.as_millis()
            );
            let late = PeerResult::Error(format!(
                "the {op:?} came {} ms before its asker stops waiting, too late to finish",
                left.as_millis()
            ));
            reply.send(op, late);
            continue;
        }
        let result = vm.perform(op);
        let follow_up = vm.follow_up(op, &result);
        reply.send(op, result);
        if let Some(follow_up) = follow_up {
            if follow_ups.send(follow_up).is_err() {
                log!("the {op:?} was answered, but nothing carries out what follows it any more");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONGEST_STOP: Duration = Duration::from_secs(2);

    #[derive(Default)]
    struct TestVm {
        performed: Vec<PeerOp>,
    }

    impl ServedVm for TestVm {
        type FollowUp = PeerOp;

        fn perform(&mut self, op: PeerOp) -> PeerResult {
            self.performed.push(op);
            match op {
                PeerOp::Inspect => PeerResult::Inspected {
                    largest_job: None,
                    vm_resident: 0,
                },
                PeerOp::Reclaim => PeerResult::Reclaimed { started: true },
                PeerOp::StopJob => PeerResult::Stopped {
                    stopped: Vec::new(),
                    total_resident: 0,
                },
            }
        }

        fn follow_up(&self, op: PeerOp, _result: &PeerResult) -> Option<PeerOp> {
            (op != PeerOp::Inspect).then_some(op)
        }

        fn longest_stop(&self) -> Duration {
            LONGEST_STOP
        }
    }

    struct Served {
        performed: Vec<PeerOp>,
        replied: Vec<PeerResult>,
        followed_up: Vec<PeerOp>,
    }

    fn queue(requests: &[(PeerOp, Duration)]) -> (Receiver<Request>, Receiver<PeerResult>) {
        let (vm_requests, received) = channel();
        let (answer, replies) = mpsc::channel();
        for &(op, within) in requests {
            vm_requests
                .requests
                .send(Request {
                    op,
                    answer_by: Instant::now() + within,
                    reply: ReplyTo::Leader(answer.clone()),
                })
                .unwrap();
        }
        (received, replies)
    }

    fn served(requests: &[(PeerOp, Duration)]) -> Served {
        let (received, replies) = queue(requests);
        let (follow_ups, followed_up) = mpsc::channel();
        let mut vm = TestVm::default();
        serve(received, &mut vm, &follow_ups);
        Served {
            performed: vm.performed,
            replied: replies.try_iter().collect(),
            followed_up: followed_up.try_iter().collect(),
        }
    }

    #[test]
    fn a_stop_that_cannot_finish_before_its_asker_gives_up_is_skipped() {
        let served = served(&[(PeerOp::StopJob, LONGEST_STOP / 2)]);
        assert!(served.performed.is_empty());
        assert!(matches!(served.replied.as_slice(), [PeerResult::Error(_)]));
        assert!(served.followed_up.is_empty());
    }

    #[test]
    fn a_request_whose_asker_stopped_waiting_is_skipped() {
        let served = served(&[(PeerOp::Inspect, Duration::ZERO)]);
        assert!(served.performed.is_empty());
        assert!(matches!(served.replied.as_slice(), [PeerResult::Error(_)]));
    }

    #[test]
    fn a_stop_with_time_to_finish_is_answered_and_handed_on_to_be_followed_up() {
        let served = served(&[(PeerOp::StopJob, 30 * LONGEST_STOP)]);
        assert_eq!(served.performed, [PeerOp::StopJob]);
        assert!(matches!(
            served.replied.as_slice(),
            [PeerResult::Stopped { .. }]
        ));
        assert_eq!(served.followed_up, [PeerOp::StopJob]);
    }

    #[test]
    fn a_stop_queued_behind_a_reclaim_is_answered_while_the_follow_up_of_the_reclaim_is_stuck() {
        let (received, replies) = queue(&[
            (PeerOp::Reclaim, 30 * LONGEST_STOP),
            (PeerOp::StopJob, 30 * LONGEST_STOP),
        ]);
        let (follow_ups, to_follow_up) = mpsc::channel();
        let (unstick, stuck) = mpsc::channel::<()>();
        let following_up = std::thread::spawn(move || {
            to_follow_up
                .iter()
                .inspect(|_| stuck.recv().unwrap())
                .collect::<Vec<PeerOp>>()
        });
        let serving = std::thread::spawn(move || {
            let mut vm = TestVm::default();
            serve(received, &mut vm, &follow_ups);
        });
        assert_eq!(
            replies.recv().unwrap(),
            PeerResult::Reclaimed { started: true }
        );
        assert!(matches!(
            replies.recv().unwrap(),
            PeerResult::Stopped { .. }
        ));
        serving.join().unwrap();
        unstick.send(()).unwrap();
        unstick.send(()).unwrap();
        assert_eq!(
            following_up.join().unwrap(),
            [PeerOp::Reclaim, PeerOp::StopJob]
        );
    }

    #[test]
    fn the_own_vm_of_the_leader_is_served_the_same_way_as_a_peer() {
        let (mut vm_requests, received) = channel();
        let served = std::thread::spawn(move || {
            let (follow_ups, followed_up) = mpsc::channel();
            let mut vm = TestVm::default();
            serve(received, &mut vm, &follow_ups);
            (
                vm.performed,
                followed_up.try_iter().collect::<Vec<PeerOp>>(),
            )
        });
        let answered = vm_requests.perform(PeerOp::StopJob, 30 * LONGEST_STOP);
        assert!(matches!(answered, Ok(PeerResult::Stopped { .. })));
        let skipped = vm_requests.perform(PeerOp::StopJob, LONGEST_STOP / 2);
        assert!(matches!(skipped, Err(CallFailure::Refused(_))));
        drop(vm_requests);
        let (performed, followed_up) = served.join().unwrap();
        assert_eq!(performed, [PeerOp::StopJob]);
        assert_eq!(followed_up, [PeerOp::StopJob]);
    }
}
