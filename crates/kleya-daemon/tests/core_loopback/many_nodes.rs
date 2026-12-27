//! Requests to several Nodes at once, some of which do not answer.

use super::*;
use kleya_core::limits::CORE_SETUPS_MAX;
use std::{future::Future, pin::pin};

/// A Node whose `kleyad` accepts connections and never says anything.
pub(super) struct SilentNode {
    pub(super) lab: Lab,
    pub(super) endpoint: kleya_net::Endpoint,
    addrs: Vec<String>,
}

impl SilentNode {
    pub(super) async fn beside(lab: &Lab, host_id: &str) -> Result<Self> {
        let lab = lab.beside(host_id)?;
        let (endpoint, addrs) = lab.node_endpoint().await?;
        Ok(Self {
            lab,
            endpoint,
            addrs,
        })
    }

    pub(super) fn at(&self) -> RemoteCoreOptions {
        RemoteCoreOptions {
            direct_addrs: self.addrs.clone(),
            ..RemoteCoreOptions::default()
        }
    }
}

/// The reason for one lock for each Node.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_that_does_not_answer_holds_up_no_other_node() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let silent = SilentNode::beside(&lab, "box-silent").await?;

    let mut unanswered =
        Box::pin(ctrl.ask(None, &silent.lab.binding, CoreFrame::Park, silent.at()));
    let _reached = tokio::select! {
        incoming = silent.endpoint.accept() => incoming.unwrap().await.unwrap(),
        ended = &mut unanswered => unreachable!("ended {ended:?}"),
    };
    // The silent Node has the connection now, and its request waits for a greeting. The order of
    // the two answers counts, not how long they take.
    tokio::select! {
        biased;
        ended = &mut unanswered => unreachable!("the other Node had to wait for {ended:?}"),
        parked = ctrl.park(&node, &lab.binding) => parked.unwrap(),
    }
    drop(unanswered);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// Dials the controller again after each session, as the outbound loop of a Node does, until it is
/// dropped.
struct DialsIn(tokio::task::JoinHandle<()>);

impl Drop for DialsIn {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl DialsIn {
    fn start(node: &Daemon, lab: &Lab, ctrl: &Daemon) -> Self {
        const PAUSE: Duration = Duration::from_millis(100);
        let (router, handler) = (Arc::clone(&node.router), Arc::clone(&node.handler));
        let (peer, addrs) = (lab.ctrl_id.endpoint_id(), ctrl.addrs.clone());
        let state = lab.node_binding_path();
        Self(tokio::spawn(async move {
            loop {
                let addr = build_endpoint_addr(&peer, None, &addrs).unwrap();
                let dialed = dial_alpn(router.endpoint(), addr, &AlpnName::core_v1()).await;
                if let Ok(conn) = dialed {
                    let mut binding = load_host_binding(&state).unwrap().unwrap();
                    let _ = handler
                        .run_node_core_session(&conn, &router, &mut binding, &state, "boot")
                        .await;
                }
                tokio::time::sleep(PAUSE).await;
            }
        }))
    }
}

impl Lab {
    /// Give this Lab's Node a binding that is still to be enrolled, under `host_id`.
    pub(super) fn pending(&self, host_id: &str) -> Result<HostBinding> {
        let binding = HostBinding {
            host_id: host_id.into(),
            nonce: Blake3Digest::from_bytes(&random_32()?),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            state: HostBindingState::Pending,
            ..self.binding.clone()
        };
        save_host_binding(&binding, &self.node_binding_path())?;
        Ok(binding)
    }

    pub(super) fn by_fingerprint(&self) -> RemoteCoreOptions {
        RemoteCoreOptions {
            fingerprint: Some(self.node_id.fingerprint()),
            ..RemoteCoreOptions::default()
        }
    }

    async fn dial_in(&self, from: &kleya_net::Endpoint, ctrl: &Daemon) -> Result<Connection> {
        let addr = build_endpoint_addr(&self.ctrl_id.endpoint_id(), None, &ctrl.addrs)?;
        dial_alpn(from, addr, &AlpnName::core_v1()).await
    }
}

impl Daemon {
    pub(super) async fn park_without_address(
        &self,
        binding: &HostBinding,
    ) -> std::result::Result<RemoteCoreAnswer, revocation::Refusal> {
        let options = RemoteCoreOptions::default();
        self.ask(None, binding, CoreFrame::Park, options).await
    }

    async fn holds(&self, dials: usize) {
        let held = || self.handler.held_dial_count() == dials;
        eventually("the dials are not held", held).await;
    }

    /// Wait until this many requests are under way or wait, and this many have a place.
    pub(super) async fn is_asked(&self, requests: usize, setups: usize) {
        let asked = || {
            let daemon = &self.handler;
            let now = (daemon.request_count(), daemon.session_setup_count());
            now == (requests, setups)
        };
        eventually("the requests do not wait as expected", asked).await;
    }
}

/// Each Node dials once, so a connection that the request to the other Node closed would be
/// missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_connections_serve_only_the_requests_to_their_own_nodes() -> Result<()> {
    for at_once in [false, true] {
        let one = Lab::new()?;
        let two = one.beside("box-2")?;
        let ctrl = one.controller().await?;
        let (first, second) = (one.node("rev-new").await?, two.node("rev-new").await?);
        let peer = one.ctrl_id.iroh_id();
        let (one_state, two_state) = (one.node_binding_path(), two.node_binding_path());
        let requests = async {
            ctrl.holds(2).await;
            if at_once {
                let (a, b) = tokio::join!(
                    ctrl.park_without_address(&two.binding),
                    ctrl.park_without_address(&one.binding)
                );
                assert_eq!(a.unwrap().binding, two.binding);
                assert_eq!(b.unwrap().binding, one.binding);
            } else {
                let answer = ctrl.park_without_address(&two.binding).await;
                assert_eq!(answer.unwrap().binding, two.binding);
                assert_eq!(ctrl.handler.held_dial_count(), 1);
                let answer = ctrl.park_without_address(&one.binding).await;
                assert_eq!(answer.unwrap().binding, one.binding);
            }
            assert_eq!(ctrl.sessions().await, (0, 2, 2));
            ctrl.is_asked(0, 0).await;
        };
        tokio::select! {
            () = requests => {}
            _ = async {
                tokio::join!(
                    first.dial_controller(peer, &ctrl.addrs, &one_state),
                    second.dial_controller(peer, &ctrl.addrs, &two_state)
                )
            } => unreachable!("a Node lost its connection"),
        }
        first.stop().await;
        second.stop().await;
        ctrl.stop().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_leaves_the_connection_of_a_node_that_is_wanted() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..RemoteCoreOptions::default()
    };
    // One request has a session whose answer does not come, and the next one waits behind it.
    let mut served = Box::pin(ctrl.ask(None, &lab.binding, CoreFrame::ListCapabilities, options));
    let (session, mut control) = tokio::select! {
        met = lab.scripted_node(&endpoint) => met?,
        ended = &mut served => unreachable!("ended {ended:?}"),
    };
    assert_eq!(control.receive().await?, CoreFrame::ListCapabilities);
    let wanted = lab.dial_in(&endpoint, &ctrl).await?;
    ctrl.holds(1).await;
    let stranger = lab.beside("stranger")?;
    let (stranger_endpoint, _) = stranger.node_endpoint().await?;
    let passing = stranger.dial_in(&stranger_endpoint, &ctrl).await?;
    ctrl.holds(2).await;

    let fresh = lab.beside("fresh")?;
    let pending = fresh.pending("fresh")?;
    let mut enrolling = Box::pin(ctrl.ask(None, &pending, CoreFrame::Park, fresh.by_fingerprint()));
    // The enrollment gets past the older connection of the wanted Node to that of the stranger.
    tokio::select! {
        refused = stranger.prove(&passing) => assert!(refused.is_err()),
        ended = &mut enrolling => unreachable!("ended {ended:?}"),
        ended = &mut served => unreachable!("ended {ended:?}"),
    }
    assert!(wanted.close_reason().is_none());
    assert_eq!(ctrl.handler.held_dial_count(), 1);

    let mut next = Box::pin(ctrl.park_without_address(&lab.binding));
    tokio::select! {
        () = ctrl.is_asked(3, 1) => {}
        ended = &mut next => unreachable!("ended {ended:?}"),
    }
    // The enrollment leaves the connection to `next` when the request before it ends.
    session.close(0u32.into(), b"gone");
    let answer = async {
        let mut control = lab.prove(&wanted).await?;
        assert_eq!(control.receive().await?, CoreFrame::Park);
        control.send(&CoreFrame::Parked).await
    };
    let (served, next, answered) = tokio::join!(served, next, answer);
    answered?;
    assert_eq!(served.unwrap_err().0, BusErrorCode::Stale);
    assert_eq!(next.unwrap().frame, CoreFrame::Parked);

    let node = fresh.node("rev-new").await?;
    let _dials = DialsIn::start(&node, &fresh, &ctrl);
    let enrolled = enrolling.await.unwrap().binding;
    assert_eq!(enrolled.node_endpoint, Some(fresh.node_id.endpoint_id()));
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_enrollments_at_once_both_succeed() -> Result<()> {
    let one = Lab::new()?;
    let two = one.beside("box-2")?;
    let ctrl = one.controller().await?;
    let (first, second) = (one.node("rev-new").await?, two.node("rev-new").await?);
    for named in [false, true] {
        // An enrollment knows the endpoint of its Node only if the operator has named it.
        let options = |lab: &Lab, node: &Daemon| RemoteCoreOptions {
            target_endpoint: named.then(|| lab.node_id.endpoint_id()),
            direct_addrs: if named { node.addrs.clone() } else { vec![] },
            ..lab.by_fingerprint()
        };
        let handles = [format!("one-{named}"), format!("two-{named}")];
        let bindings = [one.pending(&handles[0])?, two.pending(&handles[1])?];
        let park = |at: usize, options| ctrl.ask(None, &bindings[at], CoreFrame::Park, options);
        let dial_in = async {
            if !named {
                // Neither Node is there yet. The second enrollment waits, and without a place.
                ctrl.is_asked(2, 1).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                ctrl.is_asked(2, 1).await;
            }
            [
                DialsIn::start(&first, &one, &ctrl),
                DialsIn::start(&second, &two, &ctrl),
            ]
        };
        let (a, b, _dials) = tokio::join!(
            park(0, options(&one, &first)),
            park(1, options(&two, &second)),
            dial_in
        );
        for (answer, lab, handle) in [(a, &one, &handles[0]), (b, &two, &handles[1])] {
            let binding = answer.unwrap().binding;
            assert_eq!(binding.state, HostBindingState::Paired);
            assert_eq!(binding.node_endpoint, Some(lab.node_id.endpoint_id()));
            assert_eq!(&binding.host_id, handle);
        }
        ctrl.is_asked(0, 0).await;
    }
    first.stop().await;
    second.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// The answers to a request that waits in vain for its Node, and to one that waits for its turn
/// after it. `kleyad` gives them over two connections, so on a busy machine the second can be read
/// a moment before the first. Without the turn, it would come many seconds before.
async fn in_turn<A>(first: impl Future<Output = A>, second: impl Future<Output = A>) -> (A, A) {
    const SWAPPED_LIMIT: Duration = Duration::from_secs(3);
    let (mut first, mut second) = (pin!(first), pin!(second));
    tokio::select! {
        biased;
        one = &mut first => (one, second.await),
        two = &mut second => match tokio::time::timeout(SWAPPED_LIMIT, first).await {
            Ok(one) => (one, two),
            Err(_) => unreachable!("did not wait for the other handle"),
        },
    }
}

/// A machine that has a new binding greets under its new handle, so a request under the old one
/// fails. The enrollment waits for that request and then has all its time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn machine_is_enrolled_under_another_handle_while_the_old_one_is_asked() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let pending = lab.pending("box-1-again")?;
    let options = RemoteCoreOptions {
        target_endpoint: Some(lab.node_id.endpoint_id()),
        ..lab.by_fingerprint()
    };
    let _dials = DialsIn::start(&node, &lab, &ctrl);
    let mut old = Box::pin(ctrl.park_without_address(&lab.binding));
    tokio::select! {
        () = ctrl.is_asked(1, 1) => {}
        ended = &mut old => unreachable!("ended {ended:?}"),
    }
    let enrolling = ctrl.ask(Some(&node), &pending, CoreFrame::Park, options);
    let (failed, enrolled) = in_turn(old, enrolling).await;
    assert_eq!(failed.unwrap_err().0, BusErrorCode::NoAnswer);
    let enrolled = enrolled.unwrap().binding;
    assert_eq!(enrolled.host_id, "box-1-again");
    assert_eq!(enrolled.state, HostBindingState::Paired);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// Without the turn of the endpoint, the request under the handle that the Node no longer has
/// would close the connections that the other one waits for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_under_two_handles_of_one_machine_take_turns() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let mut stale = lab.binding.clone();
    stale.host_id = "box-1-before".into();
    stale.nonce = Blake3Digest::from_bytes(&[8; 32]);
    let mut old = Box::pin(ctrl.park_without_address(&stale));
    tokio::select! {
        () = ctrl.is_asked(1, 1) => {}
        ended = &mut old => unreachable!("ended {ended:?}"),
    }
    let mut current = Box::pin(ctrl.park_without_address(&lab.binding));
    tokio::select! {
        () = ctrl.is_asked(2, 1) => {}
        ended = &mut current => unreachable!("ended {ended:?}"),
    }
    let _dials = DialsIn::start(&node, &lab, &ctrl);
    let (failed, answer) = in_turn(old, current).await;
    assert_eq!(failed.unwrap_err().0, BusErrorCode::NoAnswer);
    assert_eq!(answer.unwrap().binding, lab.binding);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// The Node proves its pairing after it was revoked, to a request that began before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_revoked_while_requests_wait_for_it_gets_no_session() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let beside = lab.beside("box-2")?;
    let other = beside.node("rev-new").await?;
    // One waits for the Node to dial in, and one for the first.
    let waiting = async {
        tokio::join!(
            ctrl.park_without_address(&lab.binding),
            ctrl.park_without_address(&lab.binding)
        )
    };
    let revoking = async {
        ctrl.is_asked(2, 1).await;
        let revoked = ctrl.revoke_host(&lab.binding).await.unwrap();
        assert_eq!(revoked.closed_sessions, 0);
        ctrl.park(&other, &beside.binding).await.unwrap();
        DialsIn::start(&node, &lab, &ctrl)
    };
    let ((first, second), dials) = tokio::join!(waiting, revoking);
    for refused in [first, second] {
        assert_eq!(refused.unwrap_err().0, BusErrorCode::Unauthorized);
    }
    drop(dials);
    // Only the session with the other Node is there.
    assert_eq!(ctrl.sessions().await, (0, 1, 1));
    ctrl.is_asked(0, 0).await;
    node.stop().await;
    other.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// The first process of the Node has the dial of this host when it ends. The next one dials in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_goes_on_with_a_node_that_restarts() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..RemoteCoreOptions::default()
    };
    let restart = async {
        let _reached = endpoint.accept().await.unwrap().await.unwrap();
        close_endpoint(&endpoint).await;
        let node = lab.node("rev-new").await?;
        let dials = DialsIn::start(&node, &lab, &ctrl);
        Ok::<_, Error>((node, dials))
    };
    let asked = ctrl.ask(None, &lab.binding, CoreFrame::Park, options);
    let (answer, restarted) = tokio::join!(asked, restart);
    let (node, _dials) = restarted?;
    assert_eq!(answer.unwrap().frame, CoreFrame::Parked);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// The address that this host dials belongs to nobody, and meanwhile the Node dials in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_that_dials_in_during_a_dial_is_found_after_it() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let nobody = std::net::UdpSocket::bind("127.0.0.1:0")?;
    let options = RemoteCoreOptions {
        direct_addrs: vec![nobody.local_addr()?.to_string()],
        ..RemoteCoreOptions::default()
    };
    let mut asked = Box::pin(ctrl.ask(None, &lab.binding, CoreFrame::Park, options));
    let mut first = [0u8; 1];
    nobody.set_nonblocking(true)?;
    let nobody = tokio::net::UdpSocket::from_std(nobody)?;
    tokio::select! {
        dialed = nobody.recv(&mut first) => assert_eq!(dialed?, 1),
        ended = &mut asked => unreachable!("ended {ended:?}"),
    }
    let _dials = DialsIn::start(&node, &lab, &ctrl);
    assert_eq!(asked.await.unwrap().frame, CoreFrame::Parked);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// The old handle of a machine is still asked when the machine dials in to be enrolled again. It
/// dials once, so the enrollment must look at that connection when the other request ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_finds_a_connection_that_it_had_to_leave() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..RemoteCoreOptions::default()
    };
    let mut old = Box::pin(ctrl.ask(None, &lab.binding, CoreFrame::ListCapabilities, options));
    let (_session, mut control) = tokio::select! {
        met = lab.scripted_node(&endpoint) => met?,
        ended = &mut old => unreachable!("ended {ended:?}"),
    };
    assert_eq!(control.receive().await?, CoreFrame::ListCapabilities);

    let mut pending = lab.pending("box-1-again")?;
    let binding = pending.clone();
    let enrolling = ctrl.ask(None, &binding, CoreFrame::Park, lab.by_fingerprint());
    let node = async {
        ctrl.is_asked(2, 1).await;
        let conn = lab.dial_in(&endpoint, &ctrl).await?;
        ctrl.holds(1).await;
        // The enrollment has looked by now, and nothing arrives any more.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(ctrl.handler.held_dial_count(), 1);
        let capabilities = vec![];
        control
            .send(&CoreFrame::Capabilities { capabilities })
            .await?;
        let path = lab.node_binding_path();
        let record = lab.records.at(&path);
        let id = &lab.node_id;
        let mut control =
            node_handshake(&conn, id, &mut pending, record, "boot", "rev-new", None).await?;
        assert_eq!(control.receive().await?, CoreFrame::Park);
        control.send(&CoreFrame::Parked).await?;
        Ok::<_, Error>(conn)
    };
    let (old, enrolled, node) = tokio::join!(old, enrolling, node);
    let _conn = node?;
    assert!(old.is_ok());
    assert_eq!(enrolled.unwrap().binding.host_id, "box-1-again");
    close_endpoint(&endpoint).await;
    ctrl.stop().await;
    Ok(())
}

/// Each silent connection takes the whole time of a greeting, and there is always a next one. The
/// enrollment ends all the same, because all others wait for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_ends_although_a_stranger_never_stops_dialing() -> Result<()> {
    const PAUSE: Duration = Duration::from_secs(1);
    // Two rounds of greetings, each with one that begins just before the round is over.
    const ENDS_WITHIN: Duration = Duration::from_secs(55);
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let stranger = lab.beside("stranger")?;
    let (endpoint, _) = stranger.node_endpoint().await?;
    let pending = lab.pending("box-1-again")?;
    let dialing = async {
        let mut silent = Vec::new();
        loop {
            silent.push(stranger.dial_in(&endpoint, &ctrl).await);
            tokio::time::sleep(PAUSE).await;
        }
    };
    let enrolling = async {
        ctrl.holds(1).await;
        ctrl.ask(None, &pending, CoreFrame::Park, lab.by_fingerprint())
            .await
    };
    let ended = tokio::select! {
        ended = tokio::time::timeout(ENDS_WITHIN, enrolling) => ended.expect("must end"),
        () = dialing => unreachable!("dials for ever"),
    };
    assert_eq!(ended.unwrap_err().0, BusErrorCode::NoAnswer);
    ctrl.is_asked(0, 0).await;
    close_endpoint(&endpoint).await;
    ctrl.stop().await;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Gone,
    Live,
    Notice,
    RevokedInLine,
}

type Answers = tokio::task::JoinSet<(
    Asked,
    std::result::Result<RemoteCoreAnswer, revocation::Refusal>,
)>;

/// Take answers until none is left but those of Nodes that are gone. Their order tells who had to
/// wait: beside 32 or more, everybody waits for the first of them to give up.
async fn check_answers(requests: &mut Answers, gone: usize) {
    let full = gone >= CORE_SETUPS_MAX;
    let mut left = requests.len() - gone;
    assert_eq!(left, if full { 3 } else { 2 });
    let mut gone_before = 0;
    while left > 0 {
        let (kind, answer) = requests.join_next().await.unwrap().unwrap();
        match kind {
            Asked::Gone => {
                assert_eq!(answer.unwrap_err().0, BusErrorCode::NoAnswer);
                gone_before += 1;
                continue;
            }
            Asked::Live => assert_eq!(answer.unwrap().frame, CoreFrame::Parked),
            Asked::Notice => assert!(answer.unwrap().binding.revoke_acknowledged),
            Asked::RevokedInLine => {
                assert_eq!(answer.unwrap_err().0, BusErrorCode::Unauthorized);
                left -= 1;
                continue;
            }
        }
        assert_eq!(gone_before > 0, full, "{kind:?} beside {gone}");
        left -= 1;
    }
}

/// `gone` requests to Nodes that do not answer, then a revocation notice, a request to a Node that
/// answers, and one to a Node that is revoked while its request waits.
async fn ask_beside_nodes_that_are_gone(gone: usize) -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = Arc::new(lab.controller().await?);
    let (live, notice) = (lab.beside("live")?, lab.beside("notice")?);
    let nodes = [live.node("rev-new").await?, notice.node("rev-new").await?];
    // A request that reached this one would wait for its greeting and not be refused.
    let in_line = SilentNode::beside(&lab, "in-line").await?;
    let mut requests = tokio::task::JoinSet::new();
    let mut ask = |kind: Asked, binding: HostBinding, addrs: Vec<String>| {
        let ctrl = Arc::clone(&ctrl);
        requests.spawn(async move {
            let frame = match kind {
                Asked::Notice => CoreFrame::Revoke,
                _ => CoreFrame::Park,
            };
            let options = RemoteCoreOptions {
                direct_addrs: addrs,
                ..RemoteCoreOptions::default()
            };
            (kind, ctrl.ask(None, &binding, frame, options).await)
        });
    };
    for n in 0..gone {
        let binding = lab.beside(&format!("gone-{n}"))?.binding;
        ask(Asked::Gone, binding, vec![]);
    }
    ctrl.is_asked(gone, gone.min(CORE_SETUPS_MAX)).await;
    let full = gone >= CORE_SETUPS_MAX;

    let revoked = ctrl.revoke_host(&notice.binding).await.unwrap().binding;
    ask(Asked::Live, live.binding.clone(), nodes[0].addrs.clone());
    ask(Asked::Notice, revoked, nodes[1].addrs.clone());
    if full {
        let binding = &in_line.lab.binding;
        ask(Asked::RevokedInLine, binding.clone(), in_line.addrs.clone());
        ctrl.is_asked(gone + 3, CORE_SETUPS_MAX).await;
        // A request counts a moment before it waits for a place. It is refused in either case.
        tokio::time::sleep(Duration::from_millis(200)).await;
        ctrl.revoke_host(binding).await.unwrap();
    }

    check_answers(&mut requests, gone).await;
    assert_eq!(ctrl.sessions().await, (0, 1, 1));
    requests.shutdown().await;
    for node in nodes {
        node.stop().await;
    }
    Arc::into_inner(ctrl).unwrap().stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thirty_one_nodes_that_are_gone_leave_a_place() -> Result<()> {
    ask_beside_nodes_that_are_gone(CORE_SETUPS_MAX - 1).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thirty_two_nodes_that_are_gone_take_every_place() -> Result<()> {
    ask_beside_nodes_that_are_gone(CORE_SETUPS_MAX).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thirty_third_node_that_is_gone_waits_for_a_place() -> Result<()> {
    ask_beside_nodes_that_are_gone(CORE_SETUPS_MAX + 1).await
}

/// `kleyad` ends while one request waits for a Node and another one behind it. Neither gets an
/// answer, so the end did not wait for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kleyad_ends_while_requests_wait() -> Result<()> {
    let lab = Lab::new()?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let run = lab.tmp.path().join("run");
    let mut kleyad = tokio::process::Command::new(env!("CARGO_BIN_EXE_kleyad"))
        .args(["serve", "--loopback-only", "--state-dir"])
        .arg(lab.tmp.path().join("ctrl"))
        .arg("--run-dir")
        .arg(&run)
        .arg("--bin-dir")
        .arg(lab.bin())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let hello = BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Cli,
        revision: LOCAL_REVISION.to_owned(),
    };
    let request = BusRequest::RemoteCoreRequest {
        binding: Box::new(lab.binding.clone()),
        frame: CoreFrame::Park,
        options: Box::new(RemoteCoreOptions {
            direct_addrs: addrs,
            ..RemoteCoreOptions::default()
        }),
    };
    let socket = run.join(KLEYAD_SOCKET_NAME);
    let connect = || async {
        loop {
            if let Ok(client) = BusClient::connect(&socket, &hello).await {
                return client;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    // Before anything is asked: a client that finds no `kleyad` any more would try for ever.
    let (mut one, mut other) = (connect().await, connect().await);
    let mut both = Box::pin(async { tokio::join!(one.request(&request), other.request(&request)) });
    let _reached = tokio::select! {
        incoming = endpoint.accept() => incoming.unwrap().await.unwrap(),
        ended = &mut both => unreachable!("ended {ended:?}"),
    };
    let pid = kleyad.id().unwrap().to_string();
    let told = std::process::Command::new("kill").arg(&pid).status()?;
    assert!(told.success());
    let (ended, (first, second)) = tokio::join!(kleyad.wait(), both);
    assert!(ended?.success());
    assert!(first.is_err() && second.is_err(), "{first:?} {second:?}");
    close_endpoint(&endpoint).await;
    Ok(())
}
