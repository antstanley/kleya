//! The plan alone, on a clock the test moves. Dials are numbers. One below
//! `LIVE` never finishes its greeting, as a peer that stalls. One from `LIVE`
//! finishes a tick after it begins and is greeted wrongly, as another box
//! would be. One from `SLOW` takes longer than the grace to do the same.
use super::*;
use iroh::SecretKey;
use std::{collections::HashMap, net::Ipv4Addr};

const LIVE: u32 = 1_000_000;
const SLOW: u32 = 2_000_000;
const TICK: Duration = Duration::from_millis(1);
/// The plan is asked once in this many ticks, as often as a dial can wait
/// unseen. A dial greeted within that was greeted at once.
const STEP: u32 = 16;
const SOON: Duration = Duration::from_millis(15);

impl Dial for u32 {
    fn ignore(self) {}
}

fn net(host: u8) -> Source {
    Source::Net(IpAddr::V4(Ipv4Addr::new(10, 0, 0, host)))
}

/// A relayed identity, one for each index.
fn relay(index: u32) -> Source {
    let mut id = [7; 32];
    id[..4].copy_from_slice(&index.to_be_bytes());
    Source::Relay(id)
}

/// The identity a paired record names. Only this one has to be a real key.
fn service() -> Source {
    Source::Relay(*SecretKey::from_bytes(&[7; 32]).public().as_bytes())
}

/// A direct address never seen before, one for each index.
fn fresh(index: u32) -> Source {
    Source::Net(IpAddr::V4(Ipv4Addr::from(0x0b00_0000 + index)))
}

struct Sim {
    held: Held<u32>,
    places: Places<u32>,
    now: Instant,
    want: Option<EndpointId>,
    /// When each dial's greeting began, and how many began in all.
    began: HashMap<u32, Instant>,
    arrived: HashMap<u32, Instant>,
    live: Vec<(Instant, u32)>,
    ticks: u32,
    /// Greetings that gave way to another dial.
    ended: Vec<u32>,
    /// The wait the plan last answered with, while nothing has changed since.
    promised: Option<Plan>,
    /// Greetings that could begin sooner than the plan had said. The daemon
    /// asks again only then, so it would have begun each of them late.
    unannounced: u32,
}
impl Sim {
    fn new(want: Option<&Source>) -> Self {
        let now = Instant::now();
        Self {
            held: Held::default(),
            places: Places::new(now),
            now,
            want: match want {
                Some(Source::Relay(id)) => EndpointId::from_bytes(id).ok(),
                _ => None,
            },
            began: HashMap::new(),
            arrived: HashMap::new(),
            live: Vec::new(),
            ticks: 0,
            ended: Vec::new(),
            promised: None,
            unannounced: 0,
        }
    }
    fn dial(&mut self, source: Source, dial: u32) {
        self.arrived.insert(dial, self.now);
        self.promised = None;
        self.held.hold(self.now, source, dial);
    }
    /// Move the clock one tick, first starting whatever the plan allows if
    /// this is a tick on which it is asked.
    fn tick(&mut self) {
        self.ticks += 1;
        if self.ticks % STEP == 1 {
            self.start();
        }
        self.now += TICK;
    }
    fn start(&mut self) {
        let now = self.now;
        let done: Vec<u32> = self
            .live
            .iter()
            .filter(|(at, _)| *at <= now)
            .map(|(_, d)| *d)
            .collect();
        self.places.retain(now, |dial| !done.contains(dial));
        self.live.retain(|(at, _)| *at > now);
        if !done.is_empty() {
            self.promised = None;
        }
        loop {
            let (dial, instead, wanted) =
                match self.places.plan(&self.held, self.want.as_ref(), now) {
                    Plan::Start {
                        dial,
                        instead,
                        wanted,
                    } => (dial, instead, wanted),
                    wait @ Plan::Wait(_) => {
                        self.promised = Some(wait);
                        break;
                    }
                };
            // The plan may say to ask up to `RECHECK` later than it need.
            let late = |due: Option<Instant>| due.is_none_or(|due| due > now + RECHECK);
            let unannounced = |wait| matches!(wait, Plan::Wait(due) if late(due));
            if self.promised.take().is_some_and(unannounced) {
                self.unannounced += 1;
            }
            let Some(next) = self.held.take(dial) else {
                break;
            };
            if let Some(at) = instead {
                self.ended.extend(self.places.remove(at, now));
            }
            self.began.insert(next.dial, now);
            if next.dial >= SLOW {
                self.live.push((now + GRACE * 3 / 2, next.dial));
            } else if next.dial >= LIVE {
                self.live.push((now + TICK, next.dial));
            }
            self.places.begin(next.source, wanted, next.dial, now);
        }
    }
    /// How long `dial` waited to be greeted, if it was.
    fn waited(&self, dial: u32) -> Option<Duration> {
        Some(self.began.get(&dial)?.duration_since(self.arrived[&dial]))
    }
}

/// Stalling dials at `rate` a second for `secs`, each from `source(n)`, with
/// one live dial from `target` halfway through. Returns how long that waited.
fn flooded(
    mut sim: Sim,
    rate: u32,
    secs: u32,
    source: impl Fn(u32) -> Source,
    target: &Source,
) -> (Sim, Option<Duration>) {
    let mut sent = 0;
    for tick in 0..secs * 1000 {
        while sent * 1000 < (tick + 1) * rate {
            sim.dial(source(sent), sent);
            sent += 1;
        }
        if tick == secs * 500 {
            sim.dial(target.clone(), LIVE);
        }
        sim.tick();
    }
    let waited = sim.waited(LIVE);
    (sim, waited)
}

#[test]
fn one_source_does_not_delay_another_at_any_rate() {
    for rate in [32, 100, 320, 1000] {
        let (_, waited) = flooded(Sim::new(None), rate, 12, |_| net(1), &net(2));
        assert!(waited.is_some_and(|w| w <= SOON), "{waited:?} at {rate}");
    }
}

#[test]
fn dials_ahead_from_its_own_source_delay_a_dial_by_the_grace_at_most() {
    // Nothing tells these apart, so only the order within a source helps.
    let mut sim = Sim::new(None);
    for dial in 0..320 {
        sim.dial(net(1), dial);
    }
    for tick in 0..3000 {
        if tick == 100 {
            sim.dial(net(1), LIVE);
        }
        sim.tick();
    }
    let waited = sim.waited(LIVE);
    assert!(waited.is_some_and(|w| w <= GRACE), "{waited:?}");
    assert_eq!(sim.unannounced, 0);
}

#[test]
fn sources_that_have_stalled_delay_no_one() {
    // By the time the dial arrives each source has had a greeting run out.
    for sources in [4, 8, 64] {
        let from = |n: u32| relay(n % sources);
        let (_, waited) = flooded(Sim::new(None), 320, 6, from, &net(2));
        assert!(
            waited.is_some_and(|w| w <= SOON),
            "{waited:?} from {sources}"
        );
    }
}

#[test]
fn sources_yet_to_stall_delay_a_dial_by_the_grace_at_most() {
    // More sources than places, so some have not been greeted yet.
    let from = |n: u32| relay(n % 200);
    let (_, waited) = flooded(Sim::new(None), 320, 6, from, &net(2));
    assert!(waited.is_some_and(|w| w <= GRACE), "{waited:?}");
    // Every place is taken a moment before the dial arrives.
    let mut sim = Sim::new(None);
    for dial in 0..64 {
        sim.dial(fresh(dial), dial);
    }
    sim.tick();
    sim.dial(net(2), LIVE);
    for _ in 0..3000 {
        sim.tick();
    }
    let waited = sim.waited(LIVE);
    assert!(
        waited.is_some_and(|w| w <= GRACE && w > GRACE / 2),
        "{waited:?}"
    );
    assert_eq!(sim.unannounced, 0);
}

#[test]
fn a_slow_greeting_outlasts_sources_that_stall() {
    // Under load a live service can take longer than the grace. Sources that
    // have held places far longer must not end its greeting for their own.
    for sources in [4, 100] {
        let from = |n: u32| relay(n % sources);
        let mut sim = Sim::new(None);
        for tick in 0..8000_u32 {
            for dial in tick * 320 / 1000..(tick + 1) * 320 / 1000 {
                sim.dial(from(dial), dial);
            }
            if tick == 5000 {
                sim.dial(net(2), SLOW);
            }
            sim.tick();
        }
        assert!(sim.waited(SLOW).is_some_and(|w| w <= GRACE), "{sources}");
        assert!(!sim.ended.contains(&SLOW), "from {sources}");
    }
}

#[test]
fn new_sources_slower_than_places_turn_over_delay_by_the_grace_at_most() {
    // Every dial is from an address never seen before.
    let (_, waited) = flooded(Sim::new(None), 24, 12, fresh, &net(2));
    assert!(waited.is_some_and(|w| w <= GRACE), "{waited:?}");
}

#[test]
fn the_relay_named_service_is_greeted_at_once_and_other_identities_never() {
    let wanted = service();
    for rate in [320, 1000] {
        // Stalled direct dials fill every place first. The relayed flood is
        // from more identities than can be held at once.
        let mut sim = Sim::new(Some(&wanted));
        for dial in 0..200 {
            sim.dial(net(u8::try_from(dial % 100).unwrap_or(0)), LIVE - 1 - dial);
        }
        let (sim, delay) = flooded(sim, rate, 6, |n| relay(n % 1000), &wanted);
        assert!(delay.is_some_and(|w| w <= SOON), "{delay:?} at {rate}");
        assert!((0..rate * 6).all(|dial| sim.waited(dial).is_none()));
    }
}

#[test]
fn boxes_sharing_an_address_are_all_greeted_through_a_flood() {
    // Held dials are shared out by source, and the fleet is one source. It
    // must fit in `WAITING` over the number of sources that are dialing.
    for (sources, fleet) in [(1, 100), (3, 60), (100, 2)] {
        let mut sim = Sim::new(None);
        for tick in 0..4000_u32 {
            // Stalling dials at 320 a second throughout.
            for dial in tick * 320 / 1000..(tick + 1) * 320 / 1000 {
                sim.dial(relay(dial % sources), dial);
            }
            if tick == 2000 {
                for index in 0..fleet {
                    sim.dial(net(2), LIVE + index);
                }
            }
            sim.tick();
        }
        let waits: Vec<_> = (0..fleet).map(|index| sim.waited(LIVE + index)).collect();
        let limit = Duration::from_millis(250);
        assert!(
            waits.iter().all(|w| w.is_some_and(|w| w <= limit)),
            "{sources}: {waits:?}"
        );
    }
}

#[test]
fn a_source_greeted_often_is_not_held_back_for_it() {
    // A fleet behind one address has had many greetings, all turned away,
    // when a fixed set of other sources begins to stall.
    let mut sim = Sim::new(None);
    for index in 1..=200 {
        sim.dial(net(2), LIVE + index);
        sim.tick();
    }
    for _ in 0..STEP {
        sim.tick();
    }
    assert!((1..=200).all(|index| sim.waited(LIVE + index).is_some_and(|w| w <= SOON)));
    let (_, waited) = flooded(sim, 320, 6, |n| relay(n % 100), &net(2));
    assert!(waited.is_some_and(|w| w <= GRACE), "{waited:?}");
}

#[test]
fn a_source_cannot_push_out_what_another_holds() {
    let mut held = Held::default();
    let now = Instant::now();
    held.hold(now, net(2), LIVE);
    for dial in 0..4 * u32::try_from(WAITING).unwrap_or(0) {
        held.hold(now, net(1), dial);
    }
    assert_eq!(held.dials.len(), WAITING);
    assert!(held.dials.iter().any(|entry| entry.dial == LIVE));
}

#[test]
fn sources_that_stall_are_greeted_no_faster_than_places_turn_over() {
    // Each place is given up once per grace, however the sources compete.
    for sources in [1, 4, 8, 100] {
        let from = |n: u32| relay(n % sources);
        let (sim, _) = flooded(Sim::new(None), 320, 6, from, &net(2));
        let turns = 6 / u32::try_from(GRACE.as_secs()).unwrap_or(1) + 1;
        let most = GREETING * turns as usize + GREETING;
        assert!(
            sim.began.len() <= most,
            "{} from {sources}",
            sim.began.len()
        );
    }
}

#[test]
fn greetings_begin_no_faster_than_the_pace_after_the_burst() {
    // Every dial is live and from a new source, so nothing else limits them.
    let mut sim = Sim::new(None);
    for tick in 0..3000_u32 {
        for dial in tick * 5..(tick + 1) * 5 {
            sim.dial(fresh(dial), LIVE + dial);
        }
        sim.tick();
    }
    let allowed = BURST + 3000 / u32::try_from(PACE.as_millis()).unwrap_or(1) + 1;
    assert!(
        sim.began.len() <= allowed as usize,
        "{} began",
        sim.began.len()
    );
    assert!(sim.began.len() >= BURST as usize);
}

#[test]
fn sources_are_an_address_a_site_or_a_relayed_identity() {
    let ip = |text: &str| -> Source {
        let addr: std::net::SocketAddr = text.parse().unwrap_or_else(|_| ([0; 4], 0).into());
        Source::of(&IncomingAddr::Ip(addr))
    };
    assert_eq!(ip("192.0.2.7:1"), ip("192.0.2.7:65000"));
    assert_ne!(ip("192.0.2.7:1"), ip("192.0.2.8:1"));
    assert_eq!(ip("[::ffff:192.0.2.7]:1"), ip("192.0.2.7:9"));
    assert_eq!(ip("[2001:db8:1:2::3]:1"), ip("[2001:db8:1:ffff::9]:2"));
    assert_ne!(ip("[2001:db8:1::3]:1"), ip("[2001:db8:2::3]:1"));
}

#[test]
fn a_source_turned_away_at_once_does_not_starve_one_that_stalled() {
    // These dial faster than the pace and each greeting ends at once, as one
    // for another protocol would. They never stall and hold places for no
    // time, while the service has had one slow greeting already.
    for sources in [1, 8] {
        let mut sim = Sim::new(None);
        sim.dial(net(2), SLOW);
        for tick in 0..12_000_u32 {
            for dial in tick * 320 / 1000..(tick + 1) * 320 / 1000 {
                let host = u8::try_from(dial % sources).unwrap_or(0);
                sim.dial(net(3 + host), LIVE + 1 + dial);
            }
            if tick == 6000 {
                sim.dial(net(2), LIVE);
            }
            sim.tick();
        }
        let waited = sim.waited(LIVE);
        let turns = PACE * (sources + 1) + SOON;
        assert!(
            waited.is_some_and(|w| w <= turns),
            "{waited:?} from {sources}"
        );
    }
}

#[test]
fn the_plan_says_when_a_source_that_must_wait_can_take_a_place() {
    // The first source has held places far longer than any other, so its
    // dial waits until the others have held places as long.
    let mut sim = Sim::new(None);
    for dial in 0..30 {
        sim.dial(net(1), SLOW + dial);
    }
    for tick in 0..5200_u32 {
        if tick == 3100 {
            for dial in 0..64 {
                sim.dial(net(3 + u8::try_from(dial % 4).unwrap_or(0)), dial);
            }
        }
        sim.tick();
    }
    sim.dial(net(1), 100);
    for _ in 0..5000 {
        sim.tick();
    }
    assert!(sim.waited(100).is_some_and(|w| w > GRACE));
    assert_eq!(sim.unannounced, 0);
}
