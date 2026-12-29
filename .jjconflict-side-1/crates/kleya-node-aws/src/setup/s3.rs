//! The bucket for Spaces. No call here reads, writes or deletes an object.

use super::{
    plan::{check_owner, ownership_tags, Tags},
    removal::Store,
    space::{Bucket, BucketReading, Elsewhere, Setting},
    Acted, Place,
};
use crate::{ec2::has_code, patience::Patience, AwsPluginError, Result};
use aws_config::{Region, SdkConfig};
use aws_sdk_s3::{
    error::{ProvideErrorMetadata, SdkError},
    types::{
        BucketLifecycleConfiguration, BucketLocationConstraint, BucketVersioningStatus,
        CreateBucketConfiguration, ObjectOwnership, OwnershipControls, OwnershipControlsRule,
        PublicAccessBlockConfiguration, ServerSideEncryption, ServerSideEncryptionByDefault,
        ServerSideEncryptionConfiguration, ServerSideEncryptionRule, Tag, VersioningConfiguration,
    },
    Client,
};
use std::sync::Arc;

/// The region whose buckets have no location constraint.
const REGION_WITHOUT_NAME: &str = "us-east-1";
/// Header in which S3 says where a bucket lies, also if it refuses everything else.
const REGION_HEADER: &str = "x-amz-bucket-region";
/// What S3 answers about a bucket that does not exist, or not yet everywhere.
const UNSEEN: &str = "NoSuchBucket";
/// What it answers if another call works on the bucket, also for a while after its deletion.
const AT_ONCE: &str = "OperationAborted";

/// The S3 of one account, with a client for each region.
#[derive(Debug, Clone)]
pub struct Storage {
    sdk: Arc<SdkConfig>,
    account: String,
    /// Region that is asked first.
    region: String,
}

/// Where a bucket lies.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Located {
    Absent,
    Refused,
    At(String),
}

/// The answer to a read, or `None` if S3 says `absent`: that the bucket has no such setting.
fn unless<T, E>(
    answer: Result<T, SdkError<E>>,
    absent: &str,
    bucket: &str,
    what: &str,
) -> Result<Option<T>>
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    match answer {
        Ok(out) => Ok(Some(out)),
        Err(err) if has_code(&err, absent) => Ok(None),
        // `HeadBucket` has just seen it, so it is new or being deleted.
        Err(err) if has_code(&err, UNSEEN) => Err(AwsPluginError::Timeout(format!(
            "S3 does not show all of the bucket {bucket} yet: try again in a minute"
        ))),
        Err(err) => {
            let state = format!("cannot read {what} of the bucket {bucket}");
            Err(AwsPluginError::sdk(err).leaving(state))
        }
    }
}

/// The code of no error, for reads that always have an answer.
const NEVER: &str = "";

impl Storage {
    /// The S3 of the account of `place`.
    pub fn new(sdk: &SdkConfig, place: &Place) -> Self {
        Self {
            sdk: Arc::new(sdk.clone()),
            account: place.account.clone(),
            region: place.region.clone(),
        }
    }

    fn client(&self, region: &str) -> Client {
        let config = aws_sdk_s3::config::Builder::from(&*self.sdk)
            .region(Region::new(region.to_owned()))
            // An emulator has no host name for each bucket.
            .force_path_style(self.sdk.endpoint_url().is_some())
            .build();
        Client::from_conf(config)
    }

    /// Ask S3 where the bucket `name` lies. Any region answers for all of the partition.
    async fn locate(&self, name: &str) -> Result<Located> {
        let mut region = self.region.clone();
        let mut moved = false;
        loop {
            let request = self.client(&region).head_bucket().bucket(name);
            let answer = request.expected_bucket_owner(&self.account).send().await;
            let (status, named) = match &answer {
                Ok(out) => (200, out.bucket_region().map(ToOwned::to_owned)),
                Err(err) => {
                    let raw = err.raw_response();
                    let named = raw.and_then(|raw| raw.headers().get(REGION_HEADER));
                    let status = raw.map_or(0, |raw| raw.status().as_u16());
                    (status, named.map(ToOwned::to_owned))
                }
            };
            if let Some(other) = named.filter(|other| *other != region && !moved) {
                region = kleya_core::model::region::Region::new(other)?.to_string();
                moved = true;
                continue;
            }
            return match (status, answer) {
                (_, Ok(_)) => Ok(Located::At(region)),
                (404, _) => Ok(Located::Absent),
                (403, _) => Ok(Located::Refused),
                (_, Err(err)) => {
                    let state = format!("cannot ask S3 for the bucket {name}");
                    Err(AwsPluginError::sdk(err).leaving(state))
                }
            };
        }
    }

    /// Whether there is a bucket `name`, of whatever account.
    pub async fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.locate(name).await? != Located::Absent)
    }

    /// Read the bucket of the setup.
    pub async fn read(&self, name: &str) -> Result<BucketReading> {
        match self.locate(name).await? {
            Located::Absent => Ok(BucketReading::Absent),
            Located::Refused => Ok(BucketReading::Refused),
            Located::At(region) => {
                let bucket = self.read_settings(name, region).await?;
                Ok(BucketReading::Found(Box::new(bucket)))
            }
        }
    }

    async fn read_settings(&self, name: &str, region: String) -> Result<Bucket> {
        let (s3, owner) = (self.client(&region), &self.account);
        let request = s3.get_bucket_tagging().bucket(name);
        let answer = request.expected_bucket_owner(owner).send().await;
        let tags = unless(answer, "NoSuchTagSet", name, "the tags")?;
        let request = s3.get_public_access_block().bucket(name);
        let answer = request.expected_bucket_owner(owner).send().await;
        let absent = "NoSuchPublicAccessBlockConfiguration";
        let blocks = unless(answer, absent, name, "the public access block")?;
        let request = s3.get_bucket_ownership_controls().bucket(name);
        let answer = request.expected_bucket_owner(owner).send().await;
        let absent = "OwnershipControlsNotFoundError";
        let controls = unless(answer, absent, name, "the object ownership")?;
        let request = s3.get_bucket_encryption().bucket(name);
        let answer = request.expected_bucket_owner(owner).send().await;
        let absent = "ServerSideEncryptionConfigurationNotFoundError";
        let encryption = unless(answer, absent, name, "the encryption")?;
        let request = s3.get_bucket_lifecycle_configuration().bucket(name);
        let answer = request.expected_bucket_owner(owner).send().await;
        let absent = "NoSuchLifecycleConfiguration";
        let lifecycle = unless(answer, absent, name, "the lifecycle rules")?;
        let request = s3.get_bucket_policy().bucket(name);
        let answer = request.expected_bucket_owner(owner).send().await;
        let policy = unless(answer, "NoSuchBucketPolicy", name, "the policy")?;
        let policy = policy.map(|out| serde_json::from_str(out.policy().unwrap_or_default()));

        let tags = tags
            .iter()
            .flat_map(aws_sdk_s3::operation::get_bucket_tagging::GetBucketTaggingOutput::tag_set);
        let blocks = blocks.and_then(|out| out.public_access_block_configuration);
        let controls = controls.and_then(|out| out.ownership_controls);
        let encryption = encryption.and_then(|out| out.server_side_encryption_configuration);
        let minimum = lifecycle.as_ref();
        Ok(Bucket {
            versioned: is_versioned(&s3, name, owner).await?,
            tags: tags
                .map(|tag| (tag.key().to_owned(), tag.value().to_owned()))
                .collect::<Tags>(),
            private: blocks == Some(all_blocks()),
            owner_enforced: controls == Some(enforced()?),
            encryption: encryption.map_or_default(|all| all.rules),
            policy: policy
                .transpose()
                .map_err(|_| AwsPluginError::MissingField("bucket policy in JSON"))?,
            transition_minimum: minimum
                .and_then(|out| out.transition_default_minimum_object_size().cloned()),
            lifecycle: lifecycle.and_then(|out| out.rules).unwrap_or_default(),
            region,
        })
    }

    /// Read what a teardown has to know about the bucket `name`. Only `with_content` does it look
    /// whether one that is kleya's is empty.
    pub async fn read_store(&self, place: &Place, name: &str, with_content: bool) -> Result<Store> {
        let region = match self.locate(name).await? {
            Located::Absent => return Ok(Store::Absent),
            Located::Refused => return Ok(Store::Refused),
            Located::At(region) => region,
        };
        let s3 = self.client(&region);
        let request = s3.get_bucket_tagging().bucket(name);
        let answer = request.expected_bucket_owner(&self.account).send().await;
        let tags = unless(answer, "NoSuchTagSet", name, "the tags")?;
        let tags = tags.map_or_default(|out| out.tag_set).into_iter();
        let tags: Tags = tags.map(|tag| (tag.key, tag.value)).collect();
        let own = check_owner(&tags, &place.region).is_ok();
        let holds = if with_content && own {
            self.content(&s3, name).await?
        } else {
            None
        };
        Ok(Store::Found {
            region,
            tags,
            holds,
        })
    }

    /// What the first page of the bucket holds, in words, or `None` if it is empty.
    async fn content(&self, s3: &Client, name: &str) -> Result<Option<String>> {
        let request = s3.list_object_versions().bucket(name);
        let answer = request.expected_bucket_owner(&self.account).send().await;
        let what = "the versions";
        // A bucket that has just been seen and cannot be listed is not an empty one.
        let page = unless(answer, NEVER, name, what)?.ok_or(AwsPluginError::MissingField(what))?;
        let (versions, markers) = (page.versions(), page.delete_markers());
        let current = |v: &&aws_sdk_s3::types::ObjectVersion| v.is_latest() == Some(true);
        let objects = versions.iter().filter(current).count();
        let more = if page.is_truncated() == Some(true) {
            " or more"
        } else {
            ""
        };
        if !versions.is_empty() || !markers.is_empty() || !more.is_empty() {
            return Ok(Some(format!(
                "{objects} objects, {} old versions and {} delete markers{more}",
                versions.len() - objects,
                markers.len()
            )));
        }
        let request = s3.list_multipart_uploads().bucket(name);
        let answer = request.expected_bucket_owner(&self.account).send().await;
        let what = "the unfinished uploads";
        let page = unless(answer, NEVER, name, what)?.ok_or(AwsPluginError::MissingField(what))?;
        let uploads = page.uploads().len();
        let empty = uploads == 0 && page.is_truncated() != Some(true);
        Ok((!empty).then(|| format!("{uploads} unfinished uploads")))
    }

    /// Delete the bucket `name`, which S3 refuses if it holds anything.
    pub async fn delete(&self, name: &str, region: &str) -> Result<Acted> {
        let request = self.client(region).delete_bucket().bucket(name);
        let answer = request.expected_bucket_owner(&self.account).send().await;
        match answer {
            Ok(_) => Ok(Acted::Done),
            Err(err) if has_code(&err, UNSEEN) => Ok(Acted::Done),
            // The new reading shows what has arrived.
            Err(err) if has_code(&err, "BucketNotEmpty") || has_code(&err, AT_ONCE) => {
                Ok(Acted::LookAgain)
            }
            Err(err) => Err(AwsPluginError::sdk(err)),
        }
    }

    /// Find out what a Node could destroy for good in a bucket that setup did not make.
    pub async fn look_elsewhere(&self, name: &str) -> Result<Elsewhere> {
        let region = match self.locate(name).await? {
            Located::Absent => return Ok(Elsewhere::Absent),
            Located::Refused => return Ok(Elsewhere::Unreadable),
            Located::At(region) => region,
        };
        match is_versioned(&self.client(&region), name, &self.account).await {
            Ok(true) => Ok(Elsewhere::Versioned),
            Ok(false) => Ok(Elsewhere::Unversioned),
            Err(AwsPluginError::Unfinished { source, .. }) if is_denied(&source) => {
                Ok(Elsewhere::Unreadable)
            }
            Err(err) => Err(err),
        }
    }

    /// Make the bucket `name` with its tags. S3 lets nobody else in from the start, and its
    /// settings follow once it shows.
    pub async fn create(&self, place: &Place, name: &str, region: &str) -> Result<Acted> {
        let tags = ownership_tags(&place.region).into_iter();
        let tags = tags.map(|(key, value)| Tag::builder().key(key).value(value).build());
        let tags = tags
            .collect::<Result<_, _>>()
            .map_err(AwsPluginError::sdk)?;
        let named = region != REGION_WITHOUT_NAME;
        let location = named.then(|| BucketLocationConstraint::from(region));
        let configuration = CreateBucketConfiguration::builder()
            .set_location_constraint(location)
            .set_tags(Some(tags))
            .build();
        let request = self.client(region).create_bucket().bucket(name);
        let made = request
            .object_ownership(ObjectOwnership::BucketOwnerEnforced)
            .create_bucket_configuration(configuration)
            .send()
            .await;
        match made {
            Ok(_) => Ok(Acted::Partly),
            Err(err) if has_code(&err, "BucketAlreadyOwnedByYou") || has_code(&err, AT_ONCE) => {
                Ok(Acted::LookAgain)
            }
            Err(err) if has_code(&err, "BucketAlreadyExists") => {
                Err(AwsPluginError::Conflict(format!(
                    "nothing was made: another account has a bucket named {name}. For a bucket \
                     of your own, use --space-access BUCKET/PREFIX instead of --space"
                )))
            }
            Err(err) => Err(AwsPluginError::sdk(err)),
        }
    }

    /// Write the settings of the bucket that are not as they should be.
    pub async fn configure(
        &self,
        place: &Place,
        name: &str,
        bucket: &Bucket,
        patience: Patience<'_>,
    ) -> Result<Acted> {
        let wrong = bucket.wrong(&place.bucket_arn(name));
        for setting in wrong.map_err(AwsPluginError::sdk)? {
            let acted = self.write(place, name, bucket, setting, patience).await;
            let acted = acted.map_err(|err| {
                err.leaving(format!(
                    "the bucket {name} exists with kleya's tags, and not every setting is written"
                ))
            })?;
            if acted != Acted::Done {
                return Ok(acted);
            }
        }
        Ok(Acted::Done)
    }

    async fn write(
        &self,
        place: &Place,
        name: &str,
        bucket: &Bucket,
        setting: Setting,
        patience: Patience<'_>,
    ) -> Result<Acted> {
        let (s3, owner) = (self.client(&bucket.region), &self.account);
        let early = [UNSEEN];
        match setting {
            Setting::PublicAccess => {
                let call = || {
                    let request = s3.put_public_access_block().bucket(name);
                    let request = request.public_access_block_configuration(all_blocks());
                    request.expected_bucket_owner(owner).send()
                };
                written(patience.persist(&early, call).await?)
            }
            Setting::Ownership => {
                let controls = enforced()?;
                let call = || {
                    let request = s3.put_bucket_ownership_controls().bucket(name);
                    let request = request.ownership_controls(controls.clone());
                    request.expected_bucket_owner(owner).send()
                };
                written(patience.persist(&early, call).await?)
            }
            Setting::TlsOnly => {
                let policy = bucket.policy_with_own(&place.bucket_arn(name)).to_string();
                let call = || {
                    let request = s3.put_bucket_policy().bucket(name).policy(&policy);
                    request.expected_bucket_owner(owner).send()
                };
                written(patience.persist(&early, call).await?)
            }
            Setting::Encryption => {
                let encryption = sse_s3(&bucket.encryption)?;
                let call = || {
                    let request = s3.put_bucket_encryption().bucket(name);
                    let request = request.server_side_encryption_configuration(encryption.clone());
                    request.expected_bucket_owner(owner).send()
                };
                written(patience.persist(&early, call).await?)
            }
            Setting::Versioning => {
                let on = VersioningConfiguration::builder();
                let on = on.status(BucketVersioningStatus::Enabled).build();
                let call = || {
                    let request = s3.put_bucket_versioning().bucket(name);
                    let request = request.versioning_configuration(on.clone());
                    request.expected_bucket_owner(owner).send()
                };
                written(patience.persist(&early, call).await?)
            }
            Setting::Lifecycle => self.write_rules(name, bucket, patience).await,
        }
    }

    async fn write_rules(
        &self,
        name: &str,
        bucket: &Bucket,
        patience: Patience<'_>,
    ) -> Result<Acted> {
        let s3 = self.client(&bucket.region);
        let rules = bucket.lifecycle_with_own().map_err(AwsPluginError::sdk)?;
        let rules = BucketLifecycleConfiguration::builder().set_rules(Some(rules));
        let rules = rules.build().map_err(AwsPluginError::sdk)?;
        let call = || {
            let minimum = bucket.transition_minimum.clone();
            s3.put_bucket_lifecycle_configuration()
                .bucket(name)
                .set_transition_default_minimum_object_size(minimum)
                .lifecycle_configuration(rules.clone())
                .expected_bucket_owner(&self.account)
                .send()
        };
        written(patience.persist(&[UNSEEN], call).await?)
    }
}

/// Whether a write is done, or another call was in its way.
fn written<T, E>(answer: Result<T, SdkError<E>>) -> Result<Acted>
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    match answer {
        Ok(_) => Ok(Acted::Done),
        Err(err) if has_code(&err, AT_ONCE) => Ok(Acted::LookAgain),
        Err(err) => Err(AwsPluginError::sdk(err)),
    }
}

async fn is_versioned(s3: &Client, name: &str, owner: &str) -> Result<bool> {
    let request = s3.get_bucket_versioning().bucket(name);
    let answer = request.expected_bucket_owner(owner).send().await;
    let out = unless(answer, NEVER, name, "the versioning")?;
    let status = out.and_then(|out| out.status);
    Ok(status == Some(BucketVersioningStatus::Enabled))
}

fn is_denied(err: &AwsPluginError) -> bool {
    use aws_sdk_s3::operation::get_bucket_versioning::GetBucketVersioningError;
    let AwsPluginError::Sdk(source) = err else {
        return false;
    };
    let err = source.downcast_ref::<SdkError<GetBucketVersioningError>>();
    err.is_some_and(|err| has_code(err, "AccessDenied"))
}

fn all_blocks() -> PublicAccessBlockConfiguration {
    PublicAccessBlockConfiguration::builder()
        .block_public_acls(true)
        .ignore_public_acls(true)
        .block_public_policy(true)
        .restrict_public_buckets(true)
        .build()
}

fn enforced() -> Result<OwnershipControls> {
    let rule = OwnershipControlsRule::builder();
    let rule = rule.object_ownership(ObjectOwnership::BucketOwnerEnforced);
    let rule = rule.build().map_err(AwsPluginError::sdk)?;
    let controls = OwnershipControls::builder().rules(rule).build();
    controls.map_err(AwsPluginError::sdk)
}

/// SSE-S3 as the default, with what else the rules of the bucket say, such as blocked kinds.
fn sse_s3(rules: &[ServerSideEncryptionRule]) -> Result<ServerSideEncryptionConfiguration> {
    let default = ServerSideEncryptionByDefault::builder();
    let default = default.sse_algorithm(ServerSideEncryption::Aes256).build();
    let first = rules.first().cloned();
    let mut rule = first.unwrap_or_else(|| ServerSideEncryptionRule::builder().build());
    rule.apply_server_side_encryption_by_default = Some(default.map_err(AwsPluginError::sdk)?);
    let all = ServerSideEncryptionConfiguration::builder().rules(rule);
    all.build().map_err(AwsPluginError::sdk)
}
