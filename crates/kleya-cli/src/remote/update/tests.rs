use super::*;
use std::os::unix::fs::PermissionsExt as _;
use tokio::io::{duplex, split, DuplexStream, ReadHalf, WriteHalf};

type Half = Control<WriteHalf<DuplexStream>, ReadHalf<DuplexStream>>;

pub(crate) const OLD: &str = "#!/bin/sh\necho the service before the update\n";

/// A stand-in for an executable of `revision`: whatever it is asked, it
/// names that revision.
pub(crate) fn executable(revision: &str) -> String {
    format!("#!/bin/sh\necho {revision}\n")
}

/// A service's executable in a directory of its own.
pub(crate) fn seated(dir: &Path) -> Result<Seat> {
    let exe = dir.join("kleya");
    fs::write(&exe, OLD)?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
    Ok(Seat::at(exe, PROBATION))
}

fn ends() -> (Half, Half) {
    let (a, b) = duplex(1024 * 1024);
    let (rx, tx) = split(a);
    let controller = Control { tx, rx };
    let (rx, tx) = split(b);
    (controller, Control { tx, rx })
}

fn offer(bytes: &[u8], revision: &str) -> Offer {
    Offer {
        size: bytes.len() as u64,
        blake3: *blake3::hash(bytes).as_bytes(),
        revision: revision.to_owned(),
    }
}

fn beside_exe(seat: &Seat) -> Result<Vec<String>> {
    let dir = seat.exe.parent().ok_or_else(protocol)?;
    let mut names: Vec<_> = fs::read_dir(dir)?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    Ok(names)
}

/// Push `sent` under `offer` to a service at `seat`. Returns what the
/// service decided and what it told the controller last.
async fn pushed(
    seat: &Seat,
    offer: &Offer,
    bytes: &[u8],
) -> Result<(bool, std::result::Result<String, String>)> {
    let (mut controller, mut service) = ends();
    let push = async {
        let target = answered(&mut controller.rx).await?;
        assert_eq!(target.as_deref(), Ok(crate::update::TARGET));
        offer.send(&mut controller.tx).await?;
        controller.tx.write_all(bytes).await?;
        answered(&mut controller.rx).await
    };
    let (replaced, verdict) = tokio::join!(accept(&mut service, seat, true), push);
    Ok((replaced?, verdict?))
}

#[tokio::test]
async fn the_exchange_keeps_its_encoding() -> Result<()> {
    assert_eq!(MAGIC, [0xFF, 0x4B, 0x55, 0x01]);
    // No frame begins with the request's first byte.
    const { assert!(kleya_core::remote::FRAME_MAX < 1 << 24) };
    let mut wire = Vec::new();
    answer(&mut wire, Ok("aarch64-unknown-linux-gnu")).await?;
    assert_eq!(wire, b"\x00\x19aarch64-unknown-linux-gnu");
    assert_eq!(
        answered(&mut &wire[..]).await?,
        Ok("aarch64-unknown-linux-gnu".to_owned())
    );
    let mut wire = Vec::new();
    answer(&mut wire, Err("no, not\nthis")).await?;
    assert_eq!(wire, b"\x01\x0cno, not this");
    assert_eq!(answered(&mut &wire[..]).await?, Err("no, not this".into()));
    let sent = Offer {
        size: 0x0102_0304_0506_0708,
        blake3: [0xAB; 32],
        revision: "0123abcd4567".into(),
    };
    let mut wire = Vec::new();
    sent.send(&mut wire).await?;
    let mut expected = vec![1, 2, 3, 4, 5, 6, 7, 8];
    expected.extend([0xAB; 32]);
    expected.extend(b"\x0c0123abcd4567");
    assert_eq!(wire, expected);
    assert_eq!(Offer::receive(&mut &wire[..]).await?, sent);
    Ok(())
}

#[tokio::test]
async fn a_request_is_told_from_a_frame_and_must_be_whole() -> Result<()> {
    assert!(begins(MAGIC[0], &mut &MAGIC[1..]).await?);
    // The high byte of a frame's length. Nothing more is read.
    let mut rest = &b"\0\0\x02{}"[..];
    assert!(!begins(0, &mut rest).await?);
    assert_eq!(rest.len(), 5);
    assert!(begins(MAGIC[0], &mut &b"KU\x02"[..]).await.is_err());
    assert!(begins(MAGIC[0], &mut &b"KU"[..]).await.is_err());
    // An answer that is cut short, or of a status nobody sends.
    assert!(answered(&mut &b"\x00\x05abc"[..]).await.is_err());
    assert!(answered(&mut &b"\x02\x01a"[..]).await.is_err());
    assert!(answered(&mut &b""[..]).await.is_err());
    assert!(Offer::receive(&mut &[0u8; 40][..]).await.is_err());
    // A long reason is cut to what one byte of length can carry.
    let mut wire = Vec::new();
    answer(&mut wire, Err(&"x".repeat(400))).await?;
    assert_eq!(wire.len(), 2 + 255);
    Ok(())
}

#[tokio::test]
async fn a_proven_executable_takes_the_place_and_the_last_one_is_kept() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    fs::set_permissions(&seat.exe, fs::Permissions::from_mode(0o750))?;
    let new = executable("newrevision1");
    let (replaced, verdict) = pushed(
        &seat,
        &offer(new.as_bytes(), "newrevision1"),
        new.as_bytes(),
    )
    .await?;
    assert!(replaced);
    assert_eq!(verdict, Ok("restarting".into()));
    assert_eq!(fs::read_to_string(&seat.exe)?, new);
    assert_eq!(
        fs::metadata(&seat.exe)?.permissions().mode() & 0o7777,
        0o750
    );
    assert_eq!(fs::read_to_string(seat.previous())?, OLD);
    assert_eq!(fs::read_to_string(seat.pending())?, "newrevision1");
    assert_eq!(
        beside_exe(&seat)?,
        ["kleya", "kleya.pending", "kleya.previous"]
    );
    // A handshake with a controller ends the probation. The last one stays.
    assert!(seat.on_probation());
    seat.confirm()?;
    seat.confirm()?;
    assert!(!seat.on_probation());
    assert_eq!(fs::read_to_string(&seat.exe)?, new);
    assert_eq!(fs::read_to_string(seat.previous())?, OLD);
    Ok(())
}

#[tokio::test]
async fn an_unconfirmed_executable_gives_way_to_the_one_before_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    let first = executable("first1234567");
    let (replaced, _) = pushed(
        &seat,
        &offer(first.as_bytes(), "first1234567"),
        first.as_bytes(),
    )
    .await?;
    assert!(replaced);
    // A second push while the first is on probation: what is kept to fall
    // back on is still the service that was last seen working.
    let second = executable("second123456");
    let (replaced, _) = pushed(
        &seat,
        &offer(second.as_bytes(), "second123456"),
        second.as_bytes(),
    )
    .await?;
    assert!(replaced);
    assert_eq!(fs::read_to_string(&seat.exe)?, second);
    assert_eq!(fs::read_to_string(seat.previous())?, OLD);
    seat.restore()?;
    assert_eq!(fs::read_to_string(&seat.exe)?, OLD);
    assert_eq!(beside_exe(&seat)?, ["kleya"]);
    // Confirmed, the next push keeps the confirmed one.
    let (replaced, _) = pushed(
        &seat,
        &offer(first.as_bytes(), "first1234567"),
        first.as_bytes(),
    )
    .await?;
    assert!(replaced);
    seat.confirm()?;
    let (replaced, _) = pushed(
        &seat,
        &offer(second.as_bytes(), "second123456"),
        second.as_bytes(),
    )
    .await?;
    assert!(replaced);
    assert_eq!(fs::read_to_string(seat.previous())?, first);
    Ok(())
}

/// The unit's own step, as `install_service.sh` writes it, with its path
/// pointed at the test's directory.
fn restore_step(seat: &Seat) -> Result<std::process::ExitStatus> {
    let install = kleya_bootstrap_assets::SERVICE_INSTALL;
    let (_, rest) = install.split_once("<<'RESTORE'\n").ok_or_else(protocol)?;
    let (script, _) = rest.split_once("\nRESTORE\n").ok_or_else(protocol)?;
    let exe = seat.exe.to_str().ok_or_else(protocol)?;
    assert!(script.contains("bin=/opt/kleya/bin/kleya\n"));
    let script = script.replace("bin=/opt/kleya/bin/kleya\n", &format!("bin='{exe}'\n"));
    Ok(std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .status()?)
}

#[tokio::test]
async fn the_unit_restores_the_last_service_only_for_one_on_probation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    // Nothing pushed: nothing to do.
    assert!(restore_step(&seat)?.success());
    assert_eq!(beside_exe(&seat)?, ["kleya"]);
    let new = executable("newrevision1");
    let push = offer(new.as_bytes(), "newrevision1");
    assert!(pushed(&seat, &push, new.as_bytes()).await?.1.is_ok());
    // The pushed service exited before any controller saw it working.
    assert!(restore_step(&seat)?.success());
    assert_eq!(fs::read_to_string(&seat.exe)?, OLD);
    assert_eq!(beside_exe(&seat)?, ["kleya"]);
    // Confirmed, a later restart of the unit leaves it in place.
    assert!(pushed(&seat, &push, new.as_bytes()).await?.1.is_ok());
    seat.confirm()?;
    assert!(restore_step(&seat)?.success());
    assert_eq!(fs::read_to_string(&seat.exe)?, new);
    assert_eq!(fs::read_to_string(seat.previous())?, OLD);
    // A mark without anything to fall back on is cleared and no more.
    fs::remove_file(seat.previous())?;
    fs::write(seat.pending(), "x")?;
    assert!(restore_step(&seat)?.success());
    assert_eq!(fs::read_to_string(&seat.exe)?, new);
    assert_eq!(beside_exe(&seat)?, ["kleya"]);
    Ok(())
}

/// The unit's step after every stop, as `install_service.sh` writes it,
/// with its path pointed at the test's directory.
fn stopped_step(seat: &Seat) -> Result<std::process::ExitStatus> {
    let install = kleya_bootstrap_assets::SERVICE_INSTALL;
    let (_, rest) = install
        .split_once("<<'UNCONFIRMED'\n")
        .ok_or_else(protocol)?;
    let (script, _) = rest.split_once("\nUNCONFIRMED\n").ok_or_else(protocol)?;
    let pending = seat.pending();
    let pending = pending.to_str().ok_or_else(protocol)?;
    assert!(script.contains("/opt/kleya/bin/kleya.pending"));
    let script = script.replace("/opt/kleya/bin/kleya.pending", &format!("'{pending}'"));
    Ok(std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .stdout(std::process::Stdio::null())
        .status()?)
}

/// A unit restarts only after a failure. A pushed service that exits
/// cleanly before it is confirmed must count as one, or the box is left
/// without a service. Any other stop must not, or a service that was
/// revoked, or stopped by hand, would be started again.
#[tokio::test]
async fn a_stop_counts_as_a_failure_only_while_the_service_is_unconfirmed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    assert!(stopped_step(&seat)?.success());
    let new = executable("newrevision1");
    let push = offer(new.as_bytes(), "newrevision1");
    assert!(pushed(&seat, &push, new.as_bytes()).await?.0);
    assert_eq!(stopped_step(&seat)?.code(), Some(1));
    // The start that follows restores the last service and clears the
    // mark, so the stop after that is an ordinary one: no loop.
    assert!(restore_step(&seat)?.success());
    assert_eq!(fs::read_to_string(&seat.exe)?, OLD);
    assert!(stopped_step(&seat)?.success());
    // A confirmed service stops as any service does.
    assert!(pushed(&seat, &push, new.as_bytes()).await?.0);
    seat.confirm()?;
    assert!(stopped_step(&seat)?.success());
    Ok(())
}

#[tokio::test]
async fn what_is_not_the_announced_executable_changes_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    let new = executable("newrevision1");
    let good = offer(new.as_bytes(), "newrevision1");
    // One byte changed on the way.
    let mut damaged = new.clone().into_bytes();
    damaged[12] ^= 1;
    let (replaced, verdict) = pushed(&seat, &good, &damaged).await?;
    assert!(!replaced);
    assert!(verdict.is_err_and(|why| why.contains("BLAKE3")));
    // It runs, as some other revision than the one announced.
    let other = offer(new.as_bytes(), "otherrevisio");
    let (replaced, verdict) = pushed(&seat, &other, new.as_bytes()).await?;
    assert!(!replaced);
    let why = verdict.err().unwrap_or_default();
    assert!(why.contains("built from revision newrevision1"), "{why}");
    // It does not run here: another architecture's, or no executable.
    for junk in [
        &b"\x7fELF\x02\x01\x01\0not for this machine"[..],
        b"#!/bin/sh\nexit 1\n",
    ] {
        let (replaced, verdict) = pushed(&seat, &offer(junk, "newrevision1"), junk).await?;
        assert!(!replaced);
        let why = verdict.err().unwrap_or_default();
        assert!(why.contains("does not run as kleya on this box"), "{why}");
    }
    // A size nobody would send is refused before a byte of it is read.
    for size in [0, BINARY_MAX + 1] {
        let mut absurd = offer(new.as_bytes(), "newrevision1");
        absurd.size = size;
        let (replaced, verdict) = pushed(&seat, &absurd, b"").await?;
        assert!(!replaced);
        assert!(verdict.is_err_and(|why| why.contains("is refused")));
    }
    assert_eq!(fs::read_to_string(&seat.exe)?, OLD);
    assert_eq!(beside_exe(&seat)?, ["kleya"]);
    Ok(())
}

/// The executable is what was announced and runs, and then the swap itself
/// fails. The service that runs stays, and it is not left on probation.
#[tokio::test]
async fn an_executable_that_cannot_be_put_in_place_changes_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    // What was kept from an earlier update cannot be removed.
    fs::create_dir(seat.previous())?;
    fs::write(seat.previous().join("held"), b"")?;
    let new = executable("newrevision1");
    let push = offer(new.as_bytes(), "newrevision1");
    let (replaced, verdict) = pushed(&seat, &push, new.as_bytes()).await?;
    assert!(!replaced);
    let why = verdict.err().unwrap_or_default();
    assert!(
        why.contains("could not put the executable in place"),
        "{why}"
    );
    assert_eq!(fs::read_to_string(&seat.exe)?, OLD);
    assert!(!seat.on_probation());
    assert_eq!(beside_exe(&seat)?, ["kleya", "kleya.previous"]);
    Ok(())
}

#[tokio::test]
async fn a_push_that_is_cut_short_changes_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    let new = executable("newrevision1");
    let (mut controller, mut service) = ends();
    let push = async {
        assert!(answered(&mut controller.rx).await?.is_ok());
        offer(new.as_bytes(), "newrevision1")
            .send(&mut controller.tx)
            .await?;
        controller.tx.write_all(&new.as_bytes()[..10]).await?;
        // The controller goes away with the rest unsent.
        drop(controller);
        Ok::<_, kleya_core::Error>(())
    };
    let (replaced, wrote) = tokio::join!(accept(&mut service, &seat, true), push);
    wrote?;
    assert!(replaced.is_err());
    assert_eq!(fs::read_to_string(&seat.exe)?, OLD);
    assert_eq!(beside_exe(&seat)?, ["kleya"]);
    Ok(())
}

#[tokio::test]
async fn a_service_that_is_not_paired_or_cannot_write_refuses_at_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    let (mut controller, mut service) = ends();
    assert!(!accept(&mut service, &seat, false).await?);
    let why = answered(&mut controller.rx)
        .await?
        .err()
        .unwrap_or_default();
    assert!(why.contains("only a paired box"), "{why}");
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    // As on a box whose executable sits in a directory root owns.
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))?;
    let (mut controller, mut service) = ends();
    let refused = accept(&mut service, &seat, true).await;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    assert!(!refused?);
    let why = answered(&mut controller.rx)
        .await?
        .err()
        .unwrap_or_default();
    assert!(why.contains("cannot write beside its executable"), "{why}");
    assert_eq!(beside_exe(&seat)?, ["kleya"]);
    Ok(())
}

/// A service that was itself pushed and then confirmed takes the next push
/// a little before its own probation would have ended. The mark it writes
/// for the new executable must not be read by its own watch as "I was never
/// confirmed": that exit would have the unit undo the push it just took.
#[tokio::test]
async fn the_watch_of_a_confirmed_service_leaves_the_next_push_alone() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    let first = executable("first1234567");
    let push = offer(first.as_bytes(), "first1234567");
    assert!(pushed(&seat, &push, first.as_bytes()).await?.0);
    // What the watch thread asks once the probation has passed.
    let overdue = seat.overdue();
    assert!(overdue());
    seat.confirm()?;
    assert!(!overdue());
    let second = executable("second123456");
    let push = offer(second.as_bytes(), "second123456");
    assert!(pushed(&seat, &push, second.as_bytes()).await?.0);
    assert!(seat.on_probation());
    assert!(!overdue());
    Ok(())
}

#[test]
fn what_a_killed_service_left_half_received_is_removed_at_the_next_start() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seat = seated(dir.path())?;
    // Killed while the executable arrived: nothing ran the file's cleanup.
    let (_, left) = install::stage(&seat.exe)?.keep().map_err(|e| e.error)?;
    fs::write(&left, vec![0; 4096])?;
    fs::write(seat.previous(), OLD)?;
    fs::write(seat.pending(), "x")?;
    fs::create_dir(dir.path().join(".kleya-update-a-directory"))?;
    seat.sweep();
    assert_eq!(
        beside_exe(&seat)?,
        [
            ".kleya-update-a-directory",
            "kleya",
            "kleya.pending",
            "kleya.previous"
        ]
    );
    Ok(())
}

#[test]
fn this_executable_has_a_seat() -> Result<()> {
    let seat = Seat::current()?;
    assert!(seat.exe.is_absolute());
    assert_eq!(seat.previous(), beside(&seat.exe, ".previous"));
    assert!(seat.pending().to_string_lossy().ends_with(".pending"));
    Ok(())
}
