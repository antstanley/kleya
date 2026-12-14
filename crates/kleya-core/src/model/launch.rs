use crate::model::{
    instance::InstanceName,
    key::KeyName,
    market::{MarketKind, SpotType},
    tag::Tag,
    template::TemplateName,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub template: TemplateName,
    pub instance_name: InstanceName,
    pub instance_type_override: Option<String>,
    pub market_override: Option<MarketKind>,
    pub spot_type_override: Option<SpotType>,
    pub extra_tags: Vec<Tag>,
    pub key_name: KeyName,
}

#[derive(Debug, Clone)]
pub struct Deadline {
    pub timeout: Duration,
    pub poll_interval: Duration,
    pub cancel: Option<CancellationToken>,
}

/// Direct launch. Never carries SSH configuration or secret material.
#[derive(Clone)]
pub struct ServiceLaunch {
    pub nonce: String,
    pub enrollment: crate::remote::Enrollment,
    pub instance_name: InstanceName,
    pub ami_id: super::region::AmiId,
    pub instance_type: String,
    pub subnet_id: super::region::SubnetId,
    pub group: super::region::SecurityGroupId,
    pub market: MarketKind,
    pub spot_type: Option<SpotType>,
    pub user_data_base64: String,
}
impl ServiceLaunch {
    pub fn validate(&self) -> crate::Result<()> {
        if self.nonce.len() != 64
            || !self
                .nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            || (self.market == MarketKind::Spot) != self.spot_type.is_some()
            || self.instance_type.trim().is_empty()
            || self.user_data_base64.is_empty()
        {
            return Err(crate::Error::ConfigInvalid {
                reason: "invalid service launch parameters".into(),
            });
        }
        Ok(())
    }
}
