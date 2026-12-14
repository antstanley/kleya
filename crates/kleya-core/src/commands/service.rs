//! Routing and keyless launch planning. No SSH dependency is required.
use crate::{
    model::{
        instance::{Instance, InstanceFilter, InstanceId, InstanceName},
        key::KeyName,
        market::{MarketKind, SpotType},
        region::AmiId,
        tag::{KLEYA_TAG_KEY, KLEYA_TAG_MANAGED, KLEYA_TAG_TEMPLATE, KLEYA_TAG_TRANSPORT},
        template::TemplateName,
    },
    ports::{cloud_compute::CloudCompute, id_gen::IdGen},
    Error, ParsedConfig, Result,
};

fn invalid() -> Error {
    Error::ConfigInvalid {
        reason: "missing, invalid or conflicting instance transport evidence".into(),
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    Service,
    Ssh,
}

fn tag<'a>(instance: &'a Instance, key: &str) -> Result<Option<&'a str>> {
    let mut values = instance.tags.iter().filter(|t| t.key() == key);
    let value = values.next().map(crate::model::tag::Tag::value);
    if values.next().is_some() || value == Some("") {
        return Err(invalid());
    }
    Ok(value)
}

pub fn transport(instance: &Instance, bound: bool) -> Result<Transport> {
    let managed = tag(instance, KLEYA_TAG_MANAGED)? == Some("true");
    let key = tag(instance, KLEYA_TAG_KEY)?
        .map(KeyName::new)
        .transpose()?;
    let template = tag(instance, KLEYA_TAG_TEMPLATE)?
        .map(TemplateName::new)
        .transpose()?;
    match tag(instance, KLEYA_TAG_TRANSPORT)? {
        Some("iroh") if !managed => Err(Error::UnmanagedInstance {
            instance: instance.id.clone(),
        }),
        Some("iroh") if key.is_none() && template.is_none() => Ok(Transport::Service),
        None if !bound && (key.is_some() || managed && template.is_some()) => Ok(Transport::Ssh),
        _ => Err(invalid()),
    }
}

pub async fn resolve(
    compute: &dyn CloudCompute,
    handle: &str,
    explicit: Option<&str>,
    region: &str,
) -> Result<Instance> {
    let id = if let Some(id) = explicit.or_else(|| handle.starts_with("i-").then_some(handle)) {
        InstanceId::new(id)?
    } else {
        let mut candidates = compute
            .instance_list(&InstanceFilter {
                name: Some(handle.into()),
                managed_only: true,
                states: vec![],
            })
            .await?;
        match candidates.len() {
            0 => {
                return Err(Error::InstanceNotFound {
                    name: handle.into(),
                    region: region.into(),
                })
            }
            1 => candidates.swap_remove(0).id,
            _ => {
                return Err(Error::AmbiguousHandle {
                    name: handle.into(),
                    candidates: candidates.into_iter().map(|i| i.id).collect(),
                })
            }
        }
    };
    // Re-read the selected record so lossy list mapping cannot erase invalid evidence.
    let selected = compute.instance_describe(&id).await?;
    if selected.id != id {
        return Err(invalid());
    }
    Ok(selected)
}

pub struct Plan {
    pub name: InstanceName,
    pub ami: AmiId,
    pub instance_type: String,
    pub market: MarketKind,
    pub spot: Option<SpotType>,
}

pub async fn plan(
    compute: &dyn CloudCompute,
    config: &ParsedConfig,
    id: &dyn IdGen,
    name: Option<&str>,
    kind: Option<&str>,
    market: Option<MarketKind>,
) -> Result<Plan> {
    let name = InstanceName::new(name.map_or_else(|| id.name(), str::to_owned))?;
    let instance_type = kind.unwrap_or(&config.default_instance_type).to_owned();
    if instance_type.is_empty()
        || !instance_type
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
    {
        return Err(Error::ConfigInvalid {
            reason: "invalid instance type".into(),
        });
    }
    let market = market.unwrap_or(config.default_market);
    let spot = (market == MarketKind::Spot).then_some(config.default_spot_type);
    let ami = compute.resolve_ami_alias(&config.default_ami_alias).await?;
    Ok(Plan {
        name,
        ami,
        instance_type,
        market,
        spot,
    })
}
