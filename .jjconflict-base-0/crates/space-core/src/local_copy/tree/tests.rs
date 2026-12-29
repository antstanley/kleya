use super::*;

const STATES: [TreeState; 4] = [
    TreeState::New,
    TreeState::Placed,
    TreeState::Lost,
    TreeState::Ended,
];

fn places(bits: u8) -> TreePlaces {
    TreePlaces {
        in_new: bits & 1 != 0,
        at_path: bits & 2 != 0,
        in_quarantine: bits & 4 != 0,
        in_ended: bits & 8 != 0,
    }
}

#[test]
fn every_state_and_place_has_one_step() {
    const NEW: u8 = 1;
    const PATH: u8 = 2;
    const QUARANTINE: u8 = 4;
    const ENDED: u8 = 8;
    let known = [
        (TreeState::New, 0, TreeStep::WriteAgain),
        (TreeState::New, NEW, TreeStep::WriteAgain),
        (TreeState::New, PATH, TreeStep::NotePlaced),
        (TreeState::Placed, 0, TreeStep::Missing),
        (TreeState::Placed, PATH, TreeStep::Pass),
        (TreeState::Lost, 0, TreeStep::Missing),
        (TreeState::Lost, PATH, TreeStep::MoveToQuarantine),
        (TreeState::Lost, QUARANTINE, TreeStep::PassInQuarantine),
        (TreeState::Ended, 0, TreeStep::Forget),
        (TreeState::Ended, PATH, TreeStep::MoveToEnded),
        (TreeState::Ended, QUARANTINE, TreeStep::MoveToEnded),
        (TreeState::Ended, ENDED, TreeStep::Delete),
    ];
    for state in STATES {
        for bits in 0..16 {
            let step = known.iter().find(|(s, b, _)| (*s, *b) == (state, bits));
            let expected = step.map_or(TreeStep::Blocked, |(_, _, step)| *step);
            let found = TreeStep::after_crash(state, places(bits));
            assert_eq!(found, expected, "{state:?} {bits:04b}");
        }
    }
}

#[test]
fn a_state_follows_only_from_the_one_before_it() {
    let allowed = [
        (None, Some(TreeState::New)),
        (Some(TreeState::New), None),
        (Some(TreeState::New), Some(TreeState::Placed)),
        (Some(TreeState::Placed), Some(TreeState::Lost)),
        (Some(TreeState::Placed), Some(TreeState::Ended)),
        (Some(TreeState::Lost), Some(TreeState::Ended)),
        (Some(TreeState::Ended), None),
    ];
    let all: Vec<_> = STATES.into_iter().map(Some).chain([None]).collect();
    for from in &all {
        for to in &all {
            let expected = allowed.contains(&(*from, *to));
            assert_eq!(
                TreeState::may_become(*from, *to),
                expected,
                "{from:?} {to:?}"
            );
        }
    }
}

#[test]
fn only_a_whole_tree_in_the_right_place_is_read() {
    for state in STATES {
        for (has_copy_id, is_there) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let may = check_tree(state, has_copy_id, is_there).is_ok();
            let is_read = matches!(state, TreeState::Placed | TreeState::Lost);
            assert_eq!(may, is_read && has_copy_id && is_there, "{state:?}");
        }
    }
    let refused = check_tree(TreeState::Placed, true, false).unwrap_err();
    assert!(refused.to_string().contains("nothing was taken over"));
}

#[test]
fn states_have_stable_names() {
    let names = STATES.map(|state| serde_json::to_string(&state).unwrap());
    assert_eq!(
        names,
        [r#""new""#, r#""placed""#, r#""lost""#, r#""ended""#]
    );
}

/// What a tree goes through on a disk that outlives the daemon.
#[derive(Debug, Clone, Default)]
struct Host {
    state: Option<TreeState>,
    places: TreePlaces,
    /// Whether the tree in `.kleya/new/` is complete.
    is_written: bool,
    /// Whether the files have an edit that the store lacks.
    has_edit: bool,
    is_edit_stored: bool,
    steps_left: usize,
}

struct Killed;

impl Host {
    fn step(&mut self) -> std::result::Result<(), Killed> {
        self.steps_left = self.steps_left.checked_sub(1).ok_or(Killed)?;
        Ok(())
    }

    fn note(&mut self, state: Option<TreeState>) -> std::result::Result<(), Killed> {
        self.step()?;
        assert!(TreeState::may_become(self.state, state));
        self.state = state;
        Ok(())
    }

    fn pass(&mut self) -> std::result::Result<(), Killed> {
        self.step()?;
        let is_there = self.places.at_path || self.places.in_quarantine;
        check_tree(self.state.unwrap(), true, is_there).unwrap();
        self.is_edit_stored |= self.has_edit;
        Ok(())
    }

    /// Go on until the tree is at its path, or until nothing is left of it.
    fn go_on(&mut self, until_placed: bool) -> std::result::Result<(), Killed> {
        while let Some(state) = self.state {
            match TreeStep::after_crash(state, self.places) {
                TreeStep::WriteAgain => {
                    self.step()?;
                    (self.places.in_new, self.is_written) = (true, false);
                    self.step()?;
                    self.is_written = true;
                    self.step()?;
                    self.places = places(2);
                }
                TreeStep::NotePlaced => {
                    assert!(self.is_written, "a part of the tree is visible");
                    self.note(Some(TreeState::Placed))?;
                }
                TreeStep::Pass if until_placed => return Ok(()),
                TreeStep::Pass => {
                    self.pass()?;
                    self.note(Some(TreeState::Lost))?;
                }
                TreeStep::MoveToQuarantine => {
                    self.step()?;
                    self.places = places(4);
                }
                TreeStep::PassInQuarantine => {
                    self.pass()?;
                    self.note(Some(TreeState::Ended))?;
                }
                TreeStep::MoveToEnded => {
                    self.step()?;
                    self.places = places(8);
                }
                TreeStep::Delete => {
                    assert!(!self.has_edit || self.is_edit_stored, "an edit is deleted");
                    self.step()?;
                    self.places = places(0);
                }
                TreeStep::Forget => self.note(None)?,
                step @ (TreeStep::Missing | TreeStep::Blocked) => panic!("{step:?}: {self:?}"),
            }
        }
        Ok(())
    }
}

#[test]
fn a_crash_at_any_two_steps_neither_shows_a_part_nor_loses_an_edit() {
    let run = |crashes: [usize; 2]| {
        let mut host = Host {
            state: Some(TreeState::New),
            ..Host::default()
        };
        let mut kills = 0;
        for until_placed in [true, false] {
            for steps in crashes.into_iter().chain([usize::MAX]) {
                host.steps_left = steps;
                if host.go_on(until_placed).is_ok() {
                    break;
                }
                kills += 1;
            }
            assert_eq!(host.places.at_path, until_placed);
            // Only a tree that is whole and at its path gets edits.
            host.has_edit = true;
        }
        assert_eq!((host.state, host.places), (None, places(0)));
        kills
    };
    assert_eq!(run([usize::MAX; 2]), 0);
    let kills: usize = (0..12)
        .flat_map(|a| (0..12).map(move |b| run([a, b])))
        .sum();
    assert!(kills > 100, "{kills}");
}
