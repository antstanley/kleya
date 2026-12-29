//! How an instance is bought: on demand, or with a spot request.

use crate::{config::AwsProviderConfig, AwsPluginError, Result};
use aws_sdk_ec2::types as e;
use kleya_core::model::market::{MarketKind, SpotType};

/// The market of one launch, with the kind of spot request where there is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purchase {
    /// At the on-demand price.
    OnDemand,
    /// Through a spot request.
    Spot(SpotType),
}

impl Purchase {
    /// Settle the market of a launch from its own choice and the configuration.
    ///
    /// `--market on-demand` sets the configured `spot_type` aside for one launch, as it does with
    /// the configured `market`.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if the configuration itself combines
    /// `on-demand` with a `spot_type` and the launch does not choose `spot`.
    pub fn resolve(chosen: Option<MarketKind>, cfg: &AwsProviderConfig) -> Result<Self> {
        match chosen.unwrap_or(cfg.market) {
            MarketKind::Spot => Ok(Self::Spot(cfg.spot_type.unwrap_or(SpotType::OneTime))),
            MarketKind::OnDemand
                if cfg.market == MarketKind::OnDemand && cfg.spot_type.is_some() =>
            {
                Err(AwsPluginError::ConfigInvalid(
                    "spot_type has no meaning with market = \"on-demand\": remove spot_type from \
                     [providers.aws], or set market = \"spot\""
                        .into(),
                ))
            }
            MarketKind::OnDemand => Ok(Self::OnDemand),
        }
    }

    /// The name of the market, as `--market` takes it.
    #[must_use]
    pub const fn market(self) -> &'static str {
        match self {
            Self::OnDemand => "on-demand",
            Self::Spot(_) => "spot",
        }
    }

    /// What EC2 does when the instance shuts itself down.
    ///
    /// Terminating leaves no volume behind. A persistent spot request would answer it with a new
    /// instance, so there the instance is only stopped.
    pub(crate) const fn shutdown_behavior(self) -> e::ShutdownBehavior {
        match self {
            Self::OnDemand | Self::Spot(SpotType::OneTime) => e::ShutdownBehavior::Terminate,
            Self::Spot(SpotType::Persistent) => e::ShutdownBehavior::Stop,
        }
    }

    /// The market options of `RunInstances`. On demand has none.
    pub(crate) fn market_options(self) -> Option<e::InstanceMarketOptionsRequest> {
        let Self::Spot(kind) = self else {
            return None;
        };
        let options = match kind {
            SpotType::Persistent => e::SpotMarketOptions::builder()
                .spot_instance_type(e::SpotInstanceType::Persistent)
                .instance_interruption_behavior(e::InstanceInterruptionBehavior::Stop),
            SpotType::OneTime => {
                e::SpotMarketOptions::builder().spot_instance_type(e::SpotInstanceType::OneTime)
            }
        };
        let market = e::InstanceMarketOptionsRequest::builder()
            .market_type(e::MarketType::Spot)
            .spot_options(options.build());
        Some(market.build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(market: MarketKind, spot_type: Option<SpotType>) -> AwsProviderConfig {
        AwsProviderConfig {
            market,
            spot_type,
            ..AwsProviderConfig::default()
        }
    }

    #[test]
    fn the_launch_chooses_before_the_configuration() {
        use MarketKind::{OnDemand, Spot};
        use SpotType::{OneTime, Persistent};
        for (chosen, market, kind, expected) in [
            (None, Spot, None, Purchase::Spot(OneTime)),
            (None, Spot, Some(Persistent), Purchase::Spot(Persistent)),
            (None, OnDemand, None, Purchase::OnDemand),
            (Some(OnDemand), Spot, Some(OneTime), Purchase::OnDemand),
            (Some(OnDemand), Spot, Some(Persistent), Purchase::OnDemand),
            (Some(Spot), OnDemand, None, Purchase::Spot(OneTime)),
            (
                Some(Spot),
                OnDemand,
                Some(Persistent),
                Purchase::Spot(Persistent),
            ),
        ] {
            let purchase = Purchase::resolve(chosen, &configured(market, kind)).unwrap();
            assert_eq!(purchase, expected, "{chosen:?} {market:?} {kind:?}");
        }
    }

    #[test]
    fn a_configuration_with_on_demand_and_a_spot_type_is_refused() {
        for kind in [SpotType::OneTime, SpotType::Persistent] {
            let cfg = configured(MarketKind::OnDemand, Some(kind));
            for chosen in [None, Some(MarketKind::OnDemand)] {
                let err = Purchase::resolve(chosen, &cfg).unwrap_err();
                assert_eq!(err.code(), node_core::ProviderErrorCode::ConfigInvalid);
                assert!(err.to_string().contains("spot_type"), "{err}");
            }
        }
    }
}
