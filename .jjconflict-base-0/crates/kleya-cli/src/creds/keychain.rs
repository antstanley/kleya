//! The Keychain of macOS, which has the values there.

use super::value::SecretValue;
use kleya_core::{model::primitives::SecretName, Result};

/// Service of every item. The account is the name of the secret.
#[cfg(any(test, target_os = "macos"))]
const SERVICE: &str = "dev.kleya.creds";

/// A store of the operating system for values.
pub trait Keychain {
    /// Replace the value of a name.
    fn set(&self, name: &SecretName, value: &SecretValue) -> Result<()>;

    /// The value of a name. Without `may_ask`, the system does not show a question to the user,
    /// and [`kleya_core::Error::UserAborted`] says that it would have needed to.
    fn get(&self, name: &SecretName, may_ask: bool) -> Result<Option<SecretValue>>;

    /// Delete the value of a name, if there is one.
    fn delete(&self, name: &SecretName) -> Result<()>;
}

/// That of this machine. `None` where values are in files.
#[allow(clippy::unnecessary_wraps)] // Only macOS always has one.
pub(super) fn of_this_machine() -> Option<Box<dyn Keychain>> {
    #[cfg(target_os = "macos")]
    return Some(Box::new(mac::Login));
    #[cfg(not(target_os = "macos"))]
    None
}

/// What a status of the Keychain means for the command. Says on stderr what helps.
#[cfg(any(test, target_os = "macos"))]
fn refusal(status: i32) -> kleya_core::Error {
    use kleya_core::Error;
    const USER_CANCELED: i32 = -128;
    const AUTH_FAILED: i32 = -25_293;
    const INTERACTION_NOT_ALLOWED: i32 = -25_308;
    match status {
        USER_CANCELED | AUTH_FAILED | INTERACTION_NOT_ALLOWED => {
            // The error itself only says that a person did not agree.
            crate::output::hint(
                "the Keychain did not give access: it was denied, or the Keychain is locked and \
                 macOS cannot ask here. Repeat the command in a terminal window on this Mac, or \
                 run first: security unlock-keychain",
            );
            Error::UserAborted
        }
        // The number says what happened, and nothing about the value.
        _ => Error::Io(std::io::Error::other(format!(
            "the Keychain failed with status {status} for service {SERVICE}"
        ))),
    }
}

/// The error for an item that is still there after it was deleted. Why is not known.
#[cfg(any(test, target_os = "macos"))]
fn not_deleted(name: &SecretName) -> kleya_core::Error {
    kleya_core::Error::Io(std::io::Error::other(format!(
        "the Keychain has not deleted the item of service {SERVICE} and account {name}, which \
         another version of kleya has stored. Run: security unlock-keychain, and repeat the \
         command, or delete the item in Keychain Access"
    )))
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{not_deleted, refusal, Keychain, SecretName, SecretValue, SERVICE};
    use crate::interrupt::block_until_interrupt;
    use kleya_core::Result;
    use security_framework::{
        base::Error,
        item::{ItemClass, ItemSearchOptions, Limit, Reference, SearchResult},
        os::macos::keychain::SecKeychain,
        passwords::{delete_generic_password, generic_password, set_generic_password},
        passwords_options::PasswordOptions,
    };
    use zeroize::Zeroizing;

    const ITEM_NOT_FOUND: i32 = -25_300;
    /// Another program has made the item. Each update of `kleya` is another program to macOS.
    const INVALID_OWNER_EDIT: i32 = -25_244;

    /// The login keychain of the user.
    pub(super) struct Login;

    impl Keychain for Login {
        fn set(&self, name: &SecretName, value: &SecretValue) -> Result<()> {
            // A new item trusts this program. An old one can trust another, and would make the
            // system ask each time.
            self.delete(name)?;
            set_generic_password(SERVICE, name.as_str(), value.expose().as_bytes())
                .map_err(|error| refusal(error.code()))
        }

        fn get(&self, name: &SecretName, may_ask: bool) -> Result<Option<SecretValue>> {
            let name = name.clone();
            // The system can ask at the screen for as long as nobody answers.
            block_until_interrupt(move || read(&name, may_ask))
        }

        fn delete(&self, name: &SecretName) -> Result<()> {
            match delete_generic_password(SERVICE, name.as_str()) {
                Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
                Err(error) if error.code() != INVALID_OWNER_EDIT => Err(refusal(error.code())),
                // It has deleted one item at most, and each keychain of the user can have one.
                _ => delete_by_reference(name),
            }
        }
    }

    fn read(name: &SecretName, may_ask: bool) -> Result<Option<SecretValue>> {
        let quiet = (!may_ask).then(SecKeychain::disable_user_interaction);
        let _quiet = quiet
            .transpose()
            .map_err(|error: Error| refusal(error.code()))?;
        let item = PasswordOptions::new_generic_password(SERVICE, name.as_str());
        match generic_password(item) {
            Ok(bytes) => SecretValue::new(&Zeroizing::new(bytes)).map(Some),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(refusal(error.code())),
        }
    }

    /// Delete every item of this name by its reference, as Keychain Access does. That needs no
    /// right to its value, so it also works for an item of another program.
    fn delete_by_reference(name: &SecretName) -> Result<()> {
        let items = references(name)?;
        if items.is_empty() {
            return Ok(());
        }
        for item in items {
            if let SearchResult::Ref(Reference::KeychainItem(item)) = item {
                item.delete();
            }
        }
        // The call above does not say whether it has worked.
        if references(name)?.is_empty() {
            return Ok(());
        }
        Err(not_deleted(name))
    }

    fn references(name: &SecretName) -> Result<Vec<SearchResult>> {
        let found = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(SERVICE)
            .account(name.as_str())
            .load_refs(true)
            .limit(Limit::All)
            .search();
        match found {
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(Vec::new()),
            found => found.map_err(|error| refusal(error.code())),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use kleya_core::Error;
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    /// A Keychain in memory.
    #[derive(Clone, Default)]
    pub(crate) struct Fake {
        pub(crate) items: Rc<RefCell<BTreeMap<SecretName, SecretValue>>>,
        /// Whether the system would have to ask the user before it gives a value.
        pub(crate) asks: Rc<RefCell<bool>>,
        pub(crate) is_broken: Rc<RefCell<bool>>,
        /// How often a value was asked for.
        pub(crate) reads: Rc<RefCell<usize>>,
    }

    impl Fake {
        fn check(&self) -> Result<()> {
            if *self.is_broken.borrow() {
                return Err(refusal(-1));
            }
            Ok(())
        }
    }

    impl Keychain for Fake {
        fn set(&self, name: &SecretName, value: &SecretValue) -> Result<()> {
            self.check()?;
            self.items.borrow_mut().insert(name.clone(), value.clone());
            Ok(())
        }

        fn get(&self, name: &SecretName, may_ask: bool) -> Result<Option<SecretValue>> {
            self.check()?;
            *self.reads.borrow_mut() += 1;
            if *self.asks.borrow() && !may_ask {
                return Err(refusal(-25_308));
            }
            Ok(self.items.borrow().get(name).cloned())
        }

        fn delete(&self, name: &SecretName) -> Result<()> {
            self.check()?;
            self.items.borrow_mut().remove(name);
            Ok(())
        }
    }

    #[test]
    fn an_item_that_stays_is_named_with_what_helps() {
        let error = not_deleted(&SecretName::new("npm").unwrap());
        assert_eq!(crate::exit_code::code_for(&error), 74);
        let text = error.to_string();
        for part in [SERVICE, "account npm", "security unlock-keychain"] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn a_refusal_of_the_user_is_not_a_failure() {
        for status in [-128, -25_293, -25_308] {
            assert!(matches!(refusal(status), Error::UserAborted), "{status}");
        }
        for status in [-25_299, -25_300, -25_291, 1] {
            let Error::Io(error) = refusal(status) else {
                panic!("{status}");
            };
            assert!(error.to_string().contains(&status.to_string()));
        }
    }
}
