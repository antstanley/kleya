//! Both ends over real connections on the loopback interface. The service
//! end is built from the production pieces, announcing whatever revision
//! the test gives it: one build cannot be of two revisions.
use super::*;
use crate::remote::{
    pairing,
    trust::State,
    update::{
        tests::{executable, seated, OLD},
        Seat,
    },
    wire,
};
use crate::update::release::tests::{Server, TARGET};
use iroh::{address_lookup::MemoryLookup, endpoint::presets, EndpointAddr};
use kleya_core::remote::Enrollment;
use std::{fs, future::Future};

const BEFORE: &str = "0ldrev1s10n0";

struct Fixture {
    dir: tempfile::TempDir,
    controller: Endpoint,
    service: Endpoint,
    binding: Binding,
    path: PathBuf,
    seat: Seat,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let controller = Endpoint::builder(presets::Minimal)
            .alpns(wire::accepted())
            .bind()
            .await
            .map_err(channel_error)?;
        let mut address = EndpointAddr::new(controller.id());
        for addr in controller.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let service = Endpoint::builder(presets::Minimal)
            .address_lookup(MemoryLookup::from_endpoint_info([address]))
            .bind()
            .await
            .map_err(channel_error)?;
        let binding = Binding {
            provider: "test".into(),
            account: "owner".into(),
            region: "local".into(),
            instance: "i-01234567".into(),
            nonce: "b".repeat(64),
            controller: controller.id(),
            service: Some(service.id()),
            service_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: State::Paired,
            delivery_key: None,
        };
        let path = dir.path().join("controller");
        binding.save(&path)?;
        let bin = dir.path().join("bin");
        fs::create_dir(&bin)?;
        let seat = seated(&bin)?;
        Ok(Self {
            dir,
            controller,
            service,
            binding,
            path,
            seat,
        })
    }

    /// A file holding the stand-in for an executable of `revision`.
    fn built(&self, revision: &str) -> Result<Origin> {
        let path = self.dir.path().join("pushed");
        fs::write(&path, executable(revision))?;
        Ok(Origin::File(path))
    }

    /// One dial by a service of revision `announced` that takes an update
    /// if asked. Returns whether it was replaced.
    async fn serve_once(&self, announced: &str) -> Result<bool> {
        let conn = wire::dial(&self.service, self.binding.controller).await?;
        let mut ch = Control::open(&conn).await?;
        pairing::greet(&mut ch, &self.binding, &"c".repeat(64), announced).await?;
        revision::receive(&mut ch.rx).await?.ok_or_else(protocol)?;
        let asked = async {
            let first = ch.rx.read_u8().await?;
            update::begins(first, &mut ch.rx).await
        };
        if !asked.await.unwrap_or(false) {
            conn.close(0u32.into(), b"finished");
            return Ok(false);
        }
        let replaced = update::accept(&mut ch, &self.seat, true).await?;
        let _ = ch.tx.finish();
        let _ = timeout(Duration::from_secs(5), conn.closed()).await;
        Ok(replaced)
    }

    /// One dial by a service of this build, through the production handshake.
    async fn come_back(&self) -> Result<()> {
        let conn = wire::dial(&self.service, self.binding.controller).await?;
        let state = self.dir.path().join("service");
        let mut copy = self.binding.clone();
        let mut ch = pairing::service(&conn, self.service.id(), &mut copy, &state, None).await?;
        // The controller closes the session it opened only to see this.
        assert!(matches!(ch.receive().await?, Frame::Close));
        conn.close(0u32.into(), b"finished");
        Ok(())
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }
}

fn text(result: Result<impl Sized>) -> String {
    result.err().map_or_default(|e| e.to_string())
}

#[tokio::test]
async fn a_box_of_another_revision_is_updated_and_seen_to_come_back() -> Result<()> {
    let f = Fixture::new().await?;
    let origin = f.built(revision::LOCAL)?;
    let mut record = f.binding.clone();
    let mut admission = Admission {
        record: &mut record,
        path: &f.path,
        fingerprint: None,
        provider: None,
    };
    let controller = run(&f.controller, &mut admission, &origin, Fixture::soon());
    let service = async {
        assert!(f.serve_once(BEFORE).await?);
        f.come_back().await
    };
    let (status, served) = timeout(Duration::from_secs(30), async {
        tokio::join!(controller, service)
    })
    .await
    .map_err(channel_error)?;
    served?;
    assert_eq!(status?, 0);
    assert_eq!(
        fs::read_to_string(&f.seat.exe)?,
        executable(revision::LOCAL)
    );
    assert_eq!(fs::read_to_string(f.seat.previous())?, OLD);
    assert_eq!(fs::read_to_string(f.seat.pending())?, revision::LOCAL);
    Ok(())
}

#[tokio::test]
async fn a_box_of_this_revision_is_left_alone() -> Result<()> {
    let f = Fixture::new().await?;
    let origin = f.built(revision::LOCAL)?;
    // Nothing is pushed. The dial is handed back for the handshake, which
    // this stand-in for a service does not go on to.
    let pushing = async {
        let pushed = push(&f.controller, &f.binding, &origin, Fixture::soon()).await?;
        Ok::<_, Error>(pushed.sent())
    };
    let (found, served) = tokio::join!(pushing, f.serve_once(revision::LOCAL));
    assert!(found?.is_none());
    assert!(!served.unwrap_or(false));
    assert_eq!(fs::read_to_string(&f.seat.exe)?, OLD);
    assert!(!f.seat.on_probation());
    Ok(())
}

#[tokio::test]
async fn a_box_that_refuses_keeps_its_service_and_says_why() -> Result<()> {
    let f = Fixture::new().await?;
    // The operator pushes a build of some revision other than their own.
    let origin = f.built("an0therbu1ld")?;
    let pushing = push(&f.controller, &f.binding, &origin, Fixture::soon());
    let (found, served) = tokio::join!(pushing, f.serve_once(BEFORE));
    assert!(!served?);
    let why = text(found);
    assert!(why.contains("refused the update"), "{why}");
    assert!(why.contains("built from revision an0therbu1ld"), "{why}");
    assert_eq!(fs::read_to_string(&f.seat.exe)?, OLD);
    assert!(!f.seat.on_probation());
    Ok(())
}

#[tokio::test]
async fn a_service_from_before_updates_is_named_as_such() -> Result<()> {
    let f = Fixture::new().await?;
    let origin = f.built(revision::LOCAL)?;
    // Such a service reads the request as a frame of absurd length and
    // closes the connection.
    let old = async {
        let conn = wire::dial(&f.service, f.binding.controller).await?;
        let mut ch = Control::open(&conn).await?;
        pairing::greet(&mut ch, &f.binding, &"c".repeat(64), BEFORE).await?;
        revision::receive(&mut ch.rx).await?;
        assert!(ch.receive().await.is_err());
        conn.close(0u32.into(), b"finished");
        Ok::<_, Error>(())
    };
    let pushing = push(&f.controller, &f.binding, &origin, Fixture::soon());
    let (found, served) = tokio::join!(pushing, old);
    served?;
    let why = text(found);
    assert!(
        why.contains("did not answer the request to update"),
        "{why}"
    );
    assert!(why.contains(BEFORE), "{why}");
    Ok(())
}

#[tokio::test]
async fn a_box_that_comes_back_on_its_old_service_is_reported() -> Result<()> {
    let f = Fixture::new().await?;
    let mut record = f.binding.clone();
    let mut admission = Admission {
        record: &mut record,
        path: &f.path,
        fingerprint: None,
        provider: None,
    };
    let waiting = returned(&f.controller, &mut admission, Fixture::soon());
    // The pushed service failed to start and the unit restored the last.
    let restored = async {
        let conn = wire::dial(&f.service, f.binding.controller).await?;
        let mut ch = Control::open(&conn).await?;
        pairing::greet(&mut ch, &f.binding, &"c".repeat(64), BEFORE).await?;
        conn.closed().await;
        Ok::<_, Error>(pairing::refused(&conn))
    };
    let (seen, told) = tokio::join!(waiting, restored);
    let why = text(seen);
    assert!(why.contains(&format!("revision {BEFORE}")), "{why}");
    assert!(why.contains("restored the one before it"), "{why}");
    // The restored service learns the controller's revision, for its log.
    assert_eq!(told?.as_deref(), Some(revision::LOCAL));
    Ok(())
}

#[tokio::test]
async fn a_box_that_never_comes_back_is_reported_and_others_are_passed_over() -> Result<()> {
    let f = Fixture::new().await?;
    let mut record = f.binding.clone();
    let mut admission = Admission {
        record: &mut record,
        path: &f.path,
        fingerprint: None,
        provider: None,
    };
    let until = Instant::now() + Duration::from_secs(3);
    let waiting = returned(&f.controller, &mut admission, until);
    // Some other endpoint dials meanwhile. It is not the box.
    let stranger = async {
        let mut address = EndpointAddr::new(f.controller.id());
        for addr in f.controller.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let other = Endpoint::bind(presets::Minimal)
            .await
            .map_err(channel_error)?;
        let conn = wire::dial(&other, address).await?;
        conn.closed().await;
        Ok::<_, Error>(())
    };
    let (seen, passed) = tokio::join!(waiting, stranger);
    passed?;
    let why = text(seen);
    assert!(why.contains("has not come back"), "{why}");
    Ok(())
}

/// The controller hands the whole executable to the transport at once and
/// then waits for the verdict, so that wait is also the time the link takes
/// to carry it. At two megabits a second forty megabytes take close to
/// three minutes: a controller that gives up after two closes the
/// connection on a box that is still receiving, every time.
#[test]
fn the_controller_waits_for_the_verdict_as_long_as_the_box_takes_the_executable() {
    assert!(VERDICT >= update::BODY + Duration::from_mins(1));
}

#[tokio::test]
async fn only_a_real_file_of_a_sane_size_is_pushed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let missing = Origin::File(dir.path().join("missing"));
    assert!(missing.check().await.is_err());
    let empty = dir.path().join("empty");
    fs::write(&empty, b"")?;
    for path in [empty, dir.path().to_owned()] {
        let refused = Origin::File(path).check().await;
        assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    }
    let file = dir.path().join("kleya");
    fs::write(&file, b"an executable")?;
    Origin::File(file.clone()).check().await?;
    let staged = Origin::File(file).stage("any-target-at-all").await?;
    assert_eq!(staged.offer.size, 13);
    assert_eq!(
        staged.offer.blake3,
        *blake3::hash(b"an executable").as_bytes()
    );
    assert_eq!(staged.offer.revision, revision::LOCAL);
    Ok(())
}

#[test]
fn a_build_is_a_release_only_if_the_tag_names_its_commit() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    assert!(released("0123456789ab", "v1.0.0", commit));
    assert!(!released("0123456789ab-dirty", "v1.0.0", commit));
    assert!(!released("ba9876543210", "v1.0.0", commit));
    // Too short to name a commit.
    assert!(!released("0123", "v1.0.0", commit));
    assert!(!released("", "v1.0.0", commit));
    // Built outside a checkout: the version is all it knows.
    assert!(released("v1.0.0", "v1.0.0", commit));
    assert!(!released("v1.0.1", "v1.0.0", commit));
}

#[tokio::test]
async fn a_build_that_was_never_released_is_told_to_push_a_file() -> Result<()> {
    let server = Server::start().await?;
    let commits = format!("/repos/{}/commits/{}", release::REPOSITORY, tag());
    let commit = "0123456789abcdef0123456789abcdef01234567";
    server.put(&commits, crate::update::release::tests::Reply::ok(commit));
    let origin = Origin::Release(server.source()?);
    origin.check_as("0123456789ab").await?;
    origin.check_as(&tag()).await?;
    for other in ["ba9876543210", "0123456789ab-dirty"] {
        let why = text(origin.check_as(other).await);
        assert!(why.contains("which is not release"), "{why}");
        assert!(why.contains("--binary"), "{why}");
        assert!(why.contains("0123456789ab"), "{why}");
    }
    // No such release at all.
    let none = Origin::Release(Server::start().await?.source()?);
    let why = text(none.check_as("0123456789ab").await);
    assert!(why.contains("could not be found"), "{why}");
    Ok(())
}

#[tokio::test]
async fn the_release_of_this_version_is_fetched_for_the_target_of_the_box() -> Result<()> {
    let server = Server::start().await?;
    let script = executable(revision::LOCAL);
    server.publish(&tag(), &script)?;
    let origin = Origin::Release(server.source()?);
    let staged = origin.stage(TARGET).await?;
    assert_eq!(fs::read_to_string(&staged.path)?, script);
    assert_eq!(staged.offer.size, script.len() as u64);
    assert_eq!(
        staged.offer.blake3,
        *blake3::hash(script.as_bytes()).as_bytes()
    );
    // A box of a target the release was not built for, or of none it knows.
    let other = text(origin.stage("x86_64-unknown-linux-gnu").await.map(|_| ()));
    assert!(other.contains("has no artifact"), "{other}");
    let unknown = text(
        origin
            .stage("riscv64gc-unknown-linux-gnu")
            .await
            .map(|_| ()),
    );
    assert!(unknown.contains("no release is published"), "{unknown}");
    // A release without BLAKE3 digests is not pushed either.
    let bare = Server::start().await?;
    let name = release::archive(TARGET);
    let assets: [(&str, &[u8]); 1] = [(&name, b"archive")];
    bare.release(&tag(), &assets);
    let unverified = Origin::Release(bare.source()?).stage(TARGET).await;
    let why = text(unverified.map(|_| ()));
    assert!(why.contains("publishes no BLAKE3"), "{why}");
    Ok(())
}

/// The production loop of a service whose executable was just pushed.
async fn on_probation(
    f: &mut Fixture,
    probation: Duration,
) -> Result<crate::remote::daemon::Ended> {
    use crate::remote::{daemon, storage::MachineStore};
    fs::write(f.seat.pending(), revision::LOCAL)?;
    fs::write(f.seat.previous(), OLD)?;
    f.seat.probation = probation;
    let state = f.dir.path().join("state");
    fs::create_dir(&state)?;
    let store = MachineStore {
        home: &state,
        state: &state,
    };
    let path = state.join("binding.json");
    let mut record = f.binding.clone();
    daemon::serve_from(&f.service, &mut record, &path, &store, Some(&f.seat)).await
}

#[tokio::test]
async fn a_handshake_with_the_controller_ends_the_probation_of_a_pushed_service() -> Result<()> {
    let mut f = Fixture::new().await?;
    let controller = f.controller.clone();
    let mut record = f.binding.clone();
    let path = f.path.clone();
    let pending = f.seat.pending();
    let previous = f.seat.previous();
    let seen = async {
        let mut admission = Admission {
            record: &mut record,
            path: &path,
            fingerprint: None,
            provider: None,
        };
        returned(&controller, &mut admission, Fixture::soon()).await?;
        // The service confirms as the handshake completes at its end.
        for _ in 0..100 {
            if !pending.try_exists()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(failed("the pushed service was never confirmed"))
    };
    // The service would serve on for ever, so the controller's view ends it.
    let confirmed = tokio::select! {
        ended = on_probation(&mut f, Duration::from_secs(60)) => ended.map(|_| ()),
        seen = seen => seen,
    };
    confirmed?;
    assert!(previous.try_exists()?);
    Ok(())
}

#[tokio::test]
async fn a_pushed_service_no_controller_sees_working_exits_for_the_unit_to_restore() -> Result<()> {
    let mut f = Fixture::new().await?;
    // The controller is there and never completes a handshake.
    let ended = timeout(
        Duration::from_secs(60),
        on_probation(&mut f, Duration::from_secs(2)),
    )
    .await
    .map_err(channel_error)?;
    let why = text(ended);
    assert!(why.contains("no controller completed a handshake"), "{why}");
    // The mark is still there, which is what the unit's step acts on.
    assert!(f.seat.on_probation());
    Ok(())
}

/// An operator whose first `remote update` was interrupted after the box
/// took the executable runs the command again. The box announces this
/// revision, so nothing is pushed, but the service is still on probation:
/// told that the box "already runs" it, the operator must not then lose it
/// to the restore two minutes later.
#[tokio::test]
async fn a_box_already_updated_but_unconfirmed_is_confirmed_and_not_just_reported() -> Result<()> {
    let mut f = Fixture::new().await?;
    let controller = f.controller.clone();
    let origin = f.built(revision::LOCAL)?;
    let mut record = f.binding.clone();
    let path = f.path.clone();
    let pending = f.seat.pending();
    let again = async {
        let mut admission = Admission {
            record: &mut record,
            path: &path,
            fingerprint: None,
            provider: None,
        };
        let status = run(&controller, &mut admission, &origin, Fixture::soon()).await?;
        assert_eq!(status, 0);
        for _ in 0..100 {
            if !pending.try_exists()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(failed(
            "the box was reported as updated and left on probation",
        ))
    };
    let confirmed = tokio::select! {
        ended = on_probation(&mut f, Duration::from_secs(60)) => ended.map(|_| ()),
        again = again => again,
    };
    confirmed?;
    assert_eq!(fs::read_to_string(&f.seat.exe)?, OLD);
    Ok(())
}

/// The production loop of a service, until it is replaced or `stop` ends.
async fn production(
    f: &Fixture,
    stop: impl Future<Output = Result<()>>,
) -> Result<Option<crate::remote::daemon::Ended>> {
    use crate::remote::{daemon, storage::MachineStore};
    let state = f.dir.path().join("state");
    fs::create_dir(&state)?;
    let store = MachineStore {
        home: &state,
        state: &state,
    };
    let path = state.join("binding.json");
    let mut record = f.binding.clone();
    tokio::select! {
        ended = daemon::serve_from(&f.service, &mut record, &path, &store, Some(&f.seat)) => {
            ended.map(Some)
        }
        stopped = stop => stopped.map(|()| None),
    }
}

const AFTER: &str = "n3wrev1s10n0";

#[tokio::test]
async fn the_running_service_takes_a_push_and_gives_way() -> Result<()> {
    let f = Fixture::new().await?;
    let origin = f.built(AFTER)?;
    let pushing = async {
        let found = push_as(&f.controller, &f.binding, &origin, Fixture::soon(), AFTER).await?;
        assert_eq!(
            found.sent().map(|found| found.revision).as_deref(),
            Some(revision::LOCAL)
        );
        // The service stops serving on its own, to become the new one.
        std::future::pending::<Result<()>>().await
    };
    let ended = timeout(Duration::from_secs(30), production(&f, pushing))
        .await
        .map_err(channel_error)??;
    assert_eq!(ended, Some(crate::remote::daemon::Ended::Replaced));
    assert_eq!(fs::read_to_string(&f.seat.exe)?, executable(AFTER));
    assert_eq!(fs::read_to_string(f.seat.previous())?, OLD);
    assert_eq!(fs::read_to_string(f.seat.pending())?, AFTER);
    Ok(())
}

#[tokio::test]
async fn the_running_service_says_why_it_refuses_and_serves_on() -> Result<()> {
    let f = Fixture::new().await?;
    // The executable names another revision than the controller asks for.
    let origin = f.built("an0therbu1ld")?;
    let pushing = async {
        let refused = push_as(&f.controller, &f.binding, &origin, Fixture::soon(), AFTER).await;
        let why = text(refused);
        assert!(why.contains("refused the update"), "{why}");
        assert!(why.contains("built from revision an0therbu1ld"), "{why}");
        // It dials again as before, and takes one that is what it says.
        let origin = f.built(AFTER)?;
        push_as(&f.controller, &f.binding, &origin, Fixture::soon(), AFTER).await?;
        std::future::pending::<Result<()>>().await
    };
    let ended = timeout(Duration::from_secs(40), production(&f, pushing))
        .await
        .map_err(channel_error)??;
    assert_eq!(ended, Some(crate::remote::daemon::Ended::Replaced));
    assert_eq!(fs::read_to_string(&f.seat.exe)?, executable(AFTER));
    Ok(())
}
