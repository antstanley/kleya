//! Why the object store cannot be used, as far as somebody can do something about it.
//!
//! The adapter knows the reason, and `kleya` gets it only as the text of an error. So both take
//! the words that name it from here.

use std::fmt;

/// What keeps a host from its object store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreBarrier {
    /// The login or the credentials were good and have ended.
    LoginExpired,
    /// Programs that wrote it at the same time have damaged the file with the login.
    LoginDamaged,
    /// There is nothing to log in with.
    NoCredentials,
    /// The time of this host and that of the store are too far apart for a signature.
    WrongClock,
    /// The store knows who asks and refuses.
    Refused,
    /// The store, or the service that gives the credentials, does not answer.
    Unreachable,
}

impl StoreBarrier {
    const ALL: [Self; 6] = [
        Self::LoginExpired,
        Self::LoginDamaged,
        Self::NoCredentials,
        Self::WrongClock,
        Self::Refused,
        Self::Unreachable,
    ];

    /// The words with which an error names this.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::LoginExpired => "the AWS login has expired",
            Self::LoginDamaged => kleya_core::aws_login::DAMAGED,
            Self::NoCredentials => "there are no AWS credentials",
            Self::WrongClock => "the clock of this host is wrong",
            Self::Refused => "the store refuses access",
            Self::Unreachable => "the store cannot be reached",
        }
    }

    /// The first of these that the text of an error names.
    #[must_use]
    pub fn named_in(text: &str) -> Option<Self> {
        Self::explained_in(text).map(|(barrier, _)| barrier)
    }

    /// The first of these that the text of an error names, and the text from there on, which says
    /// what helps.
    #[must_use]
    pub fn explained_in(text: &str) -> Option<(Self, &str)> {
        let found = Self::ALL.into_iter();
        let found = found.filter_map(|barrier| Some((text.find(barrier.words())?, barrier)));
        let first = found.min_by_key(|(at, _)| *at);
        first.map(|(at, barrier)| (barrier, &text[at..]))
    }

    /// Whether the owner of the host has to log in, or to give it credentials.
    #[must_use]
    pub const fn needs_login(self) -> bool {
        matches!(
            self,
            Self::LoginExpired | Self::LoginDamaged | Self::NoCredentials
        )
    }
}

impl fmt::Display for StoreBarrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.words())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_barrier_is_found_in_the_text_that_names_it() {
        for barrier in StoreBarrier::ALL {
            let text = format!("flush of 'main' is incomplete: storage adapter s3: {barrier}; x");
            let explained = format!("{barrier}; x");
            let found = StoreBarrier::explained_in(&text);
            assert_eq!(found, Some((barrier, explained.as_str())));
        }
        for other in ["", "dispatch failure", "the AWS login", "NoSuchBucket"] {
            assert_eq!(StoreBarrier::named_in(other), None, "{other}");
        }
        let both = format!(
            "{}: {}",
            StoreBarrier::Refused,
            StoreBarrier::LoginExpired.words()
        );
        assert_eq!(StoreBarrier::named_in(&both), Some(StoreBarrier::Refused));
    }

    #[test]
    fn only_a_login_that_cannot_be_used_needs_a_new_one() {
        let needing = StoreBarrier::ALL.map(StoreBarrier::needs_login);
        assert_eq!(needing, [true, true, true, false, false, false]);
    }
}
