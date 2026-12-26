//! The end of a spot request, before its instance is terminated.
//!
//! AWS answers the end of an instance with a new one while a persistent request is open.

use crate::{
    ec2::{has_code, AwsEc2Provider},
    limits::SPOT_REQUEST_VISIBLE_SECONDS,
    AwsPluginError, Result,
};
use aws_sdk_ec2::types as e;
use node_core::ProviderNodeId;
use std::time::{SystemTime, UNIX_EPOCH};

/// What `terminate` has to do about a spot request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// The request starts no further instance.
    Leave,
    /// It is kleya's and can start another one.
    Cancel,
    /// It can start another one, but does not carry kleya's tag.
    Refuse,
}

/// What became of the spot request of an instance.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct EndedRequest {
    /// The request that this call has cancelled.
    pub cancelled: Option<String>,
    /// An instance that the request had started in place of the one to terminate, now or before
    /// an earlier call cancelled it.
    pub replacement: Option<ProviderNodeId>,
}

fn action_for(request: &e::SpotInstanceRequest) -> Action {
    use e::SpotInstanceState::{Cancelled, Closed, Failed};
    if matches!(request.state(), Some(Cancelled | Closed | Failed)) {
        return Action::Leave;
    }
    let managed = request
        .tags()
        .iter()
        .any(|tag| tag.key() == Some("kleya:managed") && tag.value() == Some("true"));
    if managed {
        return Action::Cancel;
    }
    // Requests of earlier versions have no tags. One that is spent after one instance is harmless.
    match request.r#type() {
        Some(e::SpotInstanceType::OneTime) => Action::Leave,
        _ => Action::Refuse,
    }
}

/// Whether a request that EC2 does not know is gone, judged by the age of its instance.
const fn is_gone(instance_age_seconds: i64) -> bool {
    instance_age_seconds >= SPOT_REQUEST_VISIBLE_SECONDS
}

fn age_seconds(instance: &e::Instance) -> Result<i64> {
    let started = instance
        .launch_time()
        .ok_or(AwsPluginError::MissingField("launch_time"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(AwsPluginError::sdk)?;
    let now = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    Ok(now.saturating_sub(started.secs()))
}

/// The instance that `request` has started in place of `instance`.
fn replacement_of(
    request: &e::SpotInstanceRequest,
    instance: &e::Instance,
) -> Result<Option<ProviderNodeId>> {
    let other = request
        .instance_id()
        .filter(|other| !other.is_empty() && Some(*other) != instance.instance_id());
    Ok(other.map(ProviderNodeId::new).transpose()?)
}

/// Whether `instance` ends or has ended, so that an open request can already replace it.
pub(crate) fn has_ended(instance: &e::Instance) -> bool {
    use e::InstanceStateName::{ShuttingDown, Terminated};
    let state = instance.state().and_then(e::InstanceState::name);
    matches!(state, Some(ShuttingDown | Terminated))
}

impl AwsEc2Provider {
    /// Make sure that the spot request of `instance` starts no other one.
    ///
    /// # Errors
    ///
    /// Returns an error whenever that is not certain. The instance then has to stay: ending it
    /// would start another.
    pub(crate) async fn end_spot_request(&self, instance: &e::Instance) -> Result<EndedRequest> {
        let Some(id) = instance
            .spot_instance_request_id()
            .filter(|id| !id.is_empty())
        else {
            let spot = instance.instance_lifecycle() == Some(&e::InstanceLifecycleType::Spot);
            if spot && !is_gone(age_seconds(instance)?) {
                return Err(AwsPluginError::MissingField(
                    "the ID of the spot request, which is not visible yet",
                ));
            }
            return Ok(EndedRequest::default());
        };
        let Some(mut request) = self.find_spot_request(id).await? else {
            if is_gone(age_seconds(instance)?) {
                return Ok(EndedRequest::default());
            }
            return Err(AwsPluginError::MissingField(
                "the spot request, which is not visible yet",
            ));
        };
        let action = action_for(&request);
        match action {
            Action::Leave => {}
            Action::Refuse => {
                return Err(AwsPluginError::ConfigInvalid(format!(
                    "the request lacks the tag kleya:managed=true and would start another \
                     instance. If it is yours, run: aws ec2 create-tags --region {} --resources \
                     {id} --tags Key=kleya:managed,Value=true",
                    self.region
                )));
            }
            Action::Cancel => {
                self.cancel_spot_request(id).await?;
                if has_ended(instance) {
                    // The request can have started another one since it was read.
                    let again = self.find_spot_request(id).await?;
                    request = again.ok_or(AwsPluginError::MissingField("the cancelled request"))?;
                }
            }
        }
        Ok(EndedRequest {
            cancelled: (action == Action::Cancel).then(|| id.to_owned()),
            replacement: replacement_of(&request, instance)?,
        })
    }

    /// Read one spot request. `None` means that EC2 does not know it.
    async fn find_spot_request(&self, id: &str) -> Result<Option<e::SpotInstanceRequest>> {
        let answer = self
            .ec2
            .describe_spot_instance_requests()
            .spot_instance_request_ids(id)
            .send()
            .await;
        let found = match answer {
            Ok(found) => found,
            Err(err) if has_code(&err, "InvalidSpotInstanceRequestID.NotFound") => return Ok(None),
            Err(err) => return Err(AwsPluginError::sdk(err)),
        };
        let mut requests = found.spot_instance_requests.unwrap_or_default().into_iter();
        let request = requests.next();
        if request
            .as_ref()
            .is_some_and(|r| r.spot_instance_request_id() != Some(id))
        {
            return Err(AwsPluginError::MissingField("the spot request asked for"));
        }
        Ok(request)
    }

    async fn cancel_spot_request(&self, id: &str) -> Result<()> {
        use e::CancelSpotInstanceRequestState::{Cancelled, Closed, Completed};
        let out = self
            .ec2
            .cancel_spot_instance_requests()
            .spot_instance_request_ids(id)
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        let state = out
            .cancelled_spot_instance_requests()
            .iter()
            .find(|request| request.spot_instance_request_id() == Some(id))
            .and_then(e::CancelledSpotInstanceRequest::state);
        match state {
            Some(Cancelled | Closed | Completed) => Ok(()),
            _ => Err(AwsPluginError::MissingField(
                "the cancelled state of the spot request",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use e::{SpotInstanceState as State, SpotInstanceType as Kind};

    fn request(state: State, kind: Option<Kind>, managed: Option<&str>) -> e::SpotInstanceRequest {
        let tag = managed.map(|value| {
            let tag = e::Tag::builder().key("kleya:managed").value(value);
            vec![tag.build()]
        });
        e::SpotInstanceRequest::builder()
            .state(state)
            .set_type(kind)
            .set_tags(tag)
            .build()
    }

    #[test]
    fn a_request_that_can_start_an_instance_is_cancelled_only_with_the_tag() {
        for state in [State::Active, State::Open, State::Disabled] {
            for kind in [Some(Kind::Persistent), Some(Kind::OneTime), None] {
                let ours = request(state.clone(), kind.clone(), Some("true"));
                assert_eq!(action_for(&ours), Action::Cancel, "{state:?} {kind:?}");
                for tag in [None, Some("false")] {
                    let other = request(state.clone(), kind.clone(), tag);
                    let expected = match kind {
                        Some(Kind::OneTime) => Action::Leave,
                        _ => Action::Refuse,
                    };
                    assert_eq!(action_for(&other), expected, "{state:?} {kind:?} {tag:?}");
                }
            }
        }
    }

    #[test]
    fn a_request_that_has_ended_is_left() {
        for state in [State::Cancelled, State::Closed, State::Failed] {
            for managed in [None, Some("true")] {
                let ended = request(state.clone(), Some(Kind::Persistent), managed);
                assert_eq!(action_for(&ended), Action::Leave, "{state:?}");
            }
        }
    }

    #[test]
    fn a_missing_request_is_gone_once_ec2_must_have_shown_it() {
        assert!(!is_gone(-1));
        assert!(!is_gone(SPOT_REQUEST_VISIBLE_SECONDS - 1));
        assert!(is_gone(SPOT_REQUEST_VISIBLE_SECONDS));
        assert!(is_gone(SPOT_REQUEST_VISIBLE_SECONDS + 1));
    }
}
