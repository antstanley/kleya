//! What a report says: one item for each skill, server and file with a problem.

use node_core::library::{
    limits::LIBRARY_REPORT_ITEMS_MAX, LibraryCause, LibraryItem, LibraryItemState as State,
};
use std::collections::{BTreeMap, BTreeSet};

/// The states of everything that belongs to each item.
#[derive(Debug, Default)]
pub struct Items(BTreeMap<String, Parts>);

#[derive(Debug, Default)]
struct Parts {
    cause: Option<LibraryCause>,
    states: BTreeSet<Part>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Same,
    Create,
    Update,
    Remove,
    Modified,
    Missing,
    Conflict,
}

/// What a file or an entry needs, or what is wrong with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finding {
    /// It is as it should be.
    Same,
    /// It is not there and not wanted.
    Gone,
    Create,
    Update,
    Remove,
    /// Somebody has changed what Kleya wrote.
    Modified,
    /// Somebody has removed what Kleya wrote and still wants.
    Missing,
    Conflict(LibraryCause),
}

impl Items {
    pub fn add(&mut self, item: String, finding: Finding) {
        let part = match finding {
            Finding::Gone => return,
            Finding::Same => Part::Same,
            Finding::Create => Part::Create,
            Finding::Update => Part::Update,
            Finding::Remove => Part::Remove,
            Finding::Modified => Part::Modified,
            Finding::Missing => Part::Missing,
            Finding::Conflict(_) => Part::Conflict,
        };
        let parts = self.0.entry(item).or_default();
        parts.states.insert(part);
        if let Finding::Conflict(cause) = finding {
            // It says more than the others: without the file, the repository would still have it.
            if parts.cause.is_none() || cause == LibraryCause::Tracked {
                parts.cause = Some(cause);
            }
        }
    }

    /// Take over the items of another list.
    pub fn extend(&mut self, other: Self) {
        for (item, parts) in other.0 {
            let own = self.0.entry(item).or_default();
            own.states.extend(parts.states);
            own.cause = own.cause.or(parts.cause);
        }
    }

    /// Whether an item keeps a change from being made.
    pub fn is_refused(&self) -> bool {
        self.list(true).1 > 0
    }

    /// Whether nothing is to be done.
    pub fn is_empty(&self) -> bool {
        self.list(false).1 == 0
    }

    /// The first items and their number, or only of those with a problem.
    pub fn list(&self, only_problems: bool) -> (Vec<LibraryItem>, u64) {
        let is_problem =
            |state| matches!(state, State::Conflict | State::Modified | State::Missing);
        let items = self.0.iter().filter_map(|(item, parts)| {
            let state = parts.state()?;
            (!only_problems || is_problem(state)).then(|| LibraryItem {
                item: item.clone(),
                state,
                cause: parts.cause,
            })
        });
        let mut items: Vec<_> = items.collect();
        let total = u64::try_from(items.len()).unwrap_or(u64::MAX);
        items.truncate(LIBRARY_REPORT_ITEMS_MAX);
        (items, total)
    }
}

impl Parts {
    fn state(&self) -> Option<State> {
        let only = |part| self.states.len() == 1 && self.states.contains(&part);
        if self.states.contains(&Part::Conflict) {
            Some(State::Conflict)
        } else if only(Part::Missing) {
            Some(State::Missing)
        } else if self.states.contains(&Part::Modified) || self.states.contains(&Part::Missing) {
            Some(State::Modified)
        } else if only(Part::Create) {
            Some(State::Create)
        } else if only(Part::Remove) {
            Some(State::Remove)
        } else if self.states.is_empty() || only(Part::Same) {
            None
        } else {
            Some(State::Update)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(findings: &[(&str, Finding)]) -> Items {
        let mut items = Items::default();
        for (item, finding) in findings {
            items.add((*item).to_owned(), *finding);
        }
        items
    }

    #[test]
    fn an_item_has_the_state_that_sums_up_its_parts() {
        use Finding::{Conflict, Create, Gone, Missing, Modified, Remove, Same, Update};
        let exists = Conflict(LibraryCause::Exists);
        for (parts, state) in [
            (vec![Same, Same], None),
            (vec![Gone], None),
            (vec![Create, Create], Some(State::Create)),
            (vec![Remove, Gone], Some(State::Remove)),
            (vec![Create, Same], Some(State::Update)),
            (vec![Remove, Same], Some(State::Update)),
            (vec![Update], Some(State::Update)),
            (vec![Missing, Missing], Some(State::Missing)),
            (vec![Missing, Same], Some(State::Modified)),
            (vec![Update, Modified], Some(State::Modified)),
            (vec![Modified, exists, Create], Some(State::Conflict)),
        ] {
            let parts: Vec<_> = parts.into_iter().map(|part| ("a", part)).collect();
            let items = items(&parts);
            let (list, _) = items.list(false);
            assert_eq!(list.first().map(|item| item.state), state, "{parts:?}");
            assert_eq!(items.is_empty(), state.is_none());
            let cause = (state == Some(State::Conflict)).then_some(LibraryCause::Exists);
            assert_eq!(list.first().and_then(|item| item.cause), cause);
        }
    }

    #[test]
    fn the_first_cause_counts_unless_the_repository_has_the_path() {
        let [exists, hidden, tracked] = [
            LibraryCause::Exists,
            LibraryCause::Hidden,
            LibraryCause::Tracked,
        ]
        .map(Finding::Conflict);
        for (parts, cause) in [
            ([exists, hidden], LibraryCause::Exists),
            ([exists, tracked], LibraryCause::Tracked),
            ([tracked, exists], LibraryCause::Tracked),
        ] {
            let (list, _) = items(&parts.map(|part| ("a", part))).list(true);
            assert_eq!(list[0].cause, Some(cause));
        }
    }

    #[test]
    fn a_report_names_a_bounded_number_of_items() {
        for (count, shown) in [(63, 63), (64, 64), (65, 64)] {
            let mut items = Items::default();
            for at in 0..count {
                items.add(format!(".agents/skills/{at}"), Finding::Create);
            }
            let (list, total) = items.list(false);
            assert_eq!((list.len(), total), (shown, count));
            assert!(!items.is_refused());
        }
        let items = items(&[("a", Finding::Create), ("b", Finding::Missing)]);
        let (problems, total) = items.list(true);
        assert_eq!((problems[0].item.as_str(), total), ("b", 1));
        assert!(items.is_refused());
    }
}
