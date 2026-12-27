//! What processes on a Node write, over a real `kleyad` and `kleya-noded`: every byte arrives as
//! it was written, and nothing that is lost is reported as success.

use super::{assert_safe, with_a_closed_stream, READABLE};
use nix::{
    pty::{openpty, Winsize},
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use std::{
    fs,
    io::{Read as _, Write as _},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

/// Longest wait for a command that is about to end.
const END_LIMIT: Duration = Duration::from_secs(30);

/// Bytes that a terminal acts on, and some that are not UTF-8. Without a line feed, no terminal
/// between the process and the test adds a byte.
const ON_A_TERMINAL: &[u8] = b"\x1b[2J\xe2\x80\xae\xc2\x9b\ttab\xff<end>";

type Kleya<'a> = &'a dyn Fn(&[&str]) -> Command;

/// Run every check. `kleya` makes a command for a controller that is paired with the Node
/// `studio`, whose home directory is `home`. `work` is a directory of the controller.
pub fn check(kleya: Kleya<'_>, home: &Path, work: &Path) {
    pipes_carry_every_byte(kleya, home, work);
    terminals_carry_every_byte(kleya, home);
    a_session_reference_is_text(kleya, home, work);
    lost_output_is_not_success(kleya);
    a_command_does_not_wait_for_more_input(kleya);
    an_interrupt_ends_a_command_that_nobody_reads(kleya);
    an_interrupt_ends_the_program_on_the_node(kleya, home);
}

/// Wait for the end of `child`, but not for ever.
#[track_caller]
fn wait(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + END_LIMIT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the command does not end");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pipes_carry_every_byte(kleya: Kleya<'_>, home: &Path, work: &Path) {
    let every_byte = 0..=u8::MAX;
    let bytes: Vec<u8> = every_byte.chain(ON_A_TERMINAL.iter().copied()).collect();
    fs::write(home.join("raw.bin"), &bytes).unwrap();
    let job = work.join("raw.json");
    fs::write(&job, r#"{"version":1,"commands":[["/bin/cat","raw.bin"]]}"#).unwrap();
    let both = "cat raw.bin; cat raw.bin >&2";
    for (args, on_both) in [
        (
            &["node", "exec", "studio", "--", "/bin/sh", "-c", both][..],
            true,
        ),
        (
            &["node", "harness", "studio", "--", "/bin/sh", "-c", both],
            true,
        ),
        (&["node", "apply", "studio", job.to_str().unwrap()], false),
    ] {
        let out = kleya(args).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {said}");
        assert!(out.stdout == bytes, "{args:?}: {:?}", out.stdout);
        if on_both {
            assert!(out.stderr == bytes, "{args:?}: {:?}", out.stderr);
        }
    }

    // Both on one terminal or file, as an operator sees them. They travel apart, so parts of one
    // may appear between parts of the other, in whichever order they were written.
    let args = ["node", "exec", "studio", "--", "/bin/sh", "-c", both];
    let shared = work.join("both.bin");
    let file = fs::File::create(&shared).unwrap();
    let mut command = kleya(&args);
    command.stdout(file.try_clone().unwrap()).stderr(file);
    assert!(command.status().unwrap().success());
    let shown = fs::read(&shared).unwrap();
    assert!(is_mix_of(&shown, &bytes, &bytes), "{shown:?}");
    for damaged in [&shown[1..], &[&shown[..], b"x"].concat()] {
        assert!(!is_mix_of(damaged, &bytes, &bytes));
    }
    assert!(is_mix_of(b"a1b2", b"ab", b"12") && !is_mix_of(b"b1a2", b"ab", b"12"));
}

/// Whether `whole` consists of all of `one` and all of `other`, each in its own order.
fn is_mix_of(whole: &[u8], one: &[u8], other: &[u8]) -> bool {
    if whole.len() != one.len() + other.len() {
        return false;
    }
    // Whether the bytes seen so far can be the first `taken` of `one` and the rest from `other`.
    let mut possible = vec![false; one.len() + 1];
    possible[0] = true;
    for (seen, byte) in whole.iter().enumerate() {
        for taken in (0..=one.len()).rev() {
            let from_other = seen.checked_sub(taken).and_then(|at| other.get(at));
            let stays = possible[taken] && from_other == Some(byte);
            let advances = taken > 0 && possible[taken - 1] && one[taken - 1] == *byte;
            possible[taken] = stays || advances;
        }
    }
    possible[one.len()]
}

/// Run `command` on a terminal, type `keys` and return what appears, once `kleya` has ended.
fn on_a_terminal(mut command: Command, keys: &[u8]) -> Vec<u8> {
    let size = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(Some(&size), None).unwrap();
    command
        .stdin(pty.slave.try_clone().unwrap())
        .stdout(pty.slave.try_clone().unwrap())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    drop(command);
    let mut screen = fs::File::from(pty.master);
    screen.write_all(keys).unwrap();
    let mut reader = screen.try_clone().unwrap();
    let shown = std::thread::spawn(move || {
        let (mut shown, mut chunk) = (Vec::new(), [0; 256]);
        // The end of a terminal is an error on Linux.
        while let Ok(count @ 1..) = reader.read(&mut chunk) {
            shown.extend_from_slice(&chunk[..count]);
        }
        shown
    });
    // No key is pressed after the process has ended.
    assert!(wait(&mut child).success());
    drop(pty.slave);
    shown.join().unwrap()
}

fn terminals_carry_every_byte(kleya: Kleya<'_>, home: &Path) {
    fs::write(home.join("raw.bin"), ON_A_TERMINAL).unwrap();
    let args = [
        "node", "harness", "studio", "--pty", "--", "/bin/cat", "raw.bin",
    ];
    let shown = on_a_terminal(kleya(&args), b"");
    assert!(shown == ON_A_TERMINAL, "{shown:?}");

    // A login shell adds a prompt and repeats what is typed. Without this file, zsh asks a new
    // user questions first.
    fs::write(home.join(".zshrc"), "").unwrap();
    let shown = on_a_terminal(kleya(&["connect", "studio"]), b"cat raw.bin; exit\r");
    let whole = shown
        .windows(ON_A_TERMINAL.len())
        .any(|part| part == ON_A_TERMINAL);
    assert!(whole, "{shown:?}");
}

/// The reference is not output of a process: it is checked by the Node and escaped here.
fn a_session_reference_is_text(kleya: Kleya<'_>, home: &Path, work: &Path) {
    let machine = work.join("adapter.json");
    let settings = r#"{"version":1,"terminal":{
        "name":"cat","launch":["/bin/sh","-c","cat reference"],"result":"line"}}"#;
    fs::write(&machine, settings).unwrap();
    let configure = ["node", "configure", "studio", machine.to_str().unwrap()];
    let configured = kleya(&configure).output().unwrap();
    assert!(configured.status.success(), "{configured:?}");

    let terminal = ["node", "terminal", "studio", "--", "/bin/true"];
    fs::write(home.join("reference"), format!("{READABLE}\u{202e}1\n")).unwrap();
    let out = kleya(&terminal).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let shown = String::from_utf8(out.stdout).unwrap();
    assert_eq!(shown, format!("{READABLE}\\u202e1\n"));

    fs::write(home.join("reference"), "forged\u{1b}[2J\n").unwrap();
    let out = kleya(&terminal).output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        (out.status.code(), out.stdout),
        (Some(74), vec![]),
        "{said}"
    );
    assert_safe(&said);
    assert!(!said.contains("forged"), "{said}");
}

fn lost_output_is_not_success(kleya: Kleya<'_>) {
    let exec = |script: &str| kleya(&["node", "exec", "studio", "--", "/bin/sh", "-c", script]);
    let endless = "while :; do echo again; done";
    for (script, stdout) in [("echo a", true), ("echo a >&2", false), (endless, true)] {
        let (code, said) = with_a_closed_stream(exec(script), stdout);
        assert_eq!(code, 74, "{script}: {said}");
    }
    // The status of the process says more.
    let (code, said) = with_a_closed_stream(exec("echo a; exit 3"), true);
    assert_eq!((code, said.as_str()), (3, ""));
}

/// A process that has ended needs no input, although `kleya` still tries to read some.
fn a_command_does_not_wait_for_more_input(kleya: Kleya<'_>) {
    let mut command = kleya(&["node", "exec", "studio", "--", "/bin/echo", "done"]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let keyboard = child.stdin.take();
    assert!(wait(&mut child).success());
    drop(keyboard);
    let mut shown = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut shown)
        .unwrap();
    assert_eq!(shown, "done\n");
}

/// Its last write waits for a reader, and that does not keep the command.
fn an_interrupt_ends_a_command_that_nobody_reads(kleya: Kleya<'_>) {
    let endless = "while :; do echo again; done";
    let mut command = kleya(&["node", "exec", "studio", "--", "/bin/sh", "-c", endless]);
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    // It runs, and has time to fill the pipe.
    stdout.read_exact(&mut [0; 6]).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let process = Pid::from_raw(i32::try_from(child.id()).unwrap());
    kill(process, Signal::SIGINT).unwrap();
    assert_eq!(wait(&mut child).code(), Some(130));
}

/// The program is told to end and has time to do so, although `kleya` does not wait for it. What
/// it still writes goes nowhere and does not stop it.
fn an_interrupt_ends_the_program_on_the_node(kleya: Kleya<'_>, home: &Path) {
    let told = home.join("told-to-end");
    let script = format!(
        "trap 'echo ending; echo ending >&2; sleep 0.2; echo yes > \"{}\"; exit' TERM; \
         echo ready; while :; do sleep 0.1; done",
        told.display()
    );
    let mut command = kleya(&["node", "exec", "studio", "--", "/bin/sh", "-c", &script]);
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut [0; 6]).unwrap();
    let process = Pid::from_raw(i32::try_from(child.id()).unwrap());
    kill(process, Signal::SIGINT).unwrap();
    assert_eq!(wait(&mut child).code(), Some(130));
    let since = Instant::now();
    while fs::read_to_string(&told).unwrap_or_default() != "yes\n" {
        assert!(since.elapsed() < Duration::from_secs(20), "it was not told");
        std::thread::sleep(Duration::from_millis(10));
    }
}
