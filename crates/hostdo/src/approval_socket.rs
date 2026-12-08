// SPDX-License-Identifier: MIT
use crate::approval::{Decision, Pending};
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

pub const APPROVAL_SOCKET_VAR: &str = "ULTRA_VM_APPROVAL_SOCKET";

// Every line from the server, a status update or the reply, is short; the cap stops a server that
// never ends a line from growing the buffer without bound.
const REPLY_LINE_LIMIT: usize = 64 * 1024;

#[must_use]
pub fn configured_socket() -> Option<PathBuf> {
    socket_from(std::env::var_os(APPROVAL_SOCKET_VAR))
}

fn socket_from(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|path| !path.is_empty()).map(PathBuf::from)
}

#[derive(Debug)]
pub(crate) enum ExchangeError {
    Encode(serde_json::Error),
    Connect(io::Error),
    Send(io::Error),
    Wait(Errno),
    Receive(io::Error),
    ClosedBeforeReply,
    ReplyTooLong,
    MalformedReply {
        as_reply: serde_json::Error,
        as_status: serde_json::Error,
    },
}

impl fmt::Display for ExchangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encode(error) => write!(
                formatter,
                "the request could not be encoded for the approval server: {error}"
            ),
            Self::Connect(error) => {
                write!(
                    formatter,
                    "the approval server could not be reached: {error}"
                )
            }
            Self::Send(error) => write!(
                formatter,
                "the request could not be sent to the approval server: {error}"
            ),
            Self::Wait(error) => {
                write!(formatter, "waiting for the approval server failed: {error}")
            }
            Self::Receive(error) => write!(
                formatter,
                "failed to read reply from approval server: {error}"
            ),
            Self::ClosedBeforeReply => write!(
                formatter,
                "approval server closed connection without replying"
            ),
            Self::ReplyTooLong => write!(
                formatter,
                "approval server sent a line longer than {REPLY_LINE_LIMIT} bytes"
            ),
            Self::MalformedReply {
                as_reply,
                as_status,
            } => write!(
                formatter,
                "approval server sent a line that is neither a reply ({as_reply}) \
                 nor a status update ({as_status})"
            ),
        }
    }
}

impl Error for ExchangeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Encode(error)
            | Self::MalformedReply {
                as_reply: error, ..
            } => Some(error),
            Self::Connect(error) | Self::Send(error) | Self::Receive(error) => Some(error),
            Self::Wait(error) => Some(error),
            Self::ClosedBeforeReply | Self::ReplyTooLong => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatusUpdate {
    status: String,
    #[serde(default)]
    message: Option<String>,
}

impl StatusUpdate {
    pub(crate) fn display_text(&self) -> &str {
        self.message
            .as_deref()
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .unwrap_or(&self.status)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandVerdict {
    approved: bool,
    #[serde(default)]
    reason: Option<String>,
}

impl From<CommandVerdict> for Decision {
    fn from(verdict: CommandVerdict) -> Self {
        if verdict.approved {
            return Self::Approved;
        }
        Self::Denied {
            reason: verdict.reason.filter(|reason| !reason.trim().is_empty()),
        }
    }
}

#[derive(PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct Answer(String);

impl Answer {
    pub(crate) fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Answer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Answer(<withheld>)")
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "PromptReplyLine")]
pub(crate) enum PromptReply {
    Answered(Answer),
    Acknowledged,
    Declined,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerLine {
    answer: Answer,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcknowledgementLine {
    acknowledged: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PromptReplyLine {
    Answer(AnswerLine),
    Acknowledgement(AcknowledgementLine),
    Verdict(CommandVerdict),
}

#[derive(Debug)]
pub(crate) struct PromptApprovedWithoutAnswer;

impl fmt::Display for PromptApprovedWithoutAnswer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an approval without an answer or acknowledgement replies to no prompt")
    }
}

impl TryFrom<PromptReplyLine> for PromptReply {
    type Error = PromptApprovedWithoutAnswer;

    fn try_from(line: PromptReplyLine) -> Result<Self, Self::Error> {
        match line {
            PromptReplyLine::Answer(AnswerLine { answer }) => Ok(Self::Answered(answer)),
            PromptReplyLine::Acknowledgement(AcknowledgementLine { acknowledged: true }) => {
                Ok(Self::Acknowledged)
            }
            PromptReplyLine::Acknowledgement(AcknowledgementLine {
                acknowledged: false,
            })
            | PromptReplyLine::Verdict(CommandVerdict {
                approved: false, ..
            }) => Ok(Self::Declined),
            PromptReplyLine::Verdict(CommandVerdict { approved: true, .. }) => {
                Err(PromptApprovedWithoutAnswer)
            }
        }
    }
}

pub(crate) struct Watch<'fd, C> {
    pub(crate) fd: BorrowedFd<'fd>,
    pub(crate) events: PollFlags,
    pub(crate) cause: C,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Awaited<R, C> {
    Status(StatusUpdate),
    Replied(R),
    Interrupted(C),
}

// nix reports a flag it does not define, such as POLLRDHUP, as no flags at all, yet the kernel
// reports only flags that happened.
fn woke(fd: &PollFd<'_>) -> bool {
    fd.any().unwrap_or(true)
}

fn polled<'watches, 'fd, C>(
    watches: &'watches [Watch<'fd, C>],
) -> impl Iterator<Item = PollFd<'fd>> + 'watches {
    watches
        .iter()
        .map(|watch| PollFd::new(watch.fd, watch.events))
}

fn first_woken<C: Copy>(watches: &[Watch<'_, C>], fds: &[PollFd<'_>]) -> Option<C> {
    watches
        .iter()
        .zip(fds)
        .find(|(_, fd)| woke(fd))
        .map(|(watch, _)| watch.cause)
}

// A line already read from the server must not outrank a watch that woke meanwhile, just as a
// line still in the kernel buffer does not.
fn woken_without_waiting<C: Copy>(watches: &[Watch<'_, C>]) -> Result<Option<C>, ExchangeError> {
    let mut fds: Vec<PollFd> = polled(watches).collect();
    loop {
        match poll(&mut fds, PollTimeout::ZERO) {
            Err(Errno::EINTR) => {}
            Err(error) => return Err(ExchangeError::Wait(error)),
            Ok(_) => return Ok(first_woken(watches, &fds)),
        }
    }
}

pub(crate) struct Exchange {
    stream: UnixStream,
    request: Vec<u8>,
    sent: usize,
    received: Vec<u8>,
}

impl Exchange {
    pub(crate) fn start(socket: &Path, pending: &Pending) -> Result<Self, ExchangeError> {
        let mut request = serde_json::to_vec(pending).map_err(ExchangeError::Encode)?;
        request.push(b'\n');
        let stream = UnixStream::connect(socket).map_err(ExchangeError::Connect)?;
        stream
            .set_nonblocking(true)
            .map_err(ExchangeError::Connect)?;
        Ok(Self {
            stream,
            request,
            sent: 0,
            received: Vec::new(),
        })
    }

    pub(crate) fn await_reply<R: DeserializeOwned, C: Copy>(
        &mut self,
        watches: &[Watch<'_, C>],
    ) -> Result<Awaited<R, C>, ExchangeError> {
        if let Some(end) = self.buffered_line_end() {
            if let Some(cause) = woken_without_waiting(watches)? {
                return Ok(Awaited::Interrupted(cause));
            }
            return self.take_line(end);
        }
        loop {
            let unsent = self.sent < self.request.len();
            let wanted = if unsent {
                PollFlags::POLLIN | PollFlags::POLLOUT
            } else {
                PollFlags::POLLIN
            };
            let (stream_events, interrupted) = {
                let mut fds: Vec<PollFd> =
                    std::iter::once(PollFd::new(self.stream.as_fd(), wanted))
                        .chain(polled(watches))
                        .collect();
                match poll(&mut fds, PollTimeout::NONE) {
                    Err(Errno::EINTR) => continue,
                    Err(error) => return Err(ExchangeError::Wait(error)),
                    Ok(_) => {}
                }
                (fds[0].revents(), first_woken(watches, &fds[1..]))
            };
            if let Some(cause) = interrupted {
                return Ok(Awaited::Interrupted(cause));
            }
            let readable =
                PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL;
            if stream_events.is_none_or(|events| events.intersects(readable)) {
                if let Some(end) = self.receive_available()? {
                    return self.take_line(end);
                }
            } else if stream_events.is_some_and(|events| events.contains(PollFlags::POLLOUT)) {
                self.send_available()?;
            }
        }
    }

    fn send_available(&mut self) -> Result<(), ExchangeError> {
        match (&self.stream).write(&self.request[self.sent..]) {
            Ok(written) => {
                self.sent += written;
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(ExchangeError::Send(error)),
        }
    }

    fn buffered_line_end(&self) -> Option<usize> {
        self.received.iter().position(|byte| *byte == b'\n')
    }

    fn take_line<R: DeserializeOwned, C>(
        &mut self,
        end: usize,
    ) -> Result<Awaited<R, C>, ExchangeError> {
        let line = &self.received[..end];
        let awaited = serde_json::from_slice(line)
            .map(Awaited::Replied)
            .or_else(|as_reply| {
                serde_json::from_slice(line)
                    .map(Awaited::Status)
                    .map_err(|as_status| ExchangeError::MalformedReply {
                        as_reply,
                        as_status,
                    })
            });
        self.received.drain(..=end);
        awaited
    }

    fn receive_available(&mut self) -> Result<Option<usize>, ExchangeError> {
        let searched = self.received.len();
        let room = (REPLY_LINE_LIMIT + 1).saturating_sub(searched);
        let read = (&self.stream)
            .take(u64::try_from(room).map_err(|error| {
                ExchangeError::Receive(io::Error::new(io::ErrorKind::InvalidInput, error))
            })?)
            .read_to_end(&mut self.received);
        if let Some(end) = self.received[searched..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            return Ok(Some(searched + end));
        }
        if self.received.len() > REPLY_LINE_LIMIT {
            return Err(ExchangeError::ReplyTooLong);
        }
        match read {
            Ok(_) => Err(ExchangeError::ClosedBeforeReply),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(ExchangeError::Receive(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::socket::{getsockopt, sockopt};
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct SocketDir {
        dir: PathBuf,
    }

    impl SocketDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hostdo-approval-socket-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).expect("create the socket directory");
            Self { dir }
        }

        fn socket(&self) -> PathBuf {
            self.dir.join("approval.sock")
        }

        fn listen(&self) -> UnixListener {
            UnixListener::bind(self.socket()).expect("listen on the approval socket")
        }
    }

    impl Drop for SocketDir {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.dir) {
                eprintln!("{} was left behind: {error}", self.dir.display());
            }
        }
    }

    fn pending(description: String) -> Pending {
        Pending {
            id: "request-1".into(),
            vm_id: "vm".into(),
            project: "project".into(),
            cwd: "/srv".into(),
            description,
            reason: "The test asks for it".into(),
            command: "git push".into(),
            detached: false,
            prompt: None,
        }
    }

    fn read_request(stream: &UnixStream) -> Pending {
        let mut line = String::new();
        let read = BufReader::new(stream)
            .read_line(&mut line)
            .expect("read the request line");
        assert!(read > 0, "the client closed before sending its request");
        assert!(line.ends_with('\n'), "the request is not one whole line");
        serde_json::from_str(&line).expect("the request line is a pending request")
    }

    fn answer_once(listener: UnixListener, reply: &'static [u8]) -> thread::JoinHandle<Pending> {
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept the client");
            let request = read_request(&stream);
            stream.write_all(reply).expect("send the reply");
            request
        })
    }

    #[derive(Clone, Copy, Debug)]
    enum Delivery {
        OneLinePerAwait,
        AllInOneWrite,
    }

    struct Conversation<R> {
        statuses: Vec<StatusUpdate>,
        ended: Result<R, ExchangeError>,
    }

    fn converse<R: DeserializeOwned>(lines: Vec<Vec<u8>>, delivery: Delivery) -> Conversation<R> {
        let dir = SocketDir::new();
        let listener = dir.listen();
        let (awaiting, next_await) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept the client");
            let request = read_request(&stream);
            match delivery {
                Delivery::AllInOneWrite => {
                    stream.write_all(&lines.concat()).expect("send the lines")
                }
                Delivery::OneLinePerAwait => {
                    for line in &lines {
                        next_await.recv().expect("the client awaits the next line");
                        stream.write_all(line).expect("send the line");
                    }
                }
            }
            request
        });
        let mut statuses = Vec::new();
        let ended = Exchange::start(&dir.socket(), &pending("Push the fix".into())).and_then(
            |mut exchange| loop {
                if matches!(delivery, Delivery::OneLinePerAwait) {
                    awaiting.send(()).expect("the server takes the next await");
                }
                match exchange.await_reply::<R, ()>(&[])? {
                    Awaited::Status(status) => statuses.push(status),
                    Awaited::Replied(reply) => break Ok(reply),
                    Awaited::Interrupted(()) => {
                        panic!("nothing was watched, yet the wait was interrupted")
                    }
                }
            },
        );
        drop(awaiting);
        let request = server.join().expect("the approval server finished");
        assert_eq!(request.id, "request-1");
        assert_eq!(request.description, "Push the fix");
        Conversation { statuses, ended }
    }

    fn ask<R: DeserializeOwned>(reply: &[u8]) -> Result<R, ExchangeError> {
        let conversation = converse(vec![reply.to_vec()], Delivery::AllInOneWrite);
        assert_eq!(conversation.statuses, []);
        conversation.ended
    }

    const QUEUED: &[u8] = b"{\"status\": \"queued\", \"message\": \" Waiting for the user \"}\n";
    const DELIVERED: &[u8] = b"{\"status\": \"delivered\"}\n";

    fn shown(statuses: &[StatusUpdate]) -> Vec<&str> {
        statuses.iter().map(StatusUpdate::display_text).collect()
    }

    fn decide(reply: &'static [u8]) -> Decision {
        Decision::from(ask::<CommandVerdict>(reply).expect("a verdict"))
    }

    fn prompt_reply(reply: &'static [u8]) -> PromptReply {
        ask::<PromptReply>(reply).expect("a prompt reply")
    }

    #[test]
    fn an_unset_or_empty_variable_keeps_the_file_inbox() {
        assert_eq!(socket_from(None), None);
        assert_eq!(socket_from(Some(OsString::new())), None);
        assert_eq!(
            socket_from(Some(OsString::from("/run/approval.sock"))),
            Some(PathBuf::from("/run/approval.sock"))
        );
    }

    #[test]
    fn an_approval_approves_the_command() {
        assert_eq!(decide(b"{\"approved\": true}\n"), Decision::Approved);
    }

    #[test]
    fn a_denial_carries_its_reason() {
        assert_eq!(
            decide(b"{\"approved\": false, \"reason\": \"review first\"}\n"),
            Decision::Denied {
                reason: Some("review first".into())
            }
        );
    }

    #[test]
    fn a_denial_with_a_blank_reason_has_no_reason() {
        for reply in [
            &b"{\"approved\": false, \"reason\": \"\"}\n"[..],
            b"{\"approved\": false, \"reason\": \" \\t \"}\n",
            b"{\"approved\": false}\n",
        ] {
            assert_eq!(decide(reply), Decision::Denied { reason: None });
        }
    }

    #[test]
    fn an_answer_reaches_the_input_prompt() {
        assert_eq!(
            prompt_reply(b"{\"answer\": \"hunter2\"}\n"),
            PromptReply::Answered(Answer("hunter2".into()))
        );
    }

    #[test]
    fn an_answer_is_withheld_from_debug_output() {
        let reply = prompt_reply(b"{\"answer\": \"hunter2\"}\n");
        assert!(!format!("{reply:?}").contains("hunter2"));
    }

    #[test]
    fn an_acknowledgement_reaches_the_notification() {
        assert_eq!(
            prompt_reply(b"{\"acknowledged\": true}\n"),
            PromptReply::Acknowledged
        );
    }

    #[test]
    fn a_refused_prompt_is_declined() {
        for reply in [
            &b"{\"approved\": false}\n"[..],
            b"{\"approved\": false, \"reason\": \"no\"}\n",
            b"{\"acknowledged\": false}\n",
        ] {
            assert_eq!(prompt_reply(reply), PromptReply::Declined);
        }
    }

    #[test]
    fn an_approval_without_an_answer_replies_to_no_prompt() {
        assert!(matches!(
            ask::<PromptReply>(b"{\"approved\": true}\n"),
            Err(ExchangeError::MalformedReply { .. })
        ));
    }

    #[test]
    fn a_reply_mixing_two_forms_is_malformed() {
        assert!(matches!(
            ask::<PromptReply>(b"{\"approved\": false, \"answer\": \"hunter2\"}\n"),
            Err(ExchangeError::MalformedReply { .. })
        ));
        assert!(matches!(
            ask::<CommandVerdict>(b"{\"approved\": true, \"answer\": \"yes\"}\n"),
            Err(ExchangeError::MalformedReply { .. })
        ));
    }

    #[test]
    fn a_reply_that_is_not_json_is_malformed() {
        assert!(matches!(
            ask::<CommandVerdict>(b"approved\n"),
            Err(ExchangeError::MalformedReply { .. })
        ));
    }

    #[test]
    fn a_reply_answering_a_command_with_a_prompt_reply_is_malformed() {
        assert!(matches!(
            ask::<CommandVerdict>(b"{\"answer\": \"yes\"}\n"),
            Err(ExchangeError::MalformedReply { .. })
        ));
    }

    #[test]
    fn a_closed_connection_without_a_reply_line_is_no_reply() {
        assert!(matches!(
            ask::<CommandVerdict>(b""),
            Err(ExchangeError::ClosedBeforeReply)
        ));
        assert!(matches!(
            ask::<CommandVerdict>(b"{\"approved\": true}"),
            Err(ExchangeError::ClosedBeforeReply)
        ));
    }

    #[test]
    fn status_lines_before_a_verdict_are_reported_in_order() {
        for delivery in [Delivery::OneLinePerAwait, Delivery::AllInOneWrite] {
            let conversation = converse::<CommandVerdict>(
                vec![
                    QUEUED.to_vec(),
                    DELIVERED.to_vec(),
                    b"{\"approved\": false, \"reason\": \"not now\"}\n".to_vec(),
                ],
                delivery,
            );
            assert_eq!(
                shown(&conversation.statuses),
                ["Waiting for the user", "delivered"],
                "{delivery:?}"
            );
            assert_eq!(
                conversation.ended.map(Decision::from).expect("a verdict"),
                Decision::Denied {
                    reason: Some("not now".into())
                },
                "{delivery:?}"
            );
        }
    }

    #[test]
    fn status_lines_before_a_prompt_reply_are_reported_in_order() {
        for delivery in [Delivery::OneLinePerAwait, Delivery::AllInOneWrite] {
            let conversation = converse::<PromptReply>(
                vec![
                    QUEUED.to_vec(),
                    DELIVERED.to_vec(),
                    b"{\"answer\": \"hunter2\"}\n".to_vec(),
                ],
                delivery,
            );
            assert_eq!(
                shown(&conversation.statuses),
                ["Waiting for the user", "delivered"],
                "{delivery:?}"
            );
            assert_eq!(
                conversation.ended.expect("a prompt reply"),
                PromptReply::Answered(Answer("hunter2".into())),
                "{delivery:?}"
            );
        }
    }

    #[test]
    fn a_status_without_a_message_is_shown_by_its_status() {
        for line in [
            r#"{"status": "queued"}"#,
            r#"{"status": "queued", "message": null}"#,
            r#"{"status": "queued", "message": " \t "}"#,
        ] {
            let status: StatusUpdate = serde_json::from_str(line).expect("a status update");
            assert_eq!(status.display_text(), "queued", "{line}");
        }
    }

    #[test]
    fn a_status_line_with_an_unknown_field_is_malformed() {
        let conversation = converse::<CommandVerdict>(
            vec![b"{\"status\": \"queued\", \"position\": 3}\n".to_vec()],
            Delivery::AllInOneWrite,
        );
        assert_eq!(conversation.statuses, []);
        assert!(matches!(
            conversation.ended,
            Err(ExchangeError::MalformedReply { .. })
        ));
    }

    #[test]
    fn a_closed_connection_after_status_lines_is_no_reply() {
        let conversation =
            converse::<CommandVerdict>(vec![QUEUED.to_vec()], Delivery::AllInOneWrite);
        assert_eq!(shown(&conversation.statuses), ["Waiting for the user"]);
        assert!(matches!(
            conversation.ended,
            Err(ExchangeError::ClosedBeforeReply)
        ));
    }

    #[test]
    fn a_reply_line_over_the_limit_is_refused() {
        for status_lines in [&[][..], &[QUEUED]] {
            let mut lines: Vec<u8> = status_lines.concat();
            lines.resize(lines.len() + REPLY_LINE_LIMIT + 1, b' ');
            refuse_overlong_line(lines, status_lines.len());
        }
    }

    fn refuse_overlong_line(lines: Vec<u8>, status_lines: usize) {
        let dir = SocketDir::new();
        let listener = dir.listen();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept the client");
            read_request(&stream);
            match stream.write_all(&lines) {
                Ok(()) => {}
                Err(error) => assert!(
                    matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ),
                    "sending the long reply failed: {error}"
                ),
            }
        });
        let mut exchange =
            Exchange::start(&dir.socket(), &pending("Push".into())).expect("connect");
        for _ in 0..status_lines {
            assert!(matches!(
                exchange.await_reply::<CommandVerdict, ()>(&[]),
                Ok(Awaited::Status(_))
            ));
        }
        assert!(matches!(
            exchange.await_reply::<CommandVerdict, ()>(&[]),
            Err(ExchangeError::ReplyTooLong)
        ));
        drop(exchange);
        server.join().expect("the approval server finished");
    }

    #[test]
    fn each_line_at_the_limit_is_read_even_when_lines_share_a_write() {
        let mut at_limit = b"{\"approved\": true}".to_vec();
        at_limit.resize(REPLY_LINE_LIMIT, b' ');
        at_limit.push(b'\n');
        let mut status_at_limit = QUEUED.to_vec();
        status_at_limit.truncate(status_at_limit.len() - 1);
        status_at_limit.resize(REPLY_LINE_LIMIT, b' ');
        status_at_limit.push(b'\n');
        for status_lines in [vec![], vec![QUEUED.to_vec()], vec![status_at_limit]] {
            let expected = status_lines.len();
            let conversation = converse::<CommandVerdict>(
                status_lines.into_iter().chain([at_limit.clone()]).collect(),
                Delivery::AllInOneWrite,
            );
            assert_eq!(conversation.statuses.len(), expected);
            assert!(matches!(
                conversation.ended,
                Ok(CommandVerdict { approved: true, .. })
            ));
        }
    }

    #[test]
    fn a_missing_server_is_unreachable() {
        let dir = SocketDir::new();
        assert!(matches!(
            Exchange::start(&dir.socket(), &pending("Push".into())),
            Err(ExchangeError::Connect(_))
        ));
    }

    #[test]
    fn a_request_larger_than_the_socket_buffers_is_sent_whole() {
        let (probe, _peer) = UnixStream::pair().expect("a socket pair");
        let buffered = getsockopt(&probe, sockopt::SndBuf).expect("the send buffer size")
            + getsockopt(&probe, sockopt::RcvBuf).expect("the receive buffer size");
        let description = "x".repeat(2 * buffered);
        let dir = SocketDir::new();
        let server = answer_once(dir.listen(), b"{\"approved\": true}\n");
        let mut exchange =
            Exchange::start(&dir.socket(), &pending(description.clone())).expect("connect");
        assert!(matches!(
            exchange.await_reply::<CommandVerdict, ()>(&[]),
            Ok(Awaited::Replied(CommandVerdict { approved: true, .. }))
        ));
        let request = server.join().expect("the approval server finished");
        assert_eq!(request.description, description);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct PeerLeft;

    #[test]
    fn a_leaving_peer_cancels_the_request_and_closes_the_connection() {
        let dir = SocketDir::new();
        let listener = dir.listen();
        let (received, request_arrived) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept the client");
            read_request(&stream);
            stream.set_nonblocking(true).expect("check without waiting");
            let mut byte = [0u8; 1];
            assert_eq!(
                stream.read(&mut byte).map_err(|error| error.kind()),
                Err(io::ErrorKind::WouldBlock),
                "the client stopped writing before it was cancelled"
            );
            stream.set_nonblocking(false).expect("wait again");
            received.send(()).expect("report the request");
            stream
                .read(&mut byte)
                .expect("wait for the client to leave")
        });
        let (watched, peer) = UnixStream::pair().expect("a socket pair");
        let leaving = thread::spawn(move || {
            request_arrived.recv().expect("the request arrived");
            drop(peer);
        });
        let mut exchange =
            Exchange::start(&dir.socket(), &pending("Push".into())).expect("connect");
        let peer_left = Watch {
            fd: watched.as_fd(),
            events: PollFlags::from_bits_retain(nix::libc::POLLRDHUP),
            cause: PeerLeft,
        };
        let awaited = exchange
            .await_reply::<CommandVerdict, _>(&[peer_left])
            .expect("the wait ends");
        assert!(matches!(awaited, Awaited::Interrupted(PeerLeft)));
        drop(exchange);
        leaving.join().expect("the peer left");
        assert_eq!(
            server.join().expect("the approval server finished"),
            0,
            "the server read more than the request"
        );
    }

    #[test]
    fn a_leaving_peer_outranks_a_reply_already_read() {
        let dir = SocketDir::new();
        let server = answer_once(
            dir.listen(),
            b"{\"status\": \"queued\"}\n{\"approved\": true}\n",
        );
        let (watched, peer) = UnixStream::pair().expect("a socket pair");
        let mut exchange =
            Exchange::start(&dir.socket(), &pending("Push".into())).expect("connect");
        let peer_left = [Watch {
            fd: watched.as_fd(),
            events: PollFlags::from_bits_retain(nix::libc::POLLRDHUP),
            cause: PeerLeft,
        }];
        assert!(matches!(
            exchange.await_reply::<CommandVerdict, _>(&peer_left),
            Ok(Awaited::Status(_))
        ));
        assert!(
            exchange.buffered_line_end().is_some(),
            "the reply was not read together with the status line"
        );
        drop(peer);
        assert!(matches!(
            exchange.await_reply::<CommandVerdict, _>(&peer_left),
            Ok(Awaited::Interrupted(PeerLeft))
        ));
        server.join().expect("the approval server finished");
    }
}
