//! A Node that refuses a request or loses its session while `kleya` waits for something else.

use super::*;
use std::{io::Write as _, net::Shutdown, ops::RangeInclusive};

const REASON: &str = "the working directory is gone";
/// Steps of the session, before the Node has read `Start`.
const FIRST: usize = 6;
/// Between the two parts of a frame.
const PAUSE: Duration = Duration::from_millis(20);

const EXEC: &[&str] = &["node", "exec", NODE, "--", "true"];
const HARNESS: &[&str] = &["node", "harness", NODE, "--", "true"];
const APPLY: &[&str] = &["node", "apply", NODE, "job.json"];
const CONNECT: &[&str] = &["connect", NODE];
const ON_TERMINAL: &[&str] = &["node", "harness", "--pty", NODE, "--", "true"];

/// How the Node ends a session.
#[derive(Debug, Clone, Copy)]
enum End {
    Invalid,
    Failed,
    Closed,
}

impl End {
    async fn come(self, mut control: &ControlStream) {
        let reason = REASON.to_owned();
        let frame = match self {
            Self::Invalid => NodeFrame::Invalid { reason },
            Self::Failed => NodeFrame::Failed { reason },
            Self::Closed => return control.shutdown(Shutdown::Both).unwrap(),
        };
        let mut sent = Vec::new();
        write_frame(&mut sent, &frame).await.unwrap();
        let (first, rest) = sent.split_at(sent.len() / 2);
        control.write_all(first).unwrap();
        tokio::time::sleep(PAUSE).await;
        control.write_all(rest).unwrap();
    }

    /// The exit code and what is said, for a request that `runs` a program or not.
    fn expected(self, runs: bool) -> (i32, String) {
        let lost = format!("io: the connection to Node '{NODE}' ended before");
        match self {
            Self::Invalid => (2, REASON.into()),
            Self::Failed => (74, format!("io: {REASON}")),
            Self::Closed if runs => (74, format!("{lost} the program did. ")),
            Self::Closed => (74, format!("{lost} it answered. ")),
        }
    }
}

/// Run `command`, whose Node falls silent at the step `silent_at` and then ends the session.
/// Return the exit code and what was said.
async fn ended_at(
    user: &User,
    mut command: Command,
    silent_at: usize,
    end: End,
) -> (Option<i32>, String) {
    let fake = Fake::new(user, silent_at);
    let (silent, control) = (Arc::clone(&fake.silent), Arc::clone(&fake.control));
    let mut child = command.spawn().unwrap();
    drop(command);
    let mut stderr = child.stderr.take().unwrap();
    let serving = tokio::spawn(fake.serve());
    let wait = tokio::time::timeout(LIMIT, silent.notified()).await;
    wait.unwrap_or_else(|_| panic!("the command does not reach step {silent_at}"));
    let control = control.lock().unwrap().take().unwrap();
    end.come(&control).await;
    let status = tokio::time::timeout(LIMIT, child.wait()).await;
    let status = status.unwrap_or_else(|_| panic!("goes on after {end:?} at step {silent_at}"));
    let mut said = String::new();
    stderr.read_to_string(&mut said).await.unwrap();
    end_serving(serving).await;
    (status.unwrap().code(), said)
}

/// End the session of `args` in each way at each of `steps`.
async fn end_everywhere(user: &User, args: &[&str], steps: RangeInclusive<usize>, runs: bool) {
    for silent_at in steps {
        for end in [End::Invalid, End::Failed, End::Closed] {
            let (code, said) = ended_at(user, user.kleya(args), silent_at, end).await;
            let (expected, reason) = end.expected(runs);
            assert_eq!(code, Some(expected), "{args:?} {silent_at} {end:?}: {said}");
            assert!(said.contains(&reason), "{args:?} {silent_at}: {said}");
        }
    }
}

#[tokio::test]
async fn a_program_that_a_node_refuses_ends_the_command_at_once() {
    let user = User::new();
    // Two steps for the input, three for each output, and one for the end of the program.
    for args in [EXEC, HARNESS] {
        end_everywhere(&user, args, FIRST..=FIRST + 8, true).await;
    }
}

#[tokio::test]
async fn a_shell_that_a_node_refuses_ends_the_command_at_once() {
    let user = User::new();
    for args in [CONNECT, ON_TERMINAL] {
        // The last one is on a raw terminal.
        for silent_at in FIRST..=FIRST + 5 {
            for end in [End::Invalid, End::Failed, End::Closed] {
                let pty = nix::pty::openpty(None, None).unwrap();
                let side = || Stdio::from(pty.slave.try_clone().unwrap());
                let before = settings(&pty.slave);
                let mut command = user.kleya(args);
                command.stdin(side()).stdout(side());
                let (code, said) = ended_at(&user, command, silent_at, end).await;
                let (expected, reason) = end.expected(true);
                assert_eq!(code, Some(expected), "{args:?} {silent_at} {end:?}: {said}");
                assert!(said.contains(&reason), "{args:?} {silent_at}: {said}");
                assert_eq!(settings(&pty.slave), before);
            }
        }
    }
}

#[tokio::test]
async fn a_job_that_a_node_refuses_ends_the_command_at_once() {
    let user = User::new();
    // The document, the step and its streams.
    end_everywhere(&user, APPLY, FIRST..=FIRST + 8, true).await;
    // The end of the step and that of the job, which follow the end of the output.
    end_everywhere(&user, APPLY, FIRST + 10..=FIRST + 11, true).await;
}

#[tokio::test]
async fn a_node_that_refuses_settings_a_copy_or_a_terminal_ends_the_command_at_once() {
    let user = User::new();
    let configure = ["node", "configure", NODE, "machine.json"];
    end_everywhere(&user, &configure, FIRST..=FIRST + 2, false).await;
    let terminal = ["node", "terminal", NODE, "--", "true"];
    end_everywhere(&user, &terminal, FIRST..=FIRST, false).await;
    // Also while the Node reads nothing of an upload, and at each part of a download.
    let upload = ["node", "copy", NODE, "large", ":there"];
    end_everywhere(&user, &upload, FIRST..=FIRST + 4, false).await;
    let download = ["node", "copy", NODE, ":there", "files/here"];
    end_everywhere(&user, &download, FIRST..=FIRST + 7, false).await;
    assert_eq!(names(&user.path("files")), Vec::<String>::new());
    // With `--resume`, what has arrived is kept, and is never taken for the whole file.
    let resume = [&download[..], &["--resume"]].concat();
    end_everywhere(&user, &resume, FIRST..=FIRST + 7, false).await;
    assert_eq!(names(&user.path("files")), ["here.kleya-part"]);
    let kept = fs::read(user.path("files/here.kleya-part")).unwrap();
    assert!(REMOTE_BYTES.starts_with(&kept));
}

/// What happens to the streams of a program that has ended before they are open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Streams {
    Late,
    Never,
    /// `kleyad` ends too, so nobody announces them any more.
    Gone,
}

impl Fake {
    /// Serve a program whose end arrives in two parts, before and after its input opens, and
    /// before its output.
    async fn serve_early_end(mut self, streams: Streams) {
        let mut client = self.connect().await;
        let _start: NodeFrame = read_frame(&mut client.control).await.unwrap();
        let mut last = Vec::new();
        write_frame(&mut last, &self.last).await.unwrap();
        let (first, rest) = last.split_at(last.len() / 2);
        client.control.write_all(first).await.unwrap();
        tokio::time::sleep(PAUSE).await;
        let _input = self.opened(&mut client.bus).await;
        client.control.write_all(rest).await.unwrap();
        tokio::time::sleep(PAUSE).await;
        match streams {
            Streams::Late => {}
            Streams::Never => {
                self.silent.notify_one();
                return std::future::pending().await;
            }
            Streams::Gone => return,
        }
        for role in [StreamRole::Output, StreamRole::Stderr] {
            let mut stream = self.sent_by_node(&mut client.bus, role).await;
            stream.write_all(b"late\n").await.unwrap();
        }
        self.close(client).await;
    }
}

#[tokio::test]
async fn an_end_that_arrives_before_the_streams_is_not_lost() {
    let user = User::new();
    let shortage = "memory ran out: the kernel ended 1 process of this session";
    for (streams, status, code) in [
        (Streams::Late, 0, 0),
        (Streams::Late, 3, 77),
        (Streams::Gone, 0, 74),
        (Streams::Gone, 3, 77),
        (Streams::Never, 3, 130),
    ] {
        let mut fake = Fake::new(&user, usize::MAX);
        fake.last = NodeFrame::Finished {
            status,
            memory: Some(MemoryShortage {
                ended: 1,
                scope: ShortageScope::Machine,
                limit_bytes: None,
            }),
        };
        let silent = Arc::clone(&fake.silent);
        let child = user.kleya(EXEC).spawn().unwrap();
        let serving = tokio::spawn(fake.serve_early_end(streams));
        if streams == Streams::Never {
            tokio::time::timeout(LIMIT, silent.notified())
                .await
                .unwrap();
            interrupt(&child);
        }
        let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
        let ended = ended.unwrap_or_else(|_| panic!("goes on: {streams:?}"));
        let ended = ended.unwrap();
        serving.abort();
        let _ = serving.await;
        let said = String::from_utf8(ended.stderr).unwrap();
        assert_eq!(ended.status.code(), Some(code), "{streams:?}: {said}");
        assert_eq!(said.matches(shortage).count(), 1, "{streams:?}: {said}");
        let late = streams == Streams::Late;
        assert_eq!(ended.stdout == b"late\n", late, "{streams:?}");
        assert_eq!(said.contains("late\n"), late, "{streams:?}: {said}");
    }
}

/// How much a program writes. More than the pipe between `kleya` and its reader takes, but until
/// all streams are open nobody reads it, and a socket of macOS holds only 8 KiB.
const fn earlier_bytes(all_open: bool) -> usize {
    if all_open || cfg!(target_os = "linux") {
        200_000
    } else {
        4_096
    }
}

impl Fake {
    /// Serve a program that writes and whose session then ends without its status, after its errors
    /// have a stream or before.
    async fn serve_output(mut self, end: End, all_open: bool) {
        let mut client = self.connect().await;
        let start: NodeFrame = read_frame(&mut client.control).await.unwrap();
        // The input of the program, or the document of the job.
        let _input = self.opened(&mut client.bus).await;
        let request = match start {
            NodeFrame::Start { request, .. } => request,
            other => panic!("no start: {other:?}"),
        };
        if matches!(request, NodeRequest::Apply { .. }) {
            let step = NodeFrame::Step { step: 1 };
            write_frame(&mut client.control, &step).await.unwrap();
        }
        let mut output = self.sent_by_node(&mut client.bus, StreamRole::Output).await;
        let mut errors = None;
        if all_open {
            errors = Some(self.sent_by_node(&mut client.bus, StreamRole::Stderr).await);
        }
        // All but what `kleya` holds has left here once this is over.
        let written = vec![b'x'; earlier_bytes(all_open)];
        output.write_all(&written).await.unwrap();
        let control = self.control.lock().unwrap().take().unwrap();
        end.come(&control).await;
        // The streams stay open, as those of a Node whose network has gone.
        std::future::pending::<()>().await;
        drop(errors);
    }
}

#[tokio::test]
async fn output_that_has_arrived_is_not_cut_off_by_the_end_of_the_session() {
    let user = User::new();
    let ends = [End::Invalid, End::Failed, End::Closed];
    let cases = |end| [(EXEC, end, true), (EXEC, end, false), (APPLY, end, false)];
    for (args, end, all_open) in ends.into_iter().flat_map(cases) {
        let fake = Fake::new(&user, usize::MAX);
        let child = user.kleya(args).spawn().unwrap();
        let serving = tokio::spawn(fake.serve_output(end, all_open));
        // Nobody reads the output while the session ends.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
        let ended = ended
            .unwrap_or_else(|_| panic!("goes on: {end:?}"))
            .unwrap();
        serving.abort();
        let _ = serving.await;
        let said = String::from_utf8(ended.stderr).unwrap();
        let (code, reason) = end.expected(true);
        assert_eq!(ended.status.code(), Some(code), "{end:?}: {said}");
        assert!(said.contains(&reason), "{end:?}: {said}");
        assert_eq!(
            ended.stdout.len(),
            earlier_bytes(all_open),
            "{args:?} {end:?} {all_open}"
        );
    }
}

impl Fake {
    /// Take an upload, stop reading it, and never say why.
    async fn serve_broken_upload(mut self) {
        let mut client = self.connect().await;
        let _start: NodeFrame = read_frame(&mut client.control).await.unwrap();
        let accepted = NodeFrame::File {
            size: 0,
            mode: 0o600,
            offset: 0,
        };
        write_frame(&mut client.control, &accepted).await.unwrap();
        drop(self.opened(&mut client.bus).await);
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.silent.notify_one();
        std::future::pending::<()>().await;
    }
}

#[tokio::test]
async fn an_interrupt_ends_the_wait_for_the_reason_of_a_node() {
    let user = User::new();
    let fake = Fake::new(&user, usize::MAX);
    let silent = Arc::clone(&fake.silent);
    let upload = ["node", "copy", NODE, "large", ":there"];
    let child = user.kleya(&upload).spawn().unwrap();
    let serving = tokio::spawn(fake.serve_broken_upload());
    let wait = tokio::time::timeout(LIMIT, silent.notified()).await;
    wait.unwrap();
    interrupt(&child);
    let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
    let ended = ended.unwrap().unwrap();
    serving.abort();
    let _ = serving.await;
    let said = String::from_utf8(ended.stderr).unwrap();
    // Without the interrupt, this is the broken stream and 74.
    assert_eq!(ended.status.code(), Some(130), "{said}");
    assert!(said.contains("cancelled: box-1"), "{said}");
}
