//! The access of one Node to one Space, for `kleya node revoke`.
//!
//! "Node revocation" in `cli/specs/01-command-tree.md` specifies when it is looked for and ended.

use super::{
    access::{Change, Command, Nodes},
    owner::{Owner, Query},
};
use crate::output::Results;
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    access::AccessReading,
    model::{IrohEndpointId, SpaceName, UndeliveredMember, UndeliveredReason},
};
use std::{io, time::Duration};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// What a Space's store says about a Node.
pub(crate) enum NodeAccess {
    /// A live member, as `kleya space members` lists it.
    Member(Box<NodeMember>),
    /// Not listed. It can still hold a grant that has not expired.
    NotListed,
}

/// A Node that has access to a Space, and all that is needed to end it.
pub(crate) struct NodeMember {
    owner: Owner,
    nodes: Nodes,
    endpoint: IrohEndpointId,
}

impl NodeMember {
    /// Do what `kleya space revoke <space> --node <handle>` does after a yes, without
    /// `--allow-undelivered` and for at most `limit`. The Node need not be listed any more: the
    /// yes was for this Space, and a Node that has unmounted it still holds its grant.
    pub(crate) async fn revoke(
        self,
        cfg: &ParsedConfig,
        results: Results,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<Change> {
        let mut command = Command::new(cfg, self.owner, self.nodes, Some(self.endpoint));
        command.results = results;
        command.run_within(limit, cancel).await
    }
}

/// Look for the Node at `endpoint` among the members of `space`.
///
/// Fails if a record that cannot be read may be the Node's. Access records in conflict do not
/// matter: a revocation ends the conflict.
pub(crate) async fn find_node(
    cfg: &ParsedConfig,
    space: &SpaceName,
    endpoint: IrohEndpointId,
    cancel: &CancellationToken,
) -> Result<NodeAccess> {
    let mut owner = open_owner(cfg, space).await?;
    let nodes = Nodes::load()?;
    let query = Query {
        with_members: true,
        revoked: None,
    };
    let (_, reading) = owner.read(query, Some(cancel)).await?;
    if !is_member(&reading, &endpoint)? {
        return Ok(NodeAccess::NotListed);
    }
    Ok(NodeAccess::Member(Box::new(NodeMember {
        owner,
        nodes,
        endpoint,
    })))
}

/// Unlock the root key in a thread of its own. A key store can wait for its user, and the
/// caller must be able to give up.
async fn open_owner(cfg: &ParsedConfig, space: &SpaceName) -> Result<Owner> {
    let (sender, opened) = oneshot::channel();
    let (cfg, space) = (cfg.clone(), space.clone());
    std::thread::spawn(move || {
        let _ = sender.send(Owner::open(&cfg, space.as_str()));
    });
    let ended = |_| Error::Io(io::Error::other("the root key could not be unlocked"));
    opened.await.map_err(ended)?
}

fn is_member(reading: &AccessReading, endpoint: &IrohEndpointId) -> Result<bool> {
    if reading.members.iter().any(|m| m.endpoint_id == *endpoint) {
        return Ok(true);
    }
    let unknown = |reason: String| Err(Error::ConfigInvalid { reason });
    let may_be_it = |left: &&UndeliveredMember| {
        let is_open = matches!(
            left.reason,
            UndeliveredReason::Unreadable | UndeliveredReason::UnknownKey
        );
        is_open && left.endpoint_id.is_none_or(|id| id == *endpoint)
    };
    if let Some(left) = reading.undelivered.iter().find(may_be_it) {
        let (reason, key) = (left.reason.as_str(), &left.key);
        return unknown(format!(
            "a record that may be the Node's cannot be read: {reason} at '{key}'"
        ));
    }
    let (members, total) = (reading.members.len(), reading.members_total);
    if members != total || reading.undelivered.len() != reading.undelivered_total {
        return unknown(format!(
            "the Node is not among the {members} members that can be listed, of {total}"
        ));
    }
    Ok(false)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use space_core::model::{AccessMember, GrantRole, KeyId};

    fn id(byte: u8) -> IrohEndpointId {
        IrohEndpointId::from_bytes([byte; 32])
    }

    fn member(byte: u8) -> AccessMember {
        AccessMember {
            endpoint_id: id(byte),
            member_keys_digest: None,
            mlkem768_encaps_key_b64: None,
            role: GrantRole::Writer,
            workspaces: vec![],
            expires_at: 1,
            key_id: KeyId::FIRST,
        }
    }

    fn reading(members: &[u8], left: &[(Option<u8>, UndeliveredReason)]) -> AccessReading {
        let left = left.iter().map(|(member, reason)| UndeliveredMember {
            key: "peers/x.sealed".into(),
            endpoint_id: member.map(id),
            reason: *reason,
        });
        AccessReading {
            records: vec![],
            etag: None,
            store_time: 1,
            members: members.iter().copied().map(member).collect(),
            members_total: members.len(),
            undelivered_total: left.len(),
            undelivered: left.collect(),
            leases: vec![],
        }
    }

    #[test]
    fn a_node_is_absent_only_if_nothing_unread_can_be_its_own() {
        use UndeliveredReason::{NoPresence, UnknownKey, Unreadable};
        let found = |reading: &AccessReading| is_member(reading, &id(1)).ok();
        assert_eq!(found(&reading(&[], &[])), Some(false));
        assert_eq!(found(&reading(&[2, 1], &[])), Some(true));
        assert_eq!(found(&reading(&[1], &[(None, Unreadable)])), Some(true));
        for reason in [Unreadable, UnknownKey] {
            assert_eq!(found(&reading(&[2], &[(None, reason)])), None);
            assert_eq!(found(&reading(&[2], &[(Some(1), reason)])), None);
            assert_eq!(found(&reading(&[2], &[(Some(3), reason)])), Some(false));
        }
        // It holds a workspace, and is named as a member too.
        assert_eq!(found(&reading(&[2], &[(Some(2), NoPresence)])), Some(false));
    }

    #[test]
    fn a_list_that_is_cut_short_does_not_show_that_a_node_is_absent() {
        let mut long = reading(&[2, 3], &[]);
        long.members_total += 1;
        let err = is_member(&long, &id(1)).unwrap_err().to_string();
        assert!(err.contains("not among the 2 members"), "{err}");
        assert!(is_member(&long, &id(3)).unwrap());
        let mut left = reading(&[2], &[]);
        left.undelivered_total += 1;
        assert!(is_member(&left, &id(1)).is_err());
    }
}
