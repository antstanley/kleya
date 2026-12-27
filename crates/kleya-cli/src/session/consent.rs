//! Questions about secrets, which only a person at a terminal can answer.

use super::Result;
use crate::{
    dispatch::{ask_person, can_ask, Answer},
    output,
};
use kleya_core::Error;
use tokio_util::sync::CancellationToken;

/// Whoever decides whether a secret may be sent.
#[allow(async_fn_in_trait)] // Nothing here moves to another thread.
pub trait Consent {
    /// Whether somebody can see a question and answer it.
    fn can_ask(&self) -> bool;

    /// Show `facts`, one on each line, and ask `question`. Only `true` is consent.
    async fn ask(&mut self, facts: &[String], question: &str) -> Result<bool>;
}

/// The operator at the terminal of this command.
pub struct AtTerminal<'a> {
    pub cancel: &'a CancellationToken,
}

impl Consent for AtTerminal<'_> {
    fn can_ask(&self) -> bool {
        can_ask()
    }

    async fn ask(&mut self, facts: &[String], question: &str) -> Result<bool> {
        for fact in facts {
            output::hint(fact);
        }
        match ask_person(question, self.cancel).await? {
            Answer::Yes => Ok(true),
            Answer::Cancelled => Err(Error::UserAborted),
            Answer::No | Answer::Late | Answer::NotAsked => Ok(false),
        }
    }
}
