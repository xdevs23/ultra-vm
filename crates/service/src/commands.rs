use crate::proto::{
    Cleanup, Command, CpuReport, Reply, Report, RescueReport, Status, StorageReport,
};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use vm_channel::frame::{self, ReadError};

pub trait Guest {
    fn reclaim_memory(&self) -> Reply;
    fn deliver_memory_report(&self, report: &Report) -> Reply;
    fn deliver_cpu_report(&self, report: &CpuReport) -> Reply;
    fn deliver_rescue_report(&self, report: &RescueReport) -> Reply;
    fn publish(&self, status: &Status) -> Reply;
    fn inspect_stoppable(&self) -> Reply;
    fn stop_largest_job(&self) -> Reply;
    fn measure(&self) -> Reply;
    fn deliver_storage_report(&self, report: &StorageReport) -> Reply;
    fn clean(&self, cleanup: Cleanup) -> Reply;
    fn shutdown(&self) -> Reply;
}

pub struct Commands<G> {
    guest: G,
    reclaiming: Mutex<()>,
    shutdown_replies: Arc<Mutex<()>>,
}

impl<G: Guest> Commands<G> {
    pub fn new(guest: G, shutdown_replies: Arc<Mutex<()>>) -> Self {
        Self {
            guest,
            reclaiming: Mutex::new(()),
            shutdown_replies,
        }
    }

    pub fn serve<S: Read + Write>(&self, mut host: S) -> io::Result<()> {
        loop {
            let command = frame::read_frame::<_, Command>(&mut host);
            let replying_to_shutdown = matches!(command, Ok(Command::Shutdown)).then(|| {
                self.shutdown_replies
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
            });
            let reply = match command {
                Ok(Command::ReclaimMemory) => self.reclaim_alone(),
                Ok(Command::Report(report)) => self.guest.deliver_memory_report(&report),
                Ok(Command::CpuReport(report)) => self.guest.deliver_cpu_report(&report),
                Ok(Command::Status(status)) => self.guest.publish(&status),
                Ok(Command::InspectStoppable) => self.guest.inspect_stoppable(),
                Ok(Command::StopLargestJob) => self.guest.stop_largest_job(),
                Ok(Command::RescueReport(report)) => self.guest.deliver_rescue_report(&report),
                Ok(Command::Measure) => self.guest.measure(),
                Ok(Command::StorageReport(report)) => self.guest.deliver_storage_report(&report),
                Ok(Command::Clean(cleanup)) => self.guest.clean(cleanup),
                Ok(Command::Shutdown) => self.guest.shutdown(),
                Err(ReadError::Closed) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            frame::write_frame(&mut host, &reply)?;
            drop(replying_to_shutdown);
        }
    }

    fn reclaim_alone(&self) -> Reply {
        match self.reclaiming.try_lock() {
            Ok(_running) => self.guest.reclaim_memory(),
            Err(TryLockError::Poisoned(poisoned)) => {
                let _running = poisoned.into_inner();
                self.guest.reclaim_memory()
            }
            Err(TryLockError::WouldBlock) => Reply::Failed("a reclaim is already running".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;
    use crate::processes::{JobSummary, Resident};
    use crate::proto::{Pressure, ReleaseState, VmShare};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;

    struct SlowReclaim {
        started: Mutex<Sender<()>>,
        finish: Mutex<Receiver<()>>,
    }

    impl Guest for SlowReclaim {
        fn reclaim_memory(&self) -> Reply {
            self.started.lock().unwrap().send(()).unwrap();
            self.finish.lock().unwrap().recv().unwrap();
            Reply::Done
        }

        fn deliver_memory_report(&self, _: &Report) -> Reply {
            Reply::Done
        }

        fn deliver_cpu_report(&self, _: &CpuReport) -> Reply {
            Reply::Done
        }

        fn deliver_rescue_report(&self, _: &RescueReport) -> Reply {
            Reply::Done
        }

        fn publish(&self, _: &Status) -> Reply {
            Reply::Release(1)
        }

        fn inspect_stoppable(&self) -> Reply {
            Reply::Stoppable(None)
        }

        fn stop_largest_job(&self) -> Reply {
            Reply::NothingToStop
        }

        fn measure(&self) -> Reply {
            Reply::Done
        }

        fn deliver_storage_report(&self, _: &StorageReport) -> Reply {
            Reply::Done
        }

        fn clean(&self, _: Cleanup) -> Reply {
            Reply::Done
        }

        fn shutdown(&self) -> Reply {
            Reply::Done
        }
    }

    fn status() -> Command {
        Command::Status(Box::new(Status {
            memory: Memory {
                total: 1,
                available: 1,
                free: 1,
            },
            cpu: None,
            cores: None,
            load: None,
            pressure: Pressure {
                cpu: None,
                memory: None,
                io: None,
            },
            vm: VmShare {
                resident: 0,
                memory: 0,
                ballooned: None,
                rank: None,
            },
            release: ReleaseState::default(),
            disks: Vec::new(),
        }))
    }

    fn connect<G: Guest + Send + Sync + 'static>(commands: &Arc<Commands<G>>) -> UnixStream {
        let (host, guest) = UnixStream::pair().unwrap();
        let commands = Arc::clone(commands);
        thread::spawn(move || commands.serve(guest));
        host
    }

    struct Idle;

    impl Guest for Idle {
        fn reclaim_memory(&self) -> Reply {
            Reply::Done
        }

        fn deliver_memory_report(&self, _: &Report) -> Reply {
            Reply::Done
        }

        fn deliver_cpu_report(&self, _: &CpuReport) -> Reply {
            Reply::Done
        }

        fn deliver_rescue_report(&self, _: &RescueReport) -> Reply {
            Reply::Done
        }

        fn publish(&self, _: &Status) -> Reply {
            Reply::Done
        }

        fn inspect_stoppable(&self) -> Reply {
            Reply::Stoppable(None)
        }

        fn stop_largest_job(&self) -> Reply {
            Reply::NothingToStop
        }

        fn measure(&self) -> Reply {
            Reply::Done
        }

        fn deliver_storage_report(&self, _: &StorageReport) -> Reply {
            Reply::Done
        }

        fn clean(&self, _: Cleanup) -> Reply {
            Reply::Done
        }

        fn shutdown(&self) -> Reply {
            Reply::Done
        }
    }

    fn served(sent: &[u8]) -> io::Result<()> {
        let (mut host, guest) = UnixStream::pair().unwrap();
        host.write_all(sent).unwrap();
        host.shutdown(std::net::Shutdown::Write).unwrap();
        Commands::new(Idle, Arc::default()).serve(guest)
    }

    #[test]
    fn a_host_that_hangs_up_between_commands_ends_the_connection_cleanly() {
        let mut one_command = Vec::new();
        frame::write_frame(&mut one_command, &Command::ReclaimMemory).unwrap();
        assert!(served(&one_command).is_ok());
    }

    #[test]
    fn bytes_that_are_no_command_end_the_connection_with_an_error() {
        let mut no_command = Vec::new();
        frame::write_frame(&mut no_command, &"neither a command nor a report").unwrap();
        let ended = served(&no_command).unwrap_err();
        assert_eq!(ended.kind(), io::ErrorKind::InvalidData);
    }

    fn ask(host: &mut UnixStream, command: &Command) -> Reply {
        frame::write_frame(host, command).unwrap();
        frame::read_frame(host).unwrap()
    }

    struct StopsOne;

    impl Guest for StopsOne {
        fn reclaim_memory(&self) -> Reply {
            Reply::Done
        }

        fn deliver_memory_report(&self, _: &Report) -> Reply {
            Reply::Done
        }

        fn deliver_cpu_report(&self, _: &CpuReport) -> Reply {
            Reply::Done
        }

        fn deliver_rescue_report(&self, _: &RescueReport) -> Reply {
            Reply::Done
        }

        fn publish(&self, _: &Status) -> Reply {
            Reply::Done
        }

        fn inspect_stoppable(&self) -> Reply {
            Reply::Stoppable(Some(JobSummary {
                total_resident: 4 << 30,
                process_count: 2,
                largest: cc(),
            }))
        }

        fn stop_largest_job(&self) -> Reply {
            Reply::Stopped(vec![cc(), make()])
        }

        fn measure(&self) -> Reply {
            Reply::Done
        }

        fn deliver_storage_report(&self, _: &StorageReport) -> Reply {
            Reply::Done
        }

        fn clean(&self, _: Cleanup) -> Reply {
            Reply::Done
        }

        fn shutdown(&self) -> Reply {
            Reply::Done
        }
    }

    fn cc() -> Resident {
        Resident {
            pid: 42,
            binary: Some("/nix/store/cc/bin/cc".into()),
            name: Some("cc".into()),
            resident: 3 << 30,
        }
    }

    fn make() -> Resident {
        Resident {
            pid: 41,
            binary: Some("/nix/store/make/bin/make".into()),
            name: Some("make".into()),
            resident: 1 << 30,
        }
    }

    #[test]
    fn every_stopped_process_of_the_job_reaches_the_host() {
        let mut host = connect(&Arc::new(Commands::new(StopsOne, Arc::default())));
        let Reply::Stopped(stopped) = ask(&mut host, &Command::StopLargestJob) else {
            panic!("the guest did not report a stopped job");
        };
        assert_eq!(stopped, vec![cc(), make()]);
        assert_eq!(
            stopped[0].to_string(),
            "/nix/store/cc/bin/cc (pid 42, 3072 MiB resident)"
        );
    }

    #[test]
    fn the_heaviest_stoppable_job_reaches_the_host() {
        let mut host = connect(&Arc::new(Commands::new(StopsOne, Arc::default())));
        let Reply::Stoppable(Some(job)) = ask(&mut host, &Command::InspectStoppable) else {
            panic!("the guest did not report a stoppable job");
        };
        assert_eq!(job.total_resident, 4 << 30);
        assert_eq!(job.process_count, 2);
        assert_eq!(job.largest, cc());
    }

    struct TakesRescueReports(Mutex<Sender<RescueReport>>);

    impl Guest for TakesRescueReports {
        fn reclaim_memory(&self) -> Reply {
            Reply::Done
        }

        fn deliver_memory_report(&self, _: &Report) -> Reply {
            Reply::Done
        }

        fn deliver_cpu_report(&self, _: &CpuReport) -> Reply {
            Reply::Done
        }

        fn deliver_rescue_report(&self, report: &RescueReport) -> Reply {
            self.0.lock().unwrap().send(report.clone()).unwrap();
            Reply::Done
        }

        fn publish(&self, _: &Status) -> Reply {
            Reply::Done
        }

        fn inspect_stoppable(&self) -> Reply {
            Reply::Stoppable(None)
        }

        fn stop_largest_job(&self) -> Reply {
            Reply::NothingToStop
        }

        fn measure(&self) -> Reply {
            Reply::Done
        }

        fn deliver_storage_report(&self, _: &StorageReport) -> Reply {
            Reply::Done
        }

        fn clean(&self, _: Cleanup) -> Reply {
            Reply::Done
        }

        fn shutdown(&self) -> Reply {
            Reply::Done
        }
    }

    #[test]
    fn a_rescue_report_reaches_the_guest_with_every_stopped_process() {
        let (taken, reports) = mpsc::channel();
        let mut host = connect(&Arc::new(Commands::new(
            TakesRescueReports(Mutex::new(taken)),
            Arc::default(),
        )));
        let stopped = |pid| Resident {
            pid,
            binary: None,
            name: Some("cc".into()),
            resident: 1 << 30,
        };
        let report = RescueReport {
            stopped: vec![stopped(42), stopped(43)],
            returned: 2 << 30,
            took_secs: 6.5,
        };
        assert!(matches!(
            ask(&mut host, &Command::RescueReport(report)),
            Reply::Done
        ));
        let delivered = reports.recv().unwrap();
        assert_eq!(delivered.stopped, vec![stopped(42), stopped(43)]);
        assert_eq!(delivered.returned, 2 << 30);
    }

    fn held(gate: &Mutex<()>) -> bool {
        matches!(gate.try_lock(), Err(TryLockError::WouldBlock))
    }

    struct ShutsDown {
        gate: Arc<Mutex<()>>,
        gated: Mutex<Vec<bool>>,
    }

    impl Guest for ShutsDown {
        fn reclaim_memory(&self) -> Reply {
            Reply::Done
        }

        fn deliver_memory_report(&self, _: &Report) -> Reply {
            Reply::Done
        }

        fn deliver_cpu_report(&self, _: &CpuReport) -> Reply {
            Reply::Done
        }

        fn deliver_rescue_report(&self, _: &RescueReport) -> Reply {
            Reply::Done
        }

        fn publish(&self, _: &Status) -> Reply {
            Reply::Done
        }

        fn inspect_stoppable(&self) -> Reply {
            Reply::Stoppable(None)
        }

        fn stop_largest_job(&self) -> Reply {
            Reply::NothingToStop
        }

        fn measure(&self) -> Reply {
            Reply::Done
        }

        fn deliver_storage_report(&self, _: &StorageReport) -> Reply {
            Reply::Done
        }

        fn clean(&self, _: Cleanup) -> Reply {
            Reply::Done
        }

        fn shutdown(&self) -> Reply {
            self.gated.lock().unwrap().push(held(&self.gate));
            Reply::Failed("shutdown was already requested".into())
        }
    }

    struct GatedHost {
        sent: io::Cursor<Vec<u8>>,
        gate: Arc<Mutex<()>>,
        answer: Vec<u8>,
        gated: Vec<bool>,
    }

    impl GatedHost {
        fn sending(command: &Command, gate: &Arc<Mutex<()>>) -> GatedHost {
            let mut sent = Vec::new();
            frame::write_frame(&mut sent, command).unwrap();
            GatedHost {
                sent: io::Cursor::new(sent),
                gate: Arc::clone(gate),
                answer: Vec::new(),
                gated: Vec::new(),
            }
        }

        fn reply(&self) -> Reply {
            frame::read_frame(&mut &self.answer[..]).unwrap()
        }
    }

    impl Read for GatedHost {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.sent.read(buf)
        }
    }

    impl Write for GatedHost {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.gated.push(held(&self.gate));
            self.answer.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.gated.push(held(&self.gate));
            Ok(())
        }
    }

    #[test]
    fn the_shutdown_gate_stays_closed_until_the_shutdown_answer_is_written() {
        let gate = Arc::new(Mutex::new(()));
        let mut host = GatedHost::sending(&Command::Shutdown, &gate);
        let commands = Commands::new(
            ShutsDown {
                gate: Arc::clone(&gate),
                gated: Mutex::new(Vec::new()),
            },
            Arc::clone(&gate),
        );
        commands.serve(&mut host).unwrap();
        assert_eq!(*commands.guest.gated.lock().unwrap(), [true]);
        assert!(!host.gated.is_empty());
        assert!(host.gated.iter().all(|&gated| gated));
        let Reply::Failed(reason) = host.reply() else {
            panic!("the guest answer did not reach the host");
        };
        assert_eq!(reason, "shutdown was already requested");
        assert!(!held(&gate));
    }

    #[test]
    fn answers_to_other_commands_leave_the_shutdown_gate_open() {
        let gate = Arc::new(Mutex::new(()));
        let mut host = GatedHost::sending(&Command::Measure, &gate);
        Commands::new(Idle, Arc::clone(&gate))
            .serve(&mut host)
            .unwrap();
        assert!(!host.gated.is_empty());
        assert!(!host.gated.iter().any(|&gated| gated));
        assert!(matches!(host.reply(), Reply::Done));
    }

    #[test]
    fn a_status_is_published_while_a_reclaim_runs() {
        let (started, reclaim_started) = mpsc::channel();
        let (finish_reclaim, finish) = mpsc::channel();
        let commands = Arc::new(Commands::new(
            SlowReclaim {
                started: Mutex::new(started),
                finish: Mutex::new(finish),
            },
            Arc::default(),
        ));
        let mut reclaims = connect(&commands);
        let mut statuses = connect(&commands);

        frame::write_frame(&mut reclaims, &Command::ReclaimMemory).unwrap();
        reclaim_started.recv().unwrap();
        assert!(matches!(ask(&mut statuses, &status()), Reply::Release(1)));
        assert!(matches!(
            ask(&mut statuses, &Command::ReclaimMemory),
            Reply::Failed(_)
        ));

        finish_reclaim.send(()).unwrap();
        assert!(matches!(
            frame::read_frame(&mut reclaims).unwrap(),
            Reply::Done
        ));
    }
}
