use super::*;
use crate::{
    identity::Identity,
    setup::{
        plan::{enroll_policy, ownership_tags, trust_policy},
        space::space_policy,
    },
};
use serde_json::json;

fn place() -> Place {
    let identity = Identity {
        account: "111122223333".into(),
        partition: "aws".into(),
        arn: "arn:aws:iam::111122223333:user/operator".into(),
    };
    Place::of(&identity, "eu-west-1", None)
}

fn own_tags() -> Tags {
    let tags = ownership_tags("eu-west-1");
    tags.map(|(key, value)| (key.to_owned(), value)).into()
}

fn access(text: &str) -> SpaceAccess {
    text.parse().unwrap()
}

fn holder(accesses: &[&str]) -> Holder {
    let mut role = Role {
        tags: own_tags(),
        trust: trust_policy(&place()),
        policies: [(ENROLL_POLICY.to_owned(), enroll_policy("arn"))].into(),
    };
    for one in accesses {
        let one = access(one);
        let policy = space_policy(&place(), &one);
        role.policies.insert(space::policy_name(&one), policy);
    }
    Holder {
        role,
        attached: Vec::new(),
        profiles: Vec::new(),
    }
}

fn key(id: &str, state: KeyState) -> Key {
    Key {
        id: id.into(),
        arn: format!("arn:aws:kms:eu-west-1:111122223333:key/{id}"),
        tags: own_tags(),
        state,
        seals: true,
        rotates: None,
    }
}

#[test]
fn the_text_of_a_policy_says_what_it_gives_only_with_its_own_name() {
    let one = access("my-bucket/team/work");
    let policy = space_policy(&place(), &one);
    let name = space::policy_name(&one);
    assert_eq!(access_of(&name, &policy), Some(one));
    let other = space::policy_name(&access("my-bucket/team"));
    assert_eq!(access_of(&other, &policy), None);
    for changed in [
        json!(null),
        json!({}),
        json!({"Statement": {}}),
        json!({"Statement": [{"Resource": "*"}]}),
        json!({"Statement": [{"Resource": "arn:aws:s3:::my-bucket/*"}]}),
    ] {
        assert_eq!(access_of(&name, &changed), None, "{changed}");
    }
}

#[test]
fn access_to_the_bucket_of_the_setup_goes_before_any_other() {
    let name = |text: &str| space::policy_name(&access(text));
    let others: Vec<_> = (0..9).map(|n| format!("my-bucket/{n}")).collect();
    let last = others.iter().map(|other| name(other)).max().unwrap();
    // The names are hashes. This one comes after all others in the order of names.
    let mut own = (0..1_000).map(|n| format!("{}/{n}", place().space_bucket()));
    let own = own.find(|own| name(own) > last).unwrap();
    let mut all: Vec<_> = others.iter().map(String::as_str).collect();
    all.push(&own);
    let found = Found {
        holder: Some(holder(&all)),
        ..Found::default()
    };
    let judged = judge(&place(), &Asked::default(), &found);
    let ids: Vec<_> = judged.iter().map(|(piece, _)| piece.id()).collect();
    assert_eq!(ids[0], name(&own));
    assert_eq!(ids[10..], ["enrollment-policy", "node-role"]);
}

#[test]
fn a_key_goes_only_if_it_is_named_and_can_come_back() {
    use KeyState::{Disabled, Enabled, Other, PendingDeletion};
    let creating = || Other("Creating".into());
    for (state, aliased, kept, asked) in [
        (Enabled, true, "keep", "delete"),
        (Enabled, false, "keep", "delete"),
        (Disabled, true, "keep", "delete"),
        (PendingDeletion, true, "keep", "delete"),
        (PendingDeletion, false, "keep", "keep"),
        (creating(), true, "keep", "conflict"),
    ] {
        let found = Found {
            keys: Keys {
                aliased: aliased.then(|| "k-1".into()),
                all: vec![key("k-1", state.clone())],
                unreadable: 0,
            },
            ..Found::default()
        };
        for (keys, expected) in [(false, kept), (true, asked)] {
            let asked = Asked {
                keys,
                ..Asked::default()
            };
            let judged = judge(&place(), &asked, &found);
            let step = shown(&judged[0], &place());
            assert_eq!(step.action.as_str(), expected, "{state:?} {aliased} {keys}");
            assert_eq!(step.name.contains(KEY_ALIAS), aliased);
            if step.action == SetupAction::Delete {
                assert!(
                    step.detail.contains("Until then, a setup brings"),
                    "{step:?}"
                );
            }
        }
    }
}

#[test]
fn the_key_that_comes_back_is_the_one_that_a_setup_takes() {
    use KeyState::{Disabled, Enabled, Other, PendingDeletion};
    let old = |state| key("old", state);
    let foreign = |id: &str| Key {
        tags: Tags::new(),
        ..key(id, Enabled)
    };
    let creating = || Other("Creating".into());
    for (alias, all, kept, deleted) in [
        // The alias decides while it stays, and age once all of them wait for their end.
        (
            Some("new"),
            vec![old(Enabled), key("new", Enabled)],
            Some("new"),
            Some("old"),
        ),
        (
            None,
            vec![old(PendingDeletion), key("new", Enabled)],
            Some("new"),
            Some("old"),
        ),
        (
            None,
            vec![old(Disabled), key("new", PendingDeletion)],
            Some("old"),
            Some("old"),
        ),
        (
            None,
            vec![old(creating()), key("new", Enabled)],
            Some("new"),
            Some("new"),
        ),
        // A setup does not take the alias from the key of somebody else.
        (
            Some("other"),
            vec![foreign("other"), key("new", Enabled)],
            None,
            None,
        ),
        (None, vec![], None, None),
    ] {
        let keys = Keys {
            aliased: alias.map(Into::into),
            all,
            unreadable: 0,
        };
        for (asked, expected) in [(false, kept), (true, deleted)] {
            let taken = taken(&place(), asked, &keys).map(|key| key.id.as_str());
            assert_eq!(taken, expected, "{asked}: {keys:?}");
        }
    }
}

#[test]
fn a_kept_key_says_its_cost_unless_it_costs_nothing() {
    let detail = |state, tags| {
        let mut one = key("k-1", state);
        one.tags = tags;
        let keys = Keys {
            aliased: Some("k-1".into()),
            all: vec![one.clone()],
            unreadable: 0,
        };
        shown(
            &(
                Piece::Key("k-1".into(), true),
                judge_key(&place(), false, &keys, &one),
            ),
            &place(),
        )
        .detail
    };
    let cost = "about 1 US dollar a month";
    assert!(detail(KeyState::Enabled, own_tags()).contains(cost));
    assert!(detail(KeyState::Disabled, own_tags()).contains(cost));
    assert!(detail(KeyState::Enabled, Tags::new()).contains(cost));
    assert!(detail(KeyState::PendingDeletion, own_tags()).contains("costs nothing"));
}

#[test]
fn the_message_on_nodes_names_as_many_as_it_can() {
    assert_eq!(nodes_left(&place(), &[]), None);
    let one = |n: usize| Running {
        name: if n == 0 {
            String::new()
        } else {
            format!("dev-{n}")
        },
        id: format!("i-{n:017}"),
        state: "running".into(),
        kind: RunningKind::Node,
    };
    for (count, more) in [
        (NODES_NAMED_MAX - 1, None),
        (NODES_NAMED_MAX, None),
        (NODES_NAMED_MAX + 1, Some(" and 1 more")),
    ] {
        let running: Vec<_> = (0..count).map(one).collect();
        let text = nodes_left(&place(), &running).unwrap();
        let shown = running.iter().filter(|r| text.contains(&r.id)).count();
        assert_eq!(shown, count.min(NODES_NAMED_MAX));
        assert!(text.contains("without a name (i-"), "{text}");
        assert_eq!(more.is_some(), text.ends_with(" more"), "{text}");
        assert!(more.is_none_or(|more| text.ends_with(more)), "{text}");
        // What the protocol cuts off are names, and never the command.
        let command = text.find("kleya terminate NAME").unwrap();
        assert!(command < 200, "{text}");
    }
}

#[test]
fn the_message_on_instances_of_others_is_whole() {
    let one = |n: usize, kind| Running {
        name: "n".repeat(255),
        id: format!("i-{n:017}"),
        state: "running".into(),
        kind,
    };
    for (count, more) in [
        (NODES_NAMED_MAX - 1, None),
        (NODES_NAMED_MAX, None),
        (NODES_NAMED_MAX + 1, Some(" and 1 more")),
    ] {
        let mut running: Vec<_> = (0..count).map(|n| one(n, RunningKind::Foreign)).collect();
        let text = nodes_left(&place(), &running).unwrap();
        let shown = running.iter().filter(|r| text.contains(&r.id)).count();
        assert_eq!(shown, count.min(NODES_NAMED_MAX));
        assert_eq!(more.is_some(), text.ends_with(" more"), "{text}");
        assert!(more.is_none_or(|more| text.ends_with(more)), "{text}");
        // The protocol cuts what is longer.
        assert!(text.chars().count() <= 512, "{}: {text}", text.len());

        // Next to a Node one of them stands for all, before the names that can be cut off.
        running.push(one(count, RunningKind::Node));
        let text = nodes_left(&place(), &running).unwrap();
        let rest = format!("i-{:017} (running) and {} more, but", 0, count - 1);
        let end = text.find(&rest).unwrap() + rest.len();
        assert!(
            end <= 512 && text.contains("kleya terminate NAME"),
            "{text}"
        );
    }
}
