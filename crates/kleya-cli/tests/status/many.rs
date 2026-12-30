//! Many Nodes at once, Nodes that never answer, and an operator who does not wait.

use super::*;
use rustix::process::{kill_process, Pid, Signal};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

/// A `kleyad` that answers nobody until as many Nodes are asked as may be at once.
struct Gate {
    asked: AtomicUsize,
    /// Closed once everybody may go on.
    open: Semaphore,
}

/// Serve `count` Nodes. The most that were asked at the same time end up in `most`.
fn gated(user: &User, count: usize, most: Arc<AtomicUsize>) -> Kleyad {
    let listener = PrivateUnixListener::bind(user.path("run").join(KLEYAD_SOCKET_NAME)).unwrap();
    let gate = Arc::new(Gate {
        asked: AtomicUsize::new(0),
        open: Semaphore::new(0),
    });
    let together = count.min(16);
    Kleyad(tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let (gate, most) = (Arc::clone(&gate), Arc::clone(&most));
            tokio::spawn(async move {
                let _hello: BusHello = read_frame(&mut stream).await.unwrap();
                while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
                    let BusRequest::RemoteCoreRequest { frame, .. } = request else {
                        let answer = local(&request);
                        write_frame(&mut stream, &answer).await.unwrap();
                        continue;
                    };
                    if frame == CoreFrame::Park {
                        let asked = gate.asked.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(asked, Ordering::SeqCst);
                        if asked == together {
                            // For good, and it does no harm to do so again.
                            gate.open.close();
                        }
                        assert!(gate.open.acquire().await.is_err(), "it has no permits");
                    } else if frame == CoreFrame::ListCapabilities {
                        // This Node gives its place back after this answer at the earliest.
                        gate.asked.fetch_sub(1, Ordering::SeqCst);
                    }
                    let Answer::Give(answer) = well(&frame) else {
                        unreachable!()
                    };
                    write_frame(&mut stream, &answer).await.unwrap();
                }
            });
        }
    }))
}

fn local(request: &BusRequest) -> BusResponse {
    match request {
        BusRequest::HostInfo => BusResponse::HostInfo {
            endpoint_id: endpoint('a'),
            pqc_digest: digest('b'),
            fingerprint: digest('c'),
            revision: LOCAL_REVISION.to_owned(),
            relay_url: None,
            direct_addrs: Vec::new(),
        },
        BusRequest::ListCapabilities => BusResponse::Capabilities {
            capabilities: Vec::new(),
        },
        other => unreachable!("unexpected request {other:?}"),
    }
}

#[tokio::test]
async fn sixteen_nodes_are_asked_at_the_same_time_and_every_one_is_shown() {
    for count in [16, 17, 33] {
        let user = User::new();
        let names: Vec<String> = (0..count).map(|i| format!("node-{i:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        user.pair(&names);
        let most = Arc::new(AtomicUsize::new(0));
        let _kleyad = gated(&user, count, Arc::clone(&most));
        let out = user.status(&names).await;
        assert_eq!(out.code, 0, "{out:?}");
        // One more would be here if there were 17 places, because nobody was answered before 16.
        assert_eq!(most.load(Ordering::SeqCst), 16, "{count}");
        let shown: Vec<&str> = out.lines().iter().map(|line| line[1]).collect();
        assert_eq!(shown, names);
    }
}

#[tokio::test]
async fn nodes_that_never_answer_are_named_once_and_hide_nothing() {
    let user = User::new();
    user.pair(&["dev", "half", "silent"]);
    let _kleyad = user.kleyad(|host, frame| match (host, frame) {
        // It answers, and then no more.
        ("half", CoreFrame::ListCapabilities) => has_spaces(&["a", "b", "c"]),
        ("half", CoreFrame::CapabilityControl { instance, .. }) if instance == "a" => {
            space_says(&space_status("a", 5 * HOUR + 50))
        }
        ("half", CoreFrame::CapabilityControl { .. }) | ("silent", _) => Answer::Silence,
        (_, frame) => well(frame),
    });
    let begun = std::time::Instant::now();
    let out = user.status(&["dev", "half", "silent"]).await;
    assert_eq!(out.code, 74, "{out:?}");
    // Both are waited for at the same time. One after the other would take 30 s.
    assert!(
        begun.elapsed() < Duration::from_secs(29),
        "{:?}",
        begun.elapsed()
    );
    assert_eq!(out.stderr, "waiting for half, silent to answer\n");
    let expected = "\
        unknown\thalf\tspace 'b': the Node did not answer within 15 s\n\
        unknown\thalf\tspace 'c': the Node did not answer within 15 s\n\
        unknown\thalf\thow full its disk and memory are, and what runs there: the Node did not \
        answer within 15 s\n\
        unknown\tsilent\tdid not answer within 15 s. It may be starting, stopped or gone. 'kleya \
        terminate silent --provider mock' with the --region and --profile of its launch removes the record if it \
        is gone, and asks before it ends one that is not\n\
        host\tdev\tok\tdisk 22%\tmemory 13%\tload 0.1/8\tidle\n\
        host\thalf\tunknown\t-\t-\t-\t-\n\
        host\tsilent\tunknown\t-\t-\t-\t-\n";
    assert!(out.stdout.starts_with(expected), "{}", out.stdout);
    assert!(out
        .stdout
        .contains("space\thalf\ta\t5h 0m left\tmain clean\n"));
}

#[tokio::test]
async fn an_interrupt_ends_the_wait_and_prints_no_result() {
    let user = User::new();
    user.pair(&["silent"]);
    let (sender, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let _kleyad = user.kleyad(move |_, _| {
        let _ = sender.send(());
        Answer::Silence
    });
    for args in [&[][..], &["silent"], &["--json"]] {
        let child = user.command(args).spawn().unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
        asked.recv().await.unwrap();
        let interrupted = std::time::Instant::now();
        kill_process(pid, Signal::INT).unwrap();
        let out = finish(child).await;
        assert_eq!((out.code, out.stdout.as_str()), (130, ""), "{out:?}");
        // The Node would have 15 s.
        assert!(interrupted.elapsed() < Duration::from_secs(5));
    }
}

#[tokio::test]
async fn a_reader_that_has_left_is_an_error_and_no_crash() {
    let user = User::new();
    user.pair(&["dev"]);
    let _kleyad = user.kleyad(|_, frame| well(frame));
    for args in [&["dev"][..], &["dev", "--json"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let child = user.command(args).stdout(writer).spawn().unwrap();
        let out = finish(child).await;
        assert_eq!(out.code, 74, "{out:?}");
        assert!(out.stderr.contains("cannot write the output"), "{out:?}");
        assert!(!out.stderr.contains("panicked"), "{out:?}");
    }
}

#[tokio::test]
async fn an_interrupt_ends_a_command_whose_output_nobody_reads() {
    use std::io::Write as _;
    let user = User::new();
    user.pair(&["dev"]);
    let _kleyad = user.kleyad(|_, frame| well(frame));
    for args in [&["dev"][..], &["dev", "--json"]] {
        let (reader, mut writer) = std::io::pipe().unwrap();
        rustix::io::ioctl_fionbio(&writer, true).unwrap();
        // Byte by byte at the end, so that not one more fits.
        for size in [4_096, 1] {
            while writer.write(&vec![b' '; size]).is_ok() {}
        }
        rustix::io::ioctl_fionbio(&writer, false).unwrap();
        let child = user.command(args).stdout(writer).spawn().unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
        // Until it has been asked everything and writes.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let interrupted = std::time::Instant::now();
        kill_process(pid, Signal::INT).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output()).await;
        let out = ended.expect("it waits for a reader").unwrap();
        assert_eq!(out.status.code(), Some(130), "{out:?}");
        assert!(interrupted.elapsed() < Duration::from_secs(5));
        drop(reader);
    }
}
