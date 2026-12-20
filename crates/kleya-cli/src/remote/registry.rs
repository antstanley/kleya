//! Scoped local trust records. No mutable names appear in identity paths.
use super::{
    failure, invalid, storage,
    trust::{Binding, State},
};
use iroh::EndpointId;
use kleya_core::{
    commands::service::{transport, Transport},
    model::instance::{InstanceId, InstanceState},
    ports::cloud_compute::CloudCompute,
    remote::Enrollment,
    Result,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub controller: EndpointId,
    pub nonce: String,
    pub enrollment: Enrollment,
    pub delivery_key: Option<String>,
    pub account: String,
    pub region: String,
}

pub struct Registry {
    pub root: PathBuf,
    pub account: String,
    pub region: String,
}

impl Registry {
    pub fn new(account: String, region: String) -> Result<Self> {
        Self::at(Self::root()?, account, region)
    }

    pub(super) fn at(root: PathBuf, account: String, region: String) -> Result<Self> {
        kleya_core::model::region::Region::new(&region)?;
        if account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid("invalid AWS account"));
        }
        Ok(Self {
            root,
            account,
            region,
        })
    }

    pub(super) fn root() -> Result<PathBuf> {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| failure("HOME is required for service trust"))?;
        let root = PathBuf::from(home).join(".config/kleya/remote");
        if !root.is_absolute() {
            return Err(invalid("HOME must be absolute"));
        }
        Ok(root)
    }

    fn scope(&self) -> PathBuf {
        self.root.join("aws").join(&self.account).join(&self.region)
    }
    #[must_use]
    pub fn path(&self, id: &InstanceId) -> PathBuf {
        self.scope().join(format!("{id}.json"))
    }
    fn journal(&self) -> PathBuf {
        self.scope().join("launch.json")
    }

    pub fn read(&self, id: &InstanceId) -> Result<Option<Binding>> {
        let binding = Binding::load(&self.path(id))?;
        if let Some(b) = &binding {
            if b.instance != id.as_str()
                || b.provider != "aws"
                || b.account != self.account
                || b.region != self.region
            {
                return Err(failure("trust record does not match the selected target"));
            }
        }
        Ok(binding)
    }

    pub fn begin(&self, pending: &Pending) -> Result<()> {
        storage::private_dir(&self.scope())?;
        if self.journal().try_exists()? {
            return Err(failure("unresolved launch journal"));
        }
        storage::atomic(
            &self.journal(),
            &serde_json::to_vec(pending).map_err(|_| failure("cannot journal launch"))?,
        )
    }

    pub fn finish(&self, id: &InstanceId, pending: &Pending) -> Result<Binding> {
        let binding = if let Some(prior) = self.read(id)? {
            if prior.controller != pending.controller || prior.nonce != pending.nonce {
                return Err(failure("recovered instance conflicts with local trust"));
            }
            prior
        } else {
            let b = Binding {
                provider: "aws".into(),
                account: self.account.clone(),
                region: self.region.clone(),
                instance: id.to_string(),
                controller: pending.controller,
                nonce: pending.nonce.clone(),
                service: None,
                service_pqc: None,
                pairing_key: None,
                enrollment: pending.enrollment,
                state: State::Pending,
                delivery_key: pending.delivery_key.clone(),
            };
            b.save(&self.path(id))?;
            b
        };
        remove(&self.journal())?;
        Ok(binding)
    }

    pub async fn reconcile(&self, cloud: &dyn CloudCompute, launching: bool) -> Result<()> {
        let Some(data) = storage::optional(&self.journal(), 65536)? else {
            return Ok(());
        };
        let pending: Pending =
            serde_json::from_slice(&data).map_err(|_| failure("invalid launch journal"))?;
        if pending.account != self.account || pending.region != self.region {
            return Err(failure("journal scope mismatch"));
        }
        super::trust::nonce_bytes(&pending.nonce)?;
        let instances = cloud.instances_by_launch_nonce(&pending.nonce).await?;
        let [instance] = instances.as_slice() else {
            return Err(kleya_core::Error::Io(std::io::Error::other(format!(
                "unresolved launch: no unique client token match. Inspect provider records. \
                 Once no instance from that launch exists, remove {}",
                self.journal().display()
            ))));
        };
        if transport(instance, false)? != Transport::Service {
            return Err(failure("unresolved launch transport"));
        }
        if instance.state == InstanceState::Terminated {
            remove(&self.journal())?;
            self.forget(&instance.id)?;
            return Ok(());
        }
        if !matches!(
            instance.state,
            InstanceState::Running | InstanceState::Pending | InstanceState::Stopped
        ) {
            return Err(failure("unresolved launch state"));
        }
        self.finish(&instance.id, &pending)?;
        eprintln!("recovered launch {}", instance.id);
        if launching {
            return Err(failure(
                "recovered an interrupted launch. No additional instance was created",
            ));
        }
        Ok(())
    }

    pub fn forget(&self, id: &InstanceId) -> Result<()> {
        if self.read(id)?.is_some() {
            remove(&self.path(id))?;
        }
        Ok(())
    }
    pub fn refused(&self) -> Result<()> {
        remove(&self.journal())
    }
}
fn remove(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}
