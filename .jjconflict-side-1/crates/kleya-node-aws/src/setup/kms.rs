//! The key that seals enrollment secrets, and its alias.

use super::{
    plan::{check_owner, ownership_tags, Key, KeyReading, KeyState, NotOwn, Tags, KEY_ALIAS},
    removal::Keys,
    Acted, Place,
};
use crate::{
    ec2::has_code,
    limits::{KMS_DELETION_WINDOW_DAYS, KMS_KEYS_MAX},
    patience::Patience,
    AwsPluginError, Result,
};
use aws_sdk_kms::{
    config::retry::RetryConfig,
    error::SdkError,
    operation::list_resource_tags::ListResourceTagsError,
    types::{KeyManagerType, KeyMetadata, KeySpec, KeyUsageType, OriginType, Tag},
    Client,
};

/// What KMS answers for some seconds about a key that has just been made or changed.
const UNSEEN: [&str; 3] = [NOT_FOUND, WRONG_STATE, "DisabledException"];
const NOT_FOUND: &str = "NotFoundException";
/// What it answers if the state of a key does not allow the call.
const WRONG_STATE: &str = "KMSInvalidStateException";

type TagsError = SdkError<ListResourceTagsError>;

/// The key and the time of its creation, in seconds.
type Dated = (f64, Key);

/// The part of the enrollment key that a launch needs, or all of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// The key of the alias, without its rotation.
    Launch,
    /// Its rotation too, and without an alias every key of the account.
    Setup,
}

fn state_of(meta: &KeyMetadata) -> KeyState {
    use aws_sdk_kms::types::KeyState as Kms;
    match meta.key_state() {
        Some(Kms::Enabled) => KeyState::Enabled,
        Some(Kms::Disabled) => KeyState::Disabled,
        Some(Kms::PendingDeletion) => KeyState::PendingDeletion,
        other => KeyState::Other(other.map_or("unknown", Kms::as_str).to_owned()),
    }
}

fn key_of(meta: &KeyMetadata) -> Result<Dated> {
    let arn = meta.arn().ok_or(AwsPluginError::MissingField("key.arn"))?;
    let seals = meta.key_spec() == Some(&KeySpec::SymmetricDefault)
        && meta.key_usage() == Some(&KeyUsageType::EncryptDecrypt)
        && meta.origin() == Some(&OriginType::AwsKms)
        && meta.key_manager() == Some(&KeyManagerType::Customer);
    let created = meta
        .creation_date()
        .map_or(f64::MAX, aws_sdk_kms::primitives::DateTime::as_secs_f64);
    let key = Key {
        id: meta.key_id().to_owned(),
        arn: arn.to_owned(),
        tags: Tags::new(),
        state: state_of(meta),
        seals,
        rotates: None,
    };
    Ok((created, key))
}

/// Read every tag of a key.
async fn read_tags(kms: &Client, id: &str) -> Result<Tags, Box<TagsError>> {
    let mut tags = Tags::new();
    let mut pages = kms.list_resource_tags().key_id(id).into_paginator().send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(Box::new)?;
        let read = page.tags().iter();
        tags.extend(read.map(|t| (t.tag_key().to_owned(), t.tag_value().to_owned())));
    }
    Ok(tags)
}

/// KMS has just named the key `id`, and does not know it at another place yet.
fn unseen(id: &str) -> AwsPluginError {
    AwsPluginError::Timeout(format!(
        "KMS does not show all of the key {id} yet: try again in a minute"
    ))
}

fn tags_unread(id: &str, err: Box<TagsError>) -> AwsPluginError {
    AwsPluginError::sdk(*err).leaving(format!("cannot read the tags of the KMS key {id}"))
}

/// Describe the key `id`, or the one that an alias names. `None` if there is none.
async fn describe(kms: &Client, id: &str) -> Result<Option<Dated>> {
    let out = match kms.describe_key().key_id(id).send().await {
        Ok(out) => out,
        Err(err) if has_code(&err, NOT_FOUND) => return Ok(None),
        Err(err) => {
            return Err(AwsPluginError::sdk(err).leaving(format!("cannot read the KMS key {id}")));
        }
    };
    let meta = out
        .key_metadata()
        .ok_or(AwsPluginError::MissingField("key_metadata"))?;
    key_of(meta).map(Some)
}

async fn read_rotation(kms: &Client, id: &str) -> Result<bool> {
    let out = kms.get_key_rotation_status().key_id(id).send().await;
    let out = out.map_err(|err| {
        if has_code(&err, NOT_FOUND) {
            return unseen(id);
        }
        AwsPluginError::sdk(err).leaving(format!("cannot read the rotation of the KMS key {id}"))
    })?;
    Ok(out.key_rotation_enabled())
}

/// Read what is there for the enrollment key.
pub async fn read(kms: &Client, place: &Place, depth: Depth) -> Result<KeyReading> {
    if let Some((_, mut key)) = describe(kms, KEY_ALIAS).await? {
        let tags = read_tags(kms, &key.id).await;
        key.tags = tags.map_err(|err| {
            if has_code(err.as_ref(), NOT_FOUND) {
                return unseen(&key.id);
            }
            tags_unread(&key.id, err)
        })?;
        if depth == Depth::Setup {
            complete(kms, place, &mut key).await?;
        }
        return Ok(KeyReading::Aliased(key));
    }
    match depth {
        Depth::Launch => Ok(KeyReading::Absent { unreadable: 0 }),
        Depth::Setup => search(kms, place).await,
    }
}

/// Read the rotation of a key that is kleya's. That of another is of no interest.
async fn complete(kms: &Client, place: &Place, key: &mut Key) -> Result<()> {
    let readable = matches!(key.state, KeyState::Enabled | KeyState::Disabled);
    if key.seals && readable && check_owner(&key.tags, &place.region).is_ok() {
        key.rotates = Some(read_rotation(kms, &key.id).await?);
    }
    Ok(())
}

/// Every key of the account whose tags `wanted` takes, and how many have tags that cannot be read.
///
/// A key that cannot be read is not kleya's: whoever may set up can read the keys that a setup
/// makes.
async fn list(kms: &Client, wanted: impl Fn(&Tags) -> bool) -> Result<(Vec<Dated>, usize)> {
    let (mut found, mut unreadable) = (Vec::<Dated>::new(), 0);
    let mut seen = 0;
    let mut pages = kms.list_keys().into_paginator().send();
    while let Some(page) = pages.next().await {
        let page = page
            .map_err(|err| AwsPluginError::sdk(err).leaving("cannot list the KMS keys".into()))?;
        seen += page.keys().len();
        if seen > KMS_KEYS_MAX {
            return Err(AwsPluginError::MissingField("end of the list of KMS keys"));
        }
        for id in page.keys().iter().filter_map(|entry| entry.key_id()) {
            let tags = match read_tags(kms, id).await {
                Ok(tags) => tags,
                Err(err) if has_code(err.as_ref(), "AccessDeniedException") => {
                    unreadable += 1;
                    continue;
                }
                // Deleted since it was listed.
                Err(err) if has_code(err.as_ref(), NOT_FOUND) => continue,
                Err(err) => return Err(tags_unread(id, err)),
            };
            if !wanted(&tags) {
                continue;
            }
            if let Some((created, key)) = describe(kms, id).await? {
                found.push((created, Key { tags, ..key }));
            }
        }
    }
    Ok((found, unreadable))
}

/// Look for a key with kleya's tags, which a setup left without its alias.
///
/// Takes the oldest that is enabled, or else the oldest.
async fn search(kms: &Client, place: &Place) -> Result<KeyReading> {
    let own = |tags: &Tags| check_owner(tags, &place.region).is_ok();
    let (mut found, unreadable) = list(kms, own).await?;
    found.retain(|(_, key)| key.seals && !matches!(key.state, KeyState::Other(_)));
    let oldest = found.into_iter().min_by(|(a_time, a), (b_time, b)| {
        let enabled = |key: &Key| key.state == KeyState::Enabled;
        let by_state = enabled(b).cmp(&enabled(a));
        let by_age = a_time.total_cmp(b_time).then_with(|| a.id.cmp(&b.id));
        by_state.then(by_age)
    });
    let Some((_, mut key)) = oldest else {
        return Ok(KeyReading::Absent { unreadable });
    };
    complete(kms, place, &mut key).await?;
    Ok(KeyReading::Unaliased(key))
}

/// Read the keys that a teardown removes or names: those with kleya's tags, and the one that the
/// alias names. With `only`, no other than that one is read.
pub async fn read_all(kms: &Client, place: &Place, only: Option<&str>) -> Result<Keys> {
    let aliased = describe(kms, KEY_ALIAS).await?;
    let (mut found, unreadable) = if let Some(id) = only {
        let key = describe(kms, id).await?;
        (Vec::from_iter(key), 0)
    } else {
        let own = |tags: &Tags| {
            matches!(
                check_owner(tags, &place.region),
                Ok(()) | Err(NotOwn::Newer)
            )
        };
        list(kms, own).await?
    };
    let name = aliased.as_ref().map(|(_, key)| key.id.clone());
    if let Some((created, key)) = aliased.filter(|_| only.is_none()) {
        if found.iter().all(|(_, other)| other.id != key.id) {
            found.push((created, key));
        }
    }
    found.sort_by(|(a_time, a), (b_time, b)| {
        let by_age = a_time.total_cmp(b_time);
        by_age.then_with(|| a.id.cmp(&b.id))
    });
    let mut all = Vec::new();
    for (_, mut key) in found {
        if key.tags.is_empty() {
            let tags = read_tags(kms, &key.id).await;
            key.tags = tags.map_err(|err| tags_unread(&key.id, err))?;
        }
        all.push(key);
    }
    Ok(Keys {
        aliased: name,
        all,
        unreadable,
    })
}

/// Make the key with its tags, and give it the alias.
pub async fn create(kms: &Client, place: &Place, patience: Patience<'_>) -> Result<Acted> {
    let tags = ownership_tags(&place.region)
        .into_iter()
        .map(|(key, value)| Tag::builder().tag_key(key).tag_value(value).build())
        .collect::<Result<Vec<_>, _>>()
        .map_err(AwsPluginError::sdk)?;
    // KMS has no token against a second key, so a call without an answer is not repeated here.
    let once = aws_sdk_kms::config::Builder::new().retry_config(RetryConfig::disabled());
    let made = kms
        .create_key()
        .description("Seals the enrollment secrets of Kleya Nodes")
        .set_tags(Some(tags))
        .customize()
        .config_override(once)
        .send()
        .await
        .map_err(|err| {
            AwsPluginError::sdk(err).leaving(
                "the KMS key was not made, or AWS did not say so. A key that exists all the same \
                 has kleya's tags, and the next setup uses it, unless another key has the \
                 alias by then"
                    .into(),
            )
        })?;
    let key = made
        .key_metadata()
        .ok_or(AwsPluginError::MissingField("new key_metadata"))?;
    let id = key.key_id();
    assert_ne!(id, "", "KMS names each key");
    let unfinished = |err: AwsPluginError| {
        err.leaving(format!(
            "the KMS key {id} exists with kleya's tags, and is not ready. The next setup uses it, \
             unless another key has {KEY_ALIAS} by then. If so, run: {}",
            give_up_command(place, id)
        ))
    };
    rotate(kms, id, patience).await.map_err(unfinished)?;
    if give_alias(kms, id, patience).await.map_err(unfinished)? {
        return Ok(Acted::Done);
    }
    settle(kms, place, id, patience).await
}

async fn rotate(kms: &Client, id: &str, patience: Patience<'_>) -> Result<()> {
    let call = || kms.enable_key_rotation().key_id(id).send();
    let done = patience.persist(&UNSEEN, call).await?;
    done.map(|_| ()).map_err(AwsPluginError::sdk)
}

/// Create the alias for the key `id`. Returns `false` if there is one already.
async fn give_alias(kms: &Client, id: &str, patience: Patience<'_>) -> Result<bool> {
    let call = || {
        let request = kms.create_alias().alias_name(KEY_ALIAS);
        request.target_key_id(id).send()
    };
    match patience.persist(&UNSEEN, call).await? {
        Ok(_) => Ok(true),
        Err(err) if has_code(&err, "AlreadyExistsException") => Ok(false),
        Err(err) => Err(AwsPluginError::sdk(err)),
    }
}

/// Another operator has created the alias after this process made the key `own`. Keep the key
/// that it names, and give up the own one if that is another.
async fn settle(kms: &Client, place: &Place, own: &str, patience: Patience<'_>) -> Result<Acted> {
    let named = loop {
        match describe(kms, KEY_ALIAS).await {
            Ok(Some((_, key))) => break Ok(key),
            Ok(None) => match patience.again().await {
                Ok(true) => {}
                Ok(false) => {
                    let late = format!("{KEY_ALIAS} exists, but AWS does not show its key");
                    break Err(AwsPluginError::Timeout(late));
                }
                Err(err) => break Err(err),
            },
            Err(err) => break Err(err),
        }
    };
    let key = named.map_err(|err| {
        err.leaving(format!(
            "the new KMS key {own} may be a spare one, because {KEY_ALIAS} exists already. Look \
             which key it names, and if it is another one, run: {}",
            give_up_command(place, own)
        ))
    })?;
    if key.id == own {
        return Ok(Acted::Done);
    }
    give_up(kms, own, patience).await.map_err(|err| {
        err.leaving(format!(
            "another setup was faster, and its key {} is used. The spare key {own} of this one \
             was not given up and costs money. Run: {}",
            key.id,
            give_up_command(place, own)
        ))
    })?;
    Ok(Acted::LookAgain)
}

/// Schedule the deletion of the key `id`, which this process has made.
async fn give_up(kms: &Client, id: &str, patience: Patience<'_>) -> Result<()> {
    let call = || {
        let request = kms.schedule_key_deletion().key_id(id);
        let request = request.pending_window_in_days(KMS_DELETION_WINDOW_DAYS);
        request.send()
    };
    let Err(err) = patience.persist(&[NOT_FOUND], call).await? else {
        return Ok(());
    };
    // The SDK repeats a call whose answer was lost, and KMS refuses the second one.
    if has_code(&err, WRONG_STATE) {
        let now = describe(kms, id).await.ok().flatten();
        if now.is_some_and(|(_, key)| key.state == KeyState::PendingDeletion) {
            return Ok(());
        }
    }
    Err(AwsPluginError::sdk(err))
}

/// The window is named although it is the default: the documented policy allows only this one.
fn give_up_command(place: &Place, id: &str) -> String {
    format!(
        "aws kms schedule-key-deletion{} --region {} --key-id {id} --pending-window-in-days \
         {KMS_DELETION_WINDOW_DAYS}",
        place.profile_option(),
        place.region
    )
}

/// Bring back `key`, which is kleya's, and do what is missing.
pub async fn repair(kms: &Client, reading: &KeyReading, patience: Patience<'_>) -> Result<Acted> {
    let (key, aliased) = match reading {
        KeyReading::Absent { .. } => return Ok(Acted::LookAgain),
        KeyReading::Aliased(key) => (key, true),
        KeyReading::Unaliased(key) => (key, false),
    };
    let id = key.id.as_str();
    if key.state == KeyState::PendingDeletion {
        match kms.cancel_key_deletion().key_id(id).send().await {
            Ok(_) => {}
            // Another operator has cancelled it first.
            Err(err) if has_code(&err, WRONG_STATE) => {}
            Err(err) => return Err(AwsPluginError::sdk(err)),
        }
    }
    if key.state != KeyState::Enabled {
        let call = || kms.enable_key().key_id(id).send();
        let done = patience.persist(&UNSEEN, call).await?;
        done.map_err(|err| {
            let what = format!("the KMS key {id} is still disabled");
            AwsPluginError::sdk(err).leaving(what)
        })?;
    }
    if key.rotates != Some(true) {
        rotate(kms, id, patience).await?;
    }
    if !aliased && !give_alias(kms, id, patience).await? {
        return Ok(Acted::LookAgain);
    }
    Ok(Acted::Done)
}

/// Schedule the deletion of `key`, which is kleya's, and delete the alias if that names it.
pub async fn delete(kms: &Client, place: &Place, key: &Key, aliased: bool) -> Result<Acted> {
    assert!(
        check_owner(&key.tags, &place.region).is_ok(),
        "others keep their keys"
    );
    let id = key.id.as_str();
    if key.state != KeyState::PendingDeletion {
        let request = kms.schedule_key_deletion().key_id(id);
        let request = request.pending_window_in_days(KMS_DELETION_WINDOW_DAYS);
        match request.send().await {
            Ok(_) => {}
            Err(err) if has_code(&err, NOT_FOUND) => {}
            // Another operator has scheduled it first, or works on it.
            Err(err) if has_code(&err, "KMSInvalidStateException") => return Ok(Acted::LookAgain),
            Err(err) => return Err(AwsPluginError::sdk(err)),
        }
    }
    if !aliased {
        return Ok(Acted::Done);
    }
    match kms.delete_alias().alias_name(KEY_ALIAS).send().await {
        Ok(_) => Ok(Acted::Done),
        Err(err) if has_code(&err, NOT_FOUND) => Ok(Acted::Done),
        Err(err) => Err(AwsPluginError::sdk(err).leaving(format!(
            "the KMS key {id} waits for its deletion, but {KEY_ALIAS} still names it"
        ))),
    }
}
