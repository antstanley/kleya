//! Every order of events around the access record within small bounds.
//!
//! The decisions are those of the real [`AccessState`], [`AccessHeads`], [`LiveMembers`] and
//! [`NextAccess`]. Signatures, object encryption and the store are replaced by tags.

use super::{
    verified::BY_LENGTH, AccessChange, AccessHeads, AccessReading, AccessState, AccessStep,
    LiveMembers, MemberFinding, NextAccess, StoredAccess, VerifiedAccess,
};
use crate::{
    authority::RecordAuthority,
    crypto::{
        access::member_keys_digest, s3_keys, sign_space_grant, HybridSigningKeyPair,
        MlKem768KeyPair, SpaceDomainKeys,
    },
    fakes::first_access,
    model::{
        AccessMember, Blake3Digest, EndpointToken, GrantRole, IrohEndpointId, KeyId, SpaceGrant,
        SpaceName, UndeliveredMember, UndeliveredReason,
    },
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
};

const MASTER: [u8; 32] = [7; 32];
const NOW: u64 = 1_760_000_000;
/// Members 0 and 1 stay, and 2 is the one that commands revoke.
const MEMBERS: usize = 3;
const REVOKED: usize = 2;
const ATTEMPTS: u8 = 2;

/// A generation: 0 is the first, and `n` that of record `n - 1`.
type Generation = u16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Slot {
    Absent,
    Damaged,
    Record(Generation),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Presence {
    /// Which of its two keys pairs the daemon has.
    keys: u8,
    grant: u16,
    generation: Generation,
    damaged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Host {
    copy: Generation,
    generation: Generation,
    keys: u8,
    grant: u16,
    attached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Order {
    revokes: bool,
    allows: bool,
}

/// Where a machine is in its command. Each step is one or more requests that change nothing, and
/// then at most one that does.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Phase {
    Idle,
    Start(Order),
    ReadRecords(Order, Vec<Generation>, Slot),
    Signed(Order, Generation, Slot),
    /// The check before the write has passed. `true` if a member was left out then.
    Checked(Order, Generation, Slot, bool),
    Stored(Generation, bool),
    Lost(Generation),
    /// Exit code of a command whose copy is not saved yet.
    Looked(Generation, u8),
    /// A grant for one member is made, and then its presence is stored.
    Granted(u16),
    Announced(u16),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Machine {
    copy: Generation,
    attempts: u8,
    phase: Phase,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct World {
    slot: Slot,
    held: Vec<Generation>,
    /// Every record that was ever in the slot, which someone may put back.
    published: Vec<Generation>,
    /// A write whose answer the machine no longer waits for.
    late: Option<(Generation, Slot)>,
    presences: [Option<Presence>; MEMBERS],
    hosts: [Host; MEMBERS],
    machines: [Machine; 2],
    commands: u8,
    acts: u8,
    stops: u8,
    losses: u8,
    reattached: usize,
    apart: bool,
}

/// Bounds of one search.
#[derive(Debug, Clone, Copy)]
struct Bounds {
    commands: u8,
    acts: u8,
    stops: u8,
    losses: u8,
    /// Member that may be attached again while commands run.
    reattached: usize,
    /// Commands run one after the other, and nobody else changes presences.
    apart: bool,
}

type RecordKey = (Vec<Generation>, Vec<(usize, u8)>, bool, (usize, u8, u8));

/// One member, with the values that only its keys decide.
struct Member {
    signer: HybridSigningKeyPair,
    token: EndpointToken,
    encaps_keys: [String; 2],
    digests: [Blake3Digest; 2],
}

/// Everything that the tags stand for.
struct Tags {
    keys: SpaceDomainKeys,
    root: HybridSigningKeyPair,
    name: SpaceName,
    members: Vec<Member>,
    records: Vec<VerifiedAccess>,
    made: HashMap<RecordKey, Generation>,
    grants: Vec<SpaceGrant>,
    /// Whether a generation ends a grant, once it was asked.
    ended: RefCell<HashMap<(Generation, u16), bool>>,
}

fn endpoint(member: usize) -> IrohEndpointId {
    IrohEndpointId::from_bytes([u8::try_from(member).unwrap() + 1; 32])
}

impl Tags {
    fn new() -> Self {
        let keys = SpaceDomainKeys::derive_from_master(&MASTER, KeyId::FIRST);
        let encaps_key = || MlKem768KeyPair::generate().unwrap().encapsulation_key_b64();
        let member = |member| {
            let signer = HybridSigningKeyPair::generate().unwrap();
            let encaps_keys = [encaps_key(), encaps_key()];
            let digest = |key: &String| member_keys_digest(signer.public_key(), key).unwrap();
            Member {
                token: keys.endpoint_token(&endpoint(member)),
                digests: encaps_keys.each_ref().map(digest),
                encaps_keys,
                signer,
            }
        };
        let mut tags = Self {
            root: HybridSigningKeyPair::generate().unwrap(),
            name: SpaceName::new("model").unwrap(),
            members: (0..MEMBERS).map(member).collect(),
            records: Vec::new(),
            made: HashMap::new(),
            grants: Vec::new(),
            ended: RefCell::default(),
            keys,
        };
        for member in 0..MEMBERS {
            assert_eq!(usize::from(tags.grant(member, 0)), member);
        }
        tags
    }

    fn id(&self, generation: Generation) -> KeyId {
        self.record(generation)
            .map_or(KeyId::FIRST, VerifiedAccess::key_id)
    }

    fn record(&self, generation: Generation) -> Option<&VerifiedAccess> {
        usize::from(generation)
            .checked_sub(1)
            .map(|index| &self.records[index])
    }

    fn generation(&self, record: &VerifiedAccess) -> Generation {
        let position = self
            .records
            .iter()
            .position(|r| r.key_id() == record.key_id());
        u16::try_from(position.unwrap() + 1).unwrap()
    }

    fn stored(&self, slot: Slot) -> StoredAccess {
        let etag = format!("{slot:?}");
        match slot {
            Slot::Absent => StoredAccess::Absent,
            Slot::Damaged => StoredAccess::Unusable {
                etag,
                reason: "damaged".into(),
            },
            Slot::Record(generation) => StoredAccess::Record {
                etag,
                record: self.record(generation).unwrap().clone(),
            },
        }
    }

    fn state(&self, generation: Generation) -> AccessState {
        AccessState::of_single(self.record(generation).cloned(), &self.keys)
    }

    /// A grant for `member` made by a machine that follows `generation`.
    fn grant(&mut self, member: usize, generation: Generation) -> u16 {
        let state = if generation == 0 {
            first_access(&self.keys)
        } else {
            self.state(generation)
        };
        let public = self.members[member].signer.public_key().clone();
        let known = self
            .grants
            .iter()
            .position(|grant| grant.member == endpoint(member) && grant.key_id == state.key_id());
        let index = known.unwrap_or_else(|| {
            let (role, until) = (GrantRole::Writer, NOW + 1);
            let (root, member) = (&self.root, endpoint(member));
            let grant = sign_space_grant(root, &state, member, public, role, vec![], NOW, until);
            self.grants.push(grant.unwrap());
            self.grants.len() - 1
        });
        u16::try_from(index).unwrap()
    }

    fn ends(&self, generation: Generation, grant: u16) -> bool {
        let ends = || {
            let state = self.state(generation);
            let grant = &self.grants[usize::from(grant)];
            state.revocations().ended_at(grant).is_some()
        };
        let mut ended = self.ended.borrow_mut();
        *ended.entry((generation, grant)).or_insert_with(ends)
    }

    fn has_revocations_of(&self, newer: Generation, older: Generation) -> bool {
        let entries = |generation| {
            let record = self.record(generation);
            record.map_or(&[][..], |r| &r.record().revocations)
        };
        entries(older)
            .iter()
            .all(|entry| entries(newer).contains(entry))
    }

    /// Whether `generation` has a delivery for the `keys` of `member`.
    fn delivers(&self, generation: Generation, member: usize, keys: u8) -> bool {
        let Some(record) = self.record(generation) else {
            return true;
        };
        let of_member = &self.members[member];
        let (digest, token) = (of_member.digests[usize::from(keys)], of_member.token);
        let mut deliveries = record.record().deliveries.iter();
        deliveries.any(|d| d.member == token && d.member_keys_digest == digest)
    }

    /// What the presences say to someone who knows `heads`.
    fn live(&self, world: &World, heads: &AccessHeads, revoked: Option<usize>) -> LiveMembers {
        let mut findings = Vec::new();
        for (member, presence) in world.presences.iter().enumerate() {
            let Some(presence) = presence else { continue };
            let grant = &self.grants[usize::from(presence.grant)];
            let key = s3_keys::peer_presence(&self.keys, &endpoint(member));
            let unusable = |endpoint_id, reason| {
                MemberFinding::Unusable(UndeliveredMember {
                    key: key.clone(),
                    endpoint_id,
                    reason,
                })
            };
            if !presence.damaged && !heads.is_live(grant, NOW) {
                continue;
            }
            if presence.damaged {
                findings.push(unusable(None, UndeliveredReason::Unreadable));
            } else if !heads.includes(&grant.key_id)
                || !heads.includes(&self.id(presence.generation))
            {
                let known = Some(endpoint(member));
                findings.push(unusable(known, UndeliveredReason::UnknownKey));
            } else {
                findings.push(MemberFinding::Presence {
                    key,
                    member: self.member(member, *presence, grant),
                    updated_at: NOW,
                });
            }
        }
        let known = heads.known(None);
        let authority = RecordAuthority {
            space_id: self.root.space_id(),
            space_name: &self.name,
            root_public_key: self.root.public_key(),
            keys: &self.keys,
            store_copies: &[],
            access: &known,
        };
        let revoked = revoked.map(|member| self.members[member].token);
        LiveMembers::collect(&authority, findings, revoked)
    }

    fn member(&self, member: usize, presence: Presence, grant: &SpaceGrant) -> AccessMember {
        let (of_member, keys) = (&self.members[member], usize::from(presence.keys));
        AccessMember {
            endpoint_id: endpoint(member),
            member_keys_digest: Some(of_member.digests[keys]),
            mlkem768_encaps_key_b64: Some(of_member.encaps_keys[keys].clone()),
            role: grant.role,
            workspaces: vec![],
            expires_at: grant.expires_at,
            key_id: self.id(presence.generation),
        }
    }

    fn heads(&self, generations: &[Generation]) -> AccessHeads {
        let records: Vec<VerifiedAccess> = generations
            .iter()
            .filter_map(|g| self.record(*g))
            .cloned()
            .collect();
        let others = records.get(1..).unwrap_or_default();
        AccessHeads::join(None, records.first(), others, &self.keys)
    }

    /// The next record for `heads`, or nothing if a member would be left out and may not be.
    fn next(
        &mut self,
        world: &World,
        heads: &[Generation],
        order: Order,
        by: (usize, u8, u8),
    ) -> Option<Generation> {
        let joined = self.heads(heads);
        let live = self.live(world, &joined, order.revokes.then_some(REVOKED));
        let undelivered = live.undelivered();
        if !undelivered.is_empty() && !order.allows {
            return None;
        }
        let served = |member: usize| {
            let presence = world.presences[member].filter(|p| !p.damaged)?;
            let mut members = live.members();
            let listed = members.any(|found| found.endpoint_id == endpoint(member));
            listed.then_some((member, presence.keys))
        };
        let served: Vec<_> = (0..MEMBERS).filter_map(served).collect();
        // Nobody who knows of a revocation gives new keys to the member that it ended.
        for (member, _) in &served {
            let grant = world.presences[*member].unwrap().grant;
            assert!(!heads.iter().any(|head| self.ends(*head, grant)));
            assert!(!order.revokes || *member != REVOKED);
        }
        let key = (heads.to_vec(), served, order.revokes, by);
        if let Some(made) = self.made.get(&key) {
            return Some(*made);
        }
        let reading = AccessReading {
            records: joined
                .records()
                .iter()
                .map(|r| r.record().clone())
                .collect(),
            etag: None,
            store_time: NOW,
            members: live.members().cloned().collect(),
            members_total: live.total(),
            undelivered_total: undelivered.len(),
            undelivered,
            leases: vec![],
        };
        let revoked = endpoint(REVOKED);
        let change = AccessChange {
            revoked: order.revokes.then_some(&revoked),
            allow_undelivered: order.allows,
        };
        let number = u16::try_from(self.records.len() + 1).unwrap();
        let id = KeyId::from_bytes(u128::from(number).to_le_bytes());
        let space = self.root.space_id();
        let next = NextAccess::with_id(id, space, &MASTER, &joined, &reading, change).unwrap();
        let signature = self.grants[0].signature.clone();
        self.records.push(next.trust(signature));
        self.made.insert(key, number);
        Some(number)
    }
}

impl World {
    fn new(bounds: Bounds) -> Self {
        let number = |member: usize| u16::try_from(member).unwrap();
        let machine = Machine {
            copy: 0,
            attempts: 0,
            phase: Phase::Idle,
        };
        Self {
            slot: Slot::Absent,
            held: Vec::new(),
            published: Vec::new(),
            late: None,
            presences: std::array::from_fn(|member| {
                Some(Presence {
                    keys: 0,
                    grant: number(member),
                    generation: 0,
                    damaged: false,
                })
            }),
            hosts: std::array::from_fn(|member| Host {
                copy: 0,
                generation: 0,
                keys: 0,
                grant: number(member),
                attached: true,
            }),
            machines: [machine.clone(), machine],
            commands: bounds.commands,
            acts: bounds.acts,
            stops: bounds.stops,
            losses: bounds.losses,
            reattached: bounds.reattached,
            apart: bounds.apart,
        }
    }

    fn put(&mut self, record: Generation) {
        self.slot = Slot::Record(record);
        if !self.published.contains(&record) {
            self.published.push(record);
            self.published.sort_unstable();
        }
    }

    fn hold(&mut self, record: Generation) {
        if !self.held.contains(&record) {
            self.held.push(record);
            self.held.sort_unstable();
        }
    }

    /// A host or an attach reads the access record. Returns whether it may write.
    fn follow(&mut self, tags: &Tags, member: usize) -> bool {
        let host = self.hosts[member];
        let copy = tags.record(host.copy);
        let accepted = AccessState::accept(copy, &tags.stored(self.slot), None, &tags.keys);
        match accepted.step {
            AccessStep::Save => {
                let new = tags.generation(accepted.state.record().unwrap());
                assert!(
                    tags.has_revocations_of(new, host.copy),
                    "host {member} forgets a revocation"
                );
                self.hosts[member].copy = new;
            }
            AccessStep::PutBack(_) => self.put(host.copy),
            AccessStep::HoldAside => {
                self.hold(host.copy);
                return false;
            }
            AccessStep::Nothing | AccessStep::WarnUnusable { .. } => {}
        }
        let copy = self.hosts[member].copy;
        if tags.ends(copy, host.grant) {
            self.hosts[member].attached = false;
            return false;
        }
        if host.generation == copy {
            return true;
        }
        if !tags.delivers(copy, member, host.keys) {
            return false;
        }
        self.hosts[member].generation = copy;
        self.announce(member);
        true
    }

    fn announce(&mut self, member: usize) {
        let host = self.hosts[member];
        self.presences[member] = Some(Presence {
            keys: host.keys,
            grant: host.grant,
            generation: host.generation,
            damaged: false,
        });
    }

    /// Step 1 up to the records: what every command with the root key begins with.
    fn read_records(&mut self, tags: &Tags, machine: usize) -> Vec<Generation> {
        let copy = self.machines[machine].copy;
        let stored = tags.stored(self.slot);
        let held: Vec<VerifiedAccess> = self
            .held
            .iter()
            .filter_map(|g| tags.record(*g))
            .cloned()
            .collect();
        let heads = AccessHeads::join(tags.record(copy), stored.record(), &held, &tags.keys);
        if let Some((record, _)) = heads.put_back(&stored) {
            self.put(tags.generation(record));
        }
        let left: Vec<Generation> = heads.records().iter().map(|r| tags.generation(r)).collect();
        if heads.in_conflict() && left.contains(&copy) && self.slot != Slot::Record(copy) {
            self.hold(copy);
        }
        if let [only] = left[..] {
            assert!(
                tags.has_revocations_of(only, copy),
                "machine {machine} forgets a revocation"
            );
            self.machines[machine].copy = only;
        }
        left
    }
}

/// One way in which a world can go on.
#[derive(Debug, Clone, Copy)]
enum Event {
    Poll(usize),
    Order(usize, Order),
    Attach(usize),
    Step(usize),
    LoseAnswer(usize),
    Delay(usize),
    Arrive,
    Vanish,
    Stop(usize),
    Slot(Slot),
    DeleteHeld(Generation),
    DamagePresence(usize),
    DeletePresence(usize),
}

fn events(world: &World) -> Vec<Event> {
    let mut events: Vec<Event> = (0..MEMBERS)
        .filter(|member| world.hosts[*member].attached)
        .map(Event::Poll)
        .collect();
    let are_idle = world.machines.iter().all(|m| m.phase == Phase::Idle);
    let may_start = world.commands > 0 && (are_idle || !world.apart);
    for (index, machine) in world.machines.iter().enumerate() {
        if machine.phase != Phase::Idle {
            events.push(Event::Step(index));
            events.extend((world.stops > 0).then_some(Event::Stop(index)));
            if world.losses > 0 && matches!(machine.phase, Phase::Checked(..)) {
                events.extend([Event::LoseAnswer(index), Event::Delay(index)]);
            }
        } else if may_start {
            for revokes in [true, false] {
                let orders = [true, false].map(|allows| Order { revokes, allows });
                events.extend(orders.map(|order| Event::Order(index, order)));
            }
            if world.hosts[world.reattached].keys == 0 {
                events.push(Event::Attach(index));
            }
        }
    }
    if world.late.is_some() {
        events.extend([Event::Arrive, Event::Vanish]);
    }
    if world.acts > 0 {
        let old = world.published.iter().map(|record| Slot::Record(*record));
        let slots = old.chain([Slot::Absent, Slot::Damaged]);
        events.extend(slots.filter(|slot| *slot != world.slot).map(Event::Slot));
        events.extend(world.held.iter().map(|record| Event::DeleteHeld(*record)));
        if !world.apart {
            events.extend((0..MEMBERS).map(Event::DamagePresence));
            events.extend((0..MEMBERS).map(Event::DeletePresence));
        }
    }
    events
}

fn happen(tags: &mut Tags, before: &World, event: Event) -> World {
    let mut world = before.clone();
    match event {
        Event::Poll(member) => {
            world.follow(tags, member);
        }
        Event::Order(machine, order) => {
            world.commands -= 1;
            world.machines[machine].attempts = ATTEMPTS;
            world.machines[machine].phase = Phase::Start(order);
        }
        Event::Attach(machine) => {
            world.commands -= 1;
            // A command that signs a grant refuses to go on while records are in conflict.
            if world.read_records(tags, machine).len() <= 1 {
                let grant = tags.grant(world.reattached, world.machines[machine].copy);
                world.machines[machine].phase = Phase::Granted(grant);
            }
        }
        Event::Step(machine) => step(tags, &mut world, machine),
        Event::LoseAnswer(machine) | Event::Delay(machine) => {
            world.losses -= 1;
            let Phase::Checked(_, record, etag, _) = world.machines[machine].phase else {
                unreachable!("only a write can lose its answer");
            };
            if matches!(event, Event::Delay(_)) {
                world.late = Some((record, etag));
            } else if world.slot == etag {
                world.put(record);
            }
            world.machines[machine].phase = Phase::Lost(record);
        }
        Event::Arrive => {
            let (record, etag) = world.late.take().unwrap();
            if world.slot == etag {
                world.put(record);
            }
        }
        Event::Vanish => world.late = None,
        Event::Stop(machine) => {
            world.stops -= 1;
            world.machines[machine].phase = Phase::Idle;
        }
        Event::Slot(slot) => {
            world.acts -= 1;
            world.slot = slot;
        }
        Event::DeleteHeld(record) => {
            world.acts -= 1;
            world.held.retain(|held| *held != record);
        }
        Event::DamagePresence(member) => {
            world.acts -= 1;
            if let Some(presence) = &mut world.presences[member] {
                presence.damaged = true;
            }
        }
        Event::DeletePresence(member) => {
            world.acts -= 1;
            world.presences[member] = None;
        }
    }
    for machine in &mut world.machines {
        if machine.phase == Phase::Idle {
            machine.attempts = 0;
        }
    }
    world
}

/// The next step of the command that runs on `machine`.
fn step(tags: &mut Tags, world: &mut World, machine: usize) {
    let phase = std::mem::replace(&mut world.machines[machine].phase, Phase::Idle);
    let next = match phase {
        Phase::Idle => Phase::Idle,
        Phase::Start(order) => {
            let heads = world.read_records(tags, machine);
            Phase::ReadRecords(order, heads, world.slot)
        }
        Phase::ReadRecords(order, _, etag) if world.slot != etag => again(world, machine, order),
        Phase::ReadRecords(order, heads, etag) => {
            let by = (machine, world.commands, world.machines[machine].attempts);
            let made = tags.next(world, &heads, order, by);
            made.map_or(Phase::Idle, |record| Phase::Signed(order, record, etag))
        }
        Phase::Signed(order, record, etag) => check(tags, world, machine, (order, record, etag)),
        Phase::Checked(_, record, etag, missing) if world.slot == etag => {
            world.put(record);
            Phase::Stored(record, missing)
        }
        Phase::Checked(order, ..) => again(world, machine, order),
        Phase::Stored(record, missing) => {
            let live = tags.live(world, &tags.heads(&[record]), None);
            let left = live.without_delivery(tags.record(record).unwrap());
            let unseen = world.slot != Slot::Record(record);
            let exit = u8::from(missing || unseen || !left.is_empty());
            if exit == 0 {
                assert_all_served(tags, world, record);
            }
            Phase::Looked(record, exit)
        }
        Phase::Looked(record, _) => {
            world.machines[machine].copy = record;
            Phase::Idle
        }
        Phase::Lost(_) => {
            world.read_records(tags, machine);
            Phase::Idle
        }
        Phase::Granted(grant) => {
            let host = &mut world.hosts[world.reattached];
            (host.keys, host.grant, host.attached) = (1, grant, false);
            let key_id = tags.grants[usize::from(grant)].key_id;
            let ids = 0..=u16::try_from(tags.records.len()).unwrap();
            host.generation = ids.into_iter().find(|g| tags.id(*g) == key_id).unwrap();
            world.announce(world.reattached);
            Phase::Announced(grant)
        }
        Phase::Announced(grant) => {
            let admitted = world.follow(tags, world.reattached);
            let state = tags.state(world.hosts[world.reattached].copy);
            let grant = &tags.grants[usize::from(grant)];
            world.hosts[world.reattached].attached = admitted && state.admit(grant).is_ok();
            Phase::Idle
        }
    };
    world.machines[machine].phase = next;
}

fn again(world: &mut World, machine: usize, order: Order) -> Phase {
    let attempts = &mut world.machines[machine].attempts;
    *attempts -= 1;
    if *attempts == 0 {
        return Phase::Idle;
    }
    Phase::Start(order)
}

/// Step 3 before the write.
fn check(
    tags: &Tags,
    world: &mut World,
    machine: usize,
    (order, record, etag): (Order, Generation, Slot),
) -> Phase {
    let new = tags.record(record).unwrap();
    let is_known = |held: &Generation| new.includes(&tags.id(*held));
    if world.slot != etag || !world.held.iter().all(is_known) {
        return again(world, machine, order);
    }
    let revoked = order.revokes.then_some(REVOKED);
    let live = tags.live(world, &tags.heads(&[record]), revoked);
    let missing = live.without_delivery(new);
    if missing.iter().any(|m| m.can_get_keys || !order.allows) {
        return again(world, machine, order);
    }
    Phase::Checked(order, record, etag, !missing.is_empty())
}

/// A command that exits with 0 has left no live member behind that the store shows.
fn assert_all_served(tags: &Tags, world: &World, record: Generation) {
    for (member, presence) in world.presences.iter().enumerate() {
        let Some(presence) = presence else { continue };
        let is_served = tags.delivers(record, member, presence.keys);
        assert!(is_served || tags.ends(record, presence.grant), "{world:?}");
    }
}

/// From any state, the documented commands end in one record that everybody has, with every
/// revocation that a machine or a remaining host had seen.
fn assert_can_be_settled(tags: &mut Tags, before: &World) {
    let mut world = before.clone();
    let mut seen: Vec<Generation> = world.machines.iter().map(|m| m.copy).collect();
    let remaining = |world: &World| {
        let hosts = (0..REVOKED).filter(|member| world.hosts[*member].attached);
        hosts.collect::<Vec<_>>()
    };
    seen.extend(
        remaining(&world)
            .iter()
            .map(|member| world.hosts[*member].copy),
    );
    world.late = None;
    for machine in &mut world.machines {
        machine.phase = Phase::Idle;
    }
    let look_around = |tags: &Tags, world: &mut World| {
        for _ in 0..2 {
            for member in remaining(world) {
                world.follow(tags, member);
            }
            for machine in 0..2 {
                world.read_records(tags, machine);
            }
        }
    };
    look_around(tags, &mut world);
    let heads = world.read_records(tags, 0);
    let order = Order {
        revokes: false,
        allows: true,
    };
    let record = tags.next(&world, &heads, order, (0, u8::MAX, 0)).unwrap();
    world.put(record);
    look_around(tags, &mut world);
    assert_eq!(world.slot, Slot::Record(record), "from {before:?}");
    for machine in &world.machines {
        assert_eq!(machine.copy, record, "from {before:?}");
    }
    for member in remaining(&world) {
        assert_eq!(world.hosts[member].copy, record, "from {before:?}");
    }
    for older in seen {
        assert!(tags.has_revocations_of(record, older), "from {before:?}");
    }
}

/// Search every order of events within `bounds`. Returns the number of states.
fn search(bounds: Bounds) -> usize {
    let mut tags = Tags::new();
    let first = World::new(bounds);
    let mut seen = HashSet::from([first.clone()]);
    let mut open = VecDeque::from([first]);
    while let Some(world) = open.pop_front() {
        // The control only has to come to one bad state.
        if !BY_LENGTH.get() {
            assert_can_be_settled(&mut tags, &world);
        }
        for event in events(&world) {
            let next = happen(&mut tags, &world, event);
            if seen.insert(next.clone()) {
                open.push_back(next);
            }
        }
    }
    seen.len()
}

/// One command while someone else changes the store.
const ONE_COMMAND: [Bounds; 2] = [
    Bounds {
        commands: 1,
        acts: 2,
        stops: 0,
        losses: 0,
        reattached: 2,
        apart: false,
    },
    Bounds {
        commands: 1,
        acts: 1,
        stops: 1,
        losses: 1,
        reattached: 1,
        apart: false,
    },
];

const TWO_COMMANDS: Bounds = Bounds {
    commands: 2,
    acts: 0,
    stops: 0,
    losses: 0,
    reattached: 0,
    apart: false,
};

const LARGE: [Bounds; 5] = [
    Bounds {
        commands: 2,
        acts: 0,
        stops: 1,
        losses: 1,
        reattached: 2,
        apart: false,
    },
    Bounds {
        commands: 1,
        acts: 3,
        stops: 1,
        losses: 1,
        reattached: 2,
        apart: false,
    },
    Bounds {
        commands: 2,
        acts: 1,
        stops: 1,
        losses: 1,
        reattached: 1,
        apart: false,
    },
    Bounds {
        commands: 2,
        acts: 2,
        stops: 0,
        losses: 0,
        reattached: 2,
        apart: false,
    },
    Bounds {
        commands: 3,
        acts: 0,
        stops: 0,
        losses: 0,
        reattached: 2,
        apart: false,
    },
];

fn search_all(all: &[Bounds]) {
    for bounds in all {
        let begun = std::time::Instant::now();
        let states = search(*bounds);
        println!("{bounds:?}: {states} states in {:?}", begun.elapsed());
        assert!(states > 1_000);
    }
}

#[test]
fn access_records_in_every_order() {
    search_all(&ONE_COMMAND);
}

#[test]
fn access_records_in_every_order_of_two_commands_of_which_one_stops() {
    search_all(&[Bounds {
        stops: 1,
        ..TWO_COMMANDS
    }]);
}

#[test]
fn access_records_in_every_order_of_two_commands_of_which_one_gets_no_answer() {
    search_all(&[Bounds {
        losses: 1,
        ..TWO_COMMANDS
    }]);
}

/// Only two records and someone who puts the first one back can lead to a conflict.
#[test]
fn access_records_in_every_order_of_two_commands_with_a_change_of_the_record_between() {
    search_all(&[Bounds {
        acts: 1,
        apart: true,
        ..TWO_COMMANDS
    }]);
}

#[test]
#[ignore = "takes many minutes; run it optimised after a change to the access record's rules"]
fn access_records_in_every_order_of_more_events() {
    search_all(&LARGE);
}

#[test]
#[should_panic(expected = "forgets a revocation")]
fn an_order_by_length_is_found_to_be_wrong() {
    BY_LENGTH.set(true);
    search(Bounds {
        commands: 2,
        acts: 1,
        stops: 0,
        losses: 0,
        reattached: 0,
        apart: false,
    });
}
