//! The part of an AWS account that a setup reads and changes, in memory.

use crate::buckets::Buckets;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};

pub const ACCOUNT: &str = "111122223333";
/// Entries on one page of a list.
const PAGE: usize = 2;

pub type Tags = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub id: String,
    pub region: String,
    pub tags: Tags,
    /// As KMS names it.
    pub state: &'static str,
    pub rotates: bool,
    pub spec: &'static str,
    /// Whether the operator may read its tags.
    pub readable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Role {
    pub tags: Tags,
    pub trust: String,
    pub policies: BTreeMap<String, String>,
    /// ARNs of managed policies.
    pub attached: Vec<String>,
}

/// An instance, or a spot request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub region: String,
    pub name: String,
    pub state: &'static str,
    /// The instance of a spot request.
    pub instance: String,
    /// Whether it has kleya's tag.
    pub managed: bool,
    /// ARN of the instance profile that an instance has now, or empty.
    pub profile: String,
}

/// A security group with the name `kleya-service`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub id: String,
    pub region: String,
    pub tags: Tags,
    /// For how many more calls something uses it.
    pub used: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    pub tags: Tags,
    pub roles: Vec<String>,
}

/// What happens to a call instead of an ordinary answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Nothing is done, and this error code is the answer.
    Refused(&'static str),
    /// It is done, but the connection ends before the answer.
    Lost,
}

/// A refusal, as the error code of the service.
pub type Reply = Result<Value, &'static str>;

#[derive(Debug, Default)]
pub struct World {
    pub keys: Vec<Key>,
    /// Region and ID of the key of `alias/kleya-enroll`.
    pub aliases: BTreeMap<String, String>,
    pub roles: BTreeMap<String, Role>,
    pub profiles: BTreeMap<String, Profile>,
    pub buckets: Buckets,
    pub instances: Vec<Node>,
    pub spot_requests: Vec<Node>,
    pub groups: Vec<Group>,
    /// What happens to the next calls of an action.
    pub faults: BTreeMap<&'static str, VecDeque<Option<Fault>>>,
    /// Name and parameters of each call.
    pub calls: Vec<(String, Value)>,
    pub unexpected: Vec<String>,
}

pub fn own_tags(region: &str) -> Tags {
    [
        ("kleya:managed", "true"),
        ("kleya:region", region),
        ("kleya:setup", "v1"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .into()
}

pub fn is_write(action: &str) -> bool {
    !["Get", "List", "Describe", "Head"]
        .iter()
        .any(|verb| action.starts_with(verb))
}

pub fn text<'a>(params: &'a Value, name: &str) -> &'a str {
    params[name].as_str().unwrap_or_default()
}

fn kms_tags(params: &Value) -> Tags {
    let tags = params["Tags"].as_array().cloned().unwrap_or_default();
    let pair = |tag: &Value| {
        let part = |name| text(tag, name).to_owned();
        (part("TagKey"), part("TagValue"))
    };
    tags.iter().map(pair).collect()
}

fn iam_tags(params: &Value) -> Tags {
    let part = |index: usize, name: &str| {
        let found = params[format!("Tags.member.{index}.{name}")].as_str();
        found.map(ToOwned::to_owned)
    };
    (1..)
        .map_while(|index| Some((part(index, "Key")?, part(index, "Value")?)))
        .collect()
}

fn shown_tags(tags: &Tags) -> Value {
    let tag = |(key, value): (&String, &String)| json!({"Key": key, "Value": value});
    tags.iter().map(tag).collect()
}

impl World {
    pub fn key(&mut self, id: &str) -> &mut Key {
        self.keys.iter_mut().find(|key| key.id == id).unwrap()
    }

    /// Add a key as KMS makes it, and return its ID.
    pub fn add_key(&mut self, region: &str, tags: Tags) -> String {
        let id = format!("key-{}", self.keys.len() + 1);
        self.keys.push(Key {
            id: id.clone(),
            region: region.into(),
            tags,
            state: "Enabled",
            rotates: false,
            spec: "SYMMETRIC_DEFAULT",
            readable: true,
        });
        id
    }

    pub fn writes(&self) -> Vec<String> {
        let names = self.calls.iter().map(|(action, _)| action.clone());
        names.filter(|action| is_write(action)).collect()
    }

    fn find_key(&mut self, region: &str, name: &str) -> Result<&mut Key, &'static str> {
        let id = match name.strip_prefix("alias/") {
            Some("kleya-enroll") => self.aliases.get(region).cloned(),
            Some(_) => None,
            None => Some(name.rsplit('/').next().unwrap_or(name).to_owned()),
        };
        let mut keys = self.keys.iter_mut();
        keys.find(|key| key.region == region && Some(&key.id) == id.as_ref())
            .ok_or("NotFoundException")
    }

    /// Answer one call, or make its fault happen.
    pub fn answer(&mut self, action: &str, region: &str, params: &Value) -> Result<Reply, Fault> {
        self.calls.push((action.to_owned(), params.clone()));
        let queue = self.faults.get_mut(action);
        let fault = queue.and_then(VecDeque::pop_front).flatten();
        if let Some(Fault::Refused(code)) = fault {
            return Ok(Err(code));
        }
        let reply = self.kms(action, region, params);
        let reply = reply.or_else(|| self.iam(action, params));
        let reply = reply.or_else(|| self.buckets.answer(action, region, params));
        let reply = reply.or_else(|| self.ec2(action, region, params));
        let reply = reply.or_else(|| launch(action));
        if fault == Some(Fault::Lost) {
            return Err(Fault::Lost);
        }
        Ok(reply.unwrap_or_else(|| {
            self.unexpected.push(format!("{action} {params}"));
            Err("UnexpectedCall")
        }))
    }

    fn kms(&mut self, action: &str, region: &str, params: &Value) -> Option<Reply> {
        let id = text(params, "KeyId").to_owned();
        Some(match action {
            "CreateKey" => {
                let id = self.add_key(region, kms_tags(params));
                self.find_key(region, &id).map(|key| described(key))
            }
            "DescribeKey" => self.find_key(region, &id).map(|key| described(key)),
            "ListKeys" => Ok(self.key_page(region, text(params, "Marker"))),
            "ListResourceTags" => self.find_key(region, &id).and_then(|key| {
                let tag =
                    |(key, value): (&String, &String)| json!({"TagKey": key, "TagValue": value});
                let tags: Value = key.tags.iter().map(tag).collect();
                let reply = json!({"Tags": tags, "Truncated": false});
                key.readable.then_some(reply).ok_or("AccessDeniedException")
            }),
            "GetKeyRotationStatus" => self
                .find_key(region, &id)
                .map(|key| json!({"KeyRotationEnabled": key.rotates})),
            "EnableKeyRotation" => self.find_key(region, &id).and_then(|key| match key.state {
                "Enabled" => {
                    key.rotates = true;
                    Ok(json!({}))
                }
                "Disabled" => Err("DisabledException"),
                _ => Err("KMSInvalidStateException"),
            }),
            "EnableKey" => self.find_key(region, &id).and_then(|key| {
                if key.state == "PendingDeletion" {
                    return Err("KMSInvalidStateException");
                }
                key.state = "Enabled";
                Ok(json!({}))
            }),
            "CancelKeyDeletion" => self.move_key(region, &id, "PendingDeletion", "Disabled"),
            "ScheduleKeyDeletion" => {
                assert_eq!(params["PendingWindowInDays"], 30);
                self.find_key(region, &id).and_then(|key| {
                    if !["Enabled", "Disabled"].contains(&key.state) {
                        return Err("KMSInvalidStateException");
                    }
                    key.state = "PendingDeletion";
                    Ok(json!({"KeyId": key.id}))
                })
            }
            "DeleteAlias" => {
                assert_eq!(params["AliasName"], "alias/kleya-enroll");
                let gone = self.aliases.remove(region);
                gone.map(|_| json!({})).ok_or("NotFoundException")
            }
            "CreateAlias" => self.create_alias(region, params),
            _ => return None,
        })
    }

    fn move_key(&mut self, region: &str, id: &str, from: &str, to: &'static str) -> Reply {
        let key = self.find_key(region, id)?;
        if key.state != from {
            return Err("KMSInvalidStateException");
        }
        key.state = to;
        Ok(json!({"KeyId": id}))
    }

    fn create_alias(&mut self, region: &str, params: &Value) -> Reply {
        assert_eq!(params["AliasName"], "alias/kleya-enroll");
        if self.aliases.contains_key(region) {
            return Err("AlreadyExistsException");
        }
        let key = self.find_key(region, text(params, "TargetKeyId"))?;
        if key.state == "PendingDeletion" {
            return Err("KMSInvalidStateException");
        }
        let id = key.id.clone();
        self.aliases.insert(region.into(), id);
        Ok(json!({}))
    }

    fn key_page(&self, region: &str, marker: &str) -> Value {
        let start = marker.parse().unwrap_or(0);
        let keys = self.keys.iter().filter(|key| key.region == region);
        let ids: Vec<_> = keys.map(|key| json!({"KeyId": key.id})).collect();
        let end = ids.len().min(start + PAGE);
        let mut page = json!({"Keys": ids[start..end], "Truncated": end < ids.len()});
        if end < ids.len() {
            page["NextMarker"] = json!(end.to_string());
        }
        page
    }

    fn iam(&mut self, action: &str, params: &Value) -> Option<Reply> {
        let role_name = text(params, "RoleName").to_owned();
        let profile_name = text(params, "InstanceProfileName").to_owned();
        let role = self.roles.get_mut(&role_name).ok_or("NoSuchEntity");
        let profile = self.profiles.get_mut(&profile_name).ok_or("NoSuchEntity");
        let policy = text(params, "PolicyDocument").to_owned();
        let policy_name = text(params, "PolicyName");
        Some(match action {
            "GetCallerIdentity" => Ok(json!({
                "Account": ACCOUNT,
                "Arn": format!("arn:aws:iam::{ACCOUNT}:user/operator"),
            })),
            "GetRole" => role.map(|role| json!({"Role": shown_role(&role_name, role)})),
            "GetRolePolicy" => role.and_then(|role| {
                let found = role.policies.get(policy_name).ok_or("NoSuchEntity")?;
                let document = encoded(found);
                Ok(json!({"RoleName": role_name, "PolicyName": policy_name,
                    "PolicyDocument": document}))
            }),
            "ListRolePolicies" => role.map(|role| {
                let names: Vec<_> = role.policies.keys().cloned().collect();
                page_of(&names, text(params, "Marker"))
            }),
            "GetInstanceProfile" => {
                profile.map(|found| json!({"InstanceProfile": shown_profile(&profile_name, found)}))
            }
            "CreateRole" if role.is_ok() => Err("EntityAlreadyExists"),
            "CreateRole" => {
                let made = Role {
                    tags: iam_tags(params),
                    trust: text(params, "AssumeRolePolicyDocument").into(),
                    ..Role::default()
                };
                let reply = json!({"Role": shown_role(&role_name, &made)});
                self.roles.insert(role_name, made);
                Ok(reply)
            }
            "UpdateAssumeRolePolicy" => role.map(|role| {
                role.trust = policy;
                json!({})
            }),
            "PutRolePolicy" => role.map(|role| {
                role.policies.insert(policy_name.into(), policy);
                json!({})
            }),
            "CreateInstanceProfile" if profile.is_ok() => Err("EntityAlreadyExists"),
            "CreateInstanceProfile" => {
                let made = Profile {
                    tags: iam_tags(params),
                    ..Profile::default()
                };
                let reply = json!({"InstanceProfile": shown_profile(&profile_name, &made)});
                self.profiles.insert(profile_name, made);
                Ok(reply)
            }
            "AddRoleToInstanceProfile" => role.and(profile).and_then(|profile| {
                if !profile.roles.is_empty() {
                    return Err("LimitExceeded");
                }
                profile.roles.push(role_name);
                Ok(json!({}))
            }),
            _ => return self.iam_teardown(action, &role_name, &profile_name, policy_name),
        })
    }

    /// What only a teardown asks IAM, which refuses to delete what something else refers to.
    fn iam_teardown(
        &mut self,
        action: &str,
        role: &str,
        profile: &str,
        policy: &str,
    ) -> Option<Reply> {
        let used = self
            .profiles
            .values()
            .any(|p| p.roles.iter().any(|r| r == role));
        let done = |gone: bool| {
            if gone {
                Ok(json!({}))
            } else {
                Err("NoSuchEntity")
            }
        };
        let found_role = self.roles.get_mut(role).ok_or("NoSuchEntity");
        let found_profile = self.profiles.get_mut(profile).ok_or("NoSuchEntity");
        Some(match action {
            "ListAttachedRolePolicies" => found_role.map(|role| {
                let one = |arn: &String| json!({"PolicyArn": arn, "PolicyName": "other"});
                let all: Value = role.attached.iter().map(one).collect();
                json!({"AttachedPolicies": all, "IsTruncated": false})
            }),
            "ListInstanceProfilesForRole" => found_role.map(|_| {
                let all = self.profiles.iter();
                let holds = all.filter(|(_, profile)| profile.roles.iter().any(|r| r == role));
                let all: Value = holds.map(|(n, p)| shown_profile(n, p)).collect();
                json!({"InstanceProfiles": all, "IsTruncated": false})
            }),
            "DeleteRolePolicy" => {
                found_role.and_then(|found| done(found.policies.remove(policy).is_some()))
            }
            "RemoveRoleFromInstanceProfile" => found_profile.and_then(|found| {
                let before = found.roles.len();
                found.roles.retain(|other| other != role);
                done(found.roles.len() < before)
            }),
            "DeleteInstanceProfile" => match found_profile {
                Ok(found) if !found.roles.is_empty() => Err("DeleteConflict"),
                _ => done(self.profiles.remove(profile).is_some()),
            },
            "DeleteRole" => match found_role {
                Ok(found) if used || !found.policies.is_empty() || !found.attached.is_empty() => {
                    Err("DeleteConflict")
                }
                _ => done(self.roles.remove(role).is_some()),
            },
            _ => return None,
        })
    }

    fn delete_group(&mut self, region: &str, id: &str) -> Reply {
        let mut all = self.groups.iter_mut();
        let group = all.find(|group| group.region == region && group.id == id);
        let group = group.ok_or("InvalidGroup.NotFound")?;
        if group.used > 0 {
            group.used -= 1;
            return Err("DependencyViolation");
        }
        self.groups.retain(|group| group.id != id);
        Ok("<return>true</return>".into())
    }

    fn ec2(&mut self, action: &str, region: &str, params: &Value) -> Option<Reply> {
        let filtered = |name: &str, value: &str| {
            assert_eq!(params["Filter.1.Name"], name, "{params}");
            assert_eq!(params["Filter.1.Value.1"], value, "{params}");
        };
        let named = |node: &Node| {
            let managed = if node.managed {
                "<item><key>kleya:managed</key><value>true</value></item>"
            } else {
                ""
            };
            let name = &node.name;
            format!("<tagSet><item><key>Name</key><value>{name}</value></item>{managed}</tagSet>")
        };
        let body = match action {
            "DescribeInstances" => {
                let wanted = text(params, "Filter.1.Value.1");
                let by_tag = params["Filter.1.Name"] == "tag:kleya:managed" && wanted == "true";
                let by_profile = params["Filter.1.Name"] == "iam-instance-profile.arn";
                assert!(by_tag || by_profile, "{params}");
                assert_eq!(params["MaxResults"], "1000", "{params}");
                let all = self.instances.iter().filter(|node| {
                    let found = if by_tag {
                        node.managed
                    } else {
                        node.profile == wanted
                    };
                    node.region == region && found
                });
                let all: Vec<_> = all.collect();
                let start = text(params, "NextToken").parse().unwrap_or(0);
                let end = all.len().min(start + PAGE);
                let token = if end < all.len() {
                    format!("<nextToken>{end}</nextToken>")
                } else {
                    String::new()
                };
                let one = |node: &Node| {
                    format!(
                        "<item><instancesSet><item><instanceId>{}</instanceId><instanceState>\
                         <name>{}</name></instanceState>{}</item></instancesSet></item>",
                        node.id,
                        node.state,
                        named(node)
                    )
                };
                let page: String = all[start..end].iter().copied().map(one).collect();
                format!("<reservationSet>{page}</reservationSet>{token}")
            }
            "DescribeSpotInstanceRequests" => {
                filtered("tag:kleya:managed", "true");
                let all = self.spot_requests.iter().filter(|r| r.region == region);
                let one = |request: &Node| {
                    format!(
                        "<item><spotInstanceRequestId>{}</spotInstanceRequestId><state>{}</state>\
                         <instanceId>{}</instanceId>{}</item>",
                        request.id,
                        request.state,
                        request.instance,
                        named(request)
                    )
                };
                let all: String = all.map(one).collect();
                format!("<spotInstanceRequestSet>{all}</spotInstanceRequestSet>")
            }
            "DescribeSecurityGroups" => {
                filtered("group-name", "kleya-service");
                let all = self.groups.iter().filter(|group| group.region == region);
                let one = |group: &Group| {
                    let tag = |(key, value): (&String, &String)| {
                        format!("<item><key>{key}</key><value>{value}</value></item>")
                    };
                    let tags: String = group.tags.iter().map(tag).collect();
                    format!(
                        "<item><groupId>{}</groupId><vpcId>vpc-1</vpcId><tagSet>{tags}</tagSet>\
                         </item>",
                        group.id
                    )
                };
                let all: String = all.map(one).collect();
                format!("<securityGroupInfo>{all}</securityGroupInfo>")
            }
            "DeleteSecurityGroup" => {
                return Some(self.delete_group(region, text(params, "GroupId")))
            }
            _ => return None,
        };
        Some(Ok(body.into()))
    }
}

/// A page of the names of policies, as IAM shows them.
fn page_of(names: &[String], marker: &str) -> Value {
    let start = marker.parse().unwrap_or(0);
    let end = names.len().min(start + PAGE);
    let mut page = json!({"PolicyNames": names[start..end], "IsTruncated": end < names.len()});
    if end < names.len() {
        page["Marker"] = json!(end.to_string());
    }
    page
}

/// The image and the subnet of a launch, which are all that a dry run asks EC2 for.
fn launch(action: &str) -> Option<Reply> {
    let body = match action {
        "DescribeImages" => {
            "<imagesSet><item><imageId>ami-0123456789abcdef0</imageId>\
             <rootDeviceName>/dev/xvda</rootDeviceName><blockDeviceMapping><item>\
             <deviceName>/dev/xvda</deviceName><ebs><volumeSize>8</volumeSize>\
             <volumeType>gp3</volumeType></ebs></item></blockDeviceMapping></item></imagesSet>"
        }
        "DescribeSubnets" => {
            "<subnetSet><item><subnetId>subnet-0123456789abcdef0</subnetId>\
             <vpcId>vpc-0123456789abcdef0</vpcId><availabilityZone>eu-west-1b\
             </availabilityZone></item></subnetSet>"
        }
        _ => return None,
    };
    Some(Ok(body.into()))
}

fn described(key: &Key) -> Value {
    json!({"KeyMetadata": {
        "KeyId": key.id,
        "Arn": key_arn(&key.region, &key.id),
        "KeyState": key.state,
        "Enabled": key.state == "Enabled",
        "KeySpec": key.spec,
        "KeyUsage": "ENCRYPT_DECRYPT",
        "KeyManager": "CUSTOMER",
        "Origin": "AWS_KMS",
        "CreationDate": 1_700_000_000,
    }})
}

pub fn key_arn(region: &str, id: &str) -> String {
    format!("arn:aws:kms:{region}:{ACCOUNT}:key/{id}")
}

/// Percent-encoded, as IAM returns policies.
fn encoded(policy: &str) -> String {
    form_urlencoded::byte_serialize(policy.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

fn shown_role(name: &str, role: &Role) -> Value {
    json!({
        "RoleName": name,
        "RoleId": "AROATEST",
        "Path": "/",
        "Arn": format!("arn:aws:iam::{ACCOUNT}:role/{name}"),
        "CreateDate": "2026-01-01T00:00:00Z",
        "AssumeRolePolicyDocument": encoded(&role.trust),
        "Tags": shown_tags(&role.tags),
    })
}

fn shown_profile(name: &str, profile: &Profile) -> Value {
    let role = |role: &String| shown_role(role, &Role::default());
    json!({
        "InstanceProfileName": name,
        "InstanceProfileId": "AIPATEST",
        "Path": "/",
        "Arn": format!("arn:aws:iam::{ACCOUNT}:instance-profile/{name}"),
        "CreateDate": "2026-01-01T00:00:00Z",
        "Roles": profile.roles.iter().map(role).collect::<Value>(),
        "Tags": shown_tags(&profile.tags),
    })
}
