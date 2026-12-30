//! Notices when what hosts of a Space store for each other gets another shape.

#![allow(clippy::unwrap_used, clippy::panic)]

use serde::{
    de::{value::Error, DeserializeOwned, Error as _, Visitor},
    forward_to_deserialize_any, Deserializer,
};
use space_core::{
    merkle::SnapshotBundle,
    model::{
        AccessDetails, AccessLease, Blake3Digest, ChunkRef, ClaimRecord, ClaimState,
        CommitAttestation, CommitSigningCert, GitRefLock, GrantRole, HybridSignature,
        HybridSigningPublicKey, InodeEntry, InodePayload, KeyDelivery, LeaseMode, MemberRevocation,
        OpHeadRecord, PackletHeader, PackletIndexEntry, PeerPresence, QuarantineRecord,
        SealedCredentials, SealedEnvelope, SliceKind, SliceRoot, SnapshotHeader, SpaceAccess,
        SpaceFormat, SpaceGrant, SpaceManifest, StoreCopyWindow, VcsMode, WorkspaceLease,
    },
};

/// Digest of [`stored_shape`] for the current `SPACE_FORMAT`.
const SHAPE: &str = "41b9b9fe25aa14758006dbd770f5a714411aec4f278e763500c98172fe34d81f";

/// Fails every deserialization with the names that a derived type asks for.
struct Names;

impl<'de> Deserializer<'de> for Names {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Error> {
        Err(Error::custom("this type has no names of its own"))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Error> {
        Err(Error::custom(format!("{name}: {}", fields.join(" "))))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Error> {
        Err(Error::custom(format!("{name}: {}", variants.join(" | "))))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option
        unit unit_struct newtype_struct seq tuple tuple_struct map identifier ignored_any
    }
}

fn names<T: DeserializeOwned>() -> String {
    let Err(names) = T::deserialize(Names) else {
        panic!("a type without fields");
    };
    let names = names.to_string();
    assert!(names.contains(": "), "{names}");
    names
}

/// The payloads of a directory entry, whose fields depend on their kind.
fn payloads() -> String {
    let digest = Blake3Digest::hash(b"");
    let all = [
        InodePayload::Inline {
            data_b64: String::new(),
        },
        InodePayload::SingleChunk { blake3: digest },
        InodePayload::Chunked {
            manifest_blake3: digest,
        },
        InodePayload::Symlink { target: "t".into() },
        InodePayload::Dir {
            children_blake3: digest,
        },
    ];
    let names = all.map(|payload| {
        // Another one has to be added to the list above.
        match payload {
            InodePayload::Inline { .. }
            | InodePayload::SingleChunk { .. }
            | InodePayload::Chunked { .. }
            | InodePayload::Symlink { .. }
            | InodePayload::Dir { .. } => {}
        }
        let payload = serde_json::to_value(payload).unwrap();
        let fields: Vec<&str> = payload
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        format!("{} {}", payload["kind"].as_str().unwrap(), fields.join(" "))
    });
    format!("InodePayload: {}", names.join(" | "))
}

/// The names of the fields of every record and snapshot that a host stores for others.
fn stored_shape() -> String {
    let shape = [
        names::<SpaceManifest>(),
        names::<StoreCopyWindow>(),
        names::<SpaceFormat>(),
        names::<SpaceAccess>(),
        names::<AccessDetails>(),
        names::<AccessLease>(),
        names::<KeyDelivery>(),
        names::<MemberRevocation>(),
        names::<SpaceGrant>(),
        names::<GrantRole>(),
        names::<PeerPresence>(),
        names::<WorkspaceLease>(),
        names::<LeaseMode>(),
        names::<VcsMode>(),
        names::<SliceRoot>(),
        names::<SliceKind>(),
        names::<OpHeadRecord>(),
        names::<ClaimRecord>(),
        names::<ClaimState>(),
        names::<GitRefLock>(),
        names::<QuarantineRecord>(),
        names::<CommitSigningCert>(),
        names::<CommitAttestation>(),
        names::<SealedCredentials>(),
        names::<SnapshotHeader>(),
        names::<SnapshotBundle>(),
        names::<InodeEntry>(),
        payloads(),
        names::<ChunkRef>(),
        names::<PackletHeader>(),
        names::<PackletIndexEntry>(),
        names::<SealedEnvelope>(),
        names::<HybridSigningPublicKey>(),
        names::<HybridSignature>(),
    ];
    shape.join("\n")
}

#[test]
fn a_stored_record_changes_only_together_with_the_format() {
    let shape = stored_shape();
    let digest = Blake3Digest::hash(shape.as_bytes()).to_string();
    assert_eq!(
        digest, SHAPE,
        "\nWhat hosts store for each other has other fields than before:\n\n{shape}\n\n\
         What does a host without this change do with it? If it could lose, hide, damage or \
         wrongly publish something, raise `SPACE_FORMAT` in `crates/space-core/src/limits.rs` by \
         one and list the change there. \"Data that hosts share\" in \
         `.specs/development-guidelines.md` has the rule. Then put the new digest into this test.\n"
    );
}

#[test]
fn the_shape_has_the_fields_of_a_record() {
    let shape = stored_shape();
    let format = "\nSpaceFormat: space_id format signature\n";
    assert!(shape.contains(format), "{shape}");
    assert!(shape.contains("\nClaimState: held | released\n"), "{shape}");
    assert!(shape.contains("chunked kind manifest_blake3"), "{shape}");
}
