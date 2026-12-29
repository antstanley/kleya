//! S3, as far as a setup and a teardown use it. Settings are kept as the XML that was written.

use crate::world::{text, Reply, Tags, ACCOUNT};
use aws_smithy_runtime_api::{
    client::orchestrator::{HttpRequest, HttpResponse},
    http::StatusCode,
};
use aws_smithy_types::body::SdkBody;
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt::Write as _};

/// Setting of a lifecycle as a whole, which S3 answers and takes in this header.
const MINIMUM_HEADER: &str = "x-amz-transition-default-minimum-object-size";
/// A value that is not the default.
pub const MINIMUM: &str = "varies_by_storage_class";

/// Settings of a bucket: the word in the query, the name in actions, and the error without one.
const SETTINGS: [(&str, &str, &str); 7] = [
    ("tagging", "BucketTagging", "NoSuchTagSet"),
    (
        "publicAccessBlock",
        "PublicAccessBlock",
        "NoSuchPublicAccessBlockConfiguration",
    ),
    (
        "ownershipControls",
        "BucketOwnershipControls",
        "OwnershipControlsNotFoundError",
    ),
    ("policy", "BucketPolicy", "NoSuchBucketPolicy"),
    (
        "encryption",
        "BucketEncryption",
        "ServerSideEncryptionConfigurationNotFoundError",
    ),
    ("versioning", "BucketVersioning", ""),
    (
        "lifecycle",
        "BucketLifecycleConfiguration",
        "NoSuchLifecycleConfiguration",
    ),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bucket {
    pub owner: String,
    pub region: String,
    /// What was written last for each setting, by its word in the query.
    pub settings: BTreeMap<&'static str, String>,
    /// The entries of the lists of versions and of uploads, as XML.
    pub versions: String,
    pub uploads: String,
}

#[derive(Debug, Default)]
pub struct Buckets {
    pub all: BTreeMap<String, Bucket>,
}

pub fn tagging(tags: &Tags) -> String {
    let mut all = String::new();
    for (key, value) in tags {
        write!(all, "<Tag><Key>{key}</Key><Value>{value}</Value></Tag>").unwrap();
    }
    format!("<Tagging><TagSet>{all}</TagSet></Tagging>")
}

impl Bucket {
    /// A bucket as S3 makes it: private and encrypted, without versions.
    pub fn new(owner: &str, region: &str) -> Self {
        let blocks = [
            "BlockPublicAcls",
            "IgnorePublicAcls",
            "BlockPublicPolicy",
            "RestrictPublicBuckets",
        ]
        .map(|name| format!("<{name}>true</{name}>"))
        .concat();
        let settings = [
            (
                "publicAccessBlock",
                format!(
                    "<PublicAccessBlockConfiguration>{blocks}</PublicAccessBlockConfiguration>"
                ),
            ),
            (
                "ownershipControls",
                "<OwnershipControls><Rule><ObjectOwnership>BucketOwnerEnforced</ObjectOwnership>\
                 </Rule></OwnershipControls>"
                    .into(),
            ),
            (
                "encryption",
                "<ServerSideEncryptionConfiguration><Rule><ApplyServerSideEncryptionByDefault>\
                 <SSEAlgorithm>AES256</SSEAlgorithm></ApplyServerSideEncryptionByDefault>\
                 <BlockedEncryptionTypes><EncryptionType>SSE-C</EncryptionType>\
                 </BlockedEncryptionTypes></Rule></ServerSideEncryptionConfiguration>"
                    .into(),
            ),
        ];
        Self {
            owner: owner.into(),
            region: region.into(),
            settings: settings.into(),
            ..Self::default()
        }
    }
}

/// The text between the first `<name>` and its end.
pub fn inner<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    rest.split_once(&format!("</{name}>")).map(|(text, _)| text)
}

impl Buckets {
    pub fn region_of(&self, name: &str) -> Option<String> {
        self.all.get(name).map(|bucket| bucket.region.clone())
    }

    pub fn answer(&mut self, action: &str, region: &str, params: &Value) -> Option<Reply> {
        if !action.contains("Bucket") && !action.ends_with("PublicAccessBlock") {
            return None;
        }
        if action == "CreateBucket" {
            return Some(self.create(region, params));
        }
        // Without this header, a call could reach the bucket of somebody else.
        let owner = params["Owner"].as_str()?;
        let Some(bucket) = self.all.get_mut(text(params, "Bucket")) else {
            return Some(Err("NoSuchBucket"));
        };
        if bucket.owner != owner {
            return Some(Err("AccessDenied"));
        }
        if bucket.region != region {
            return Some(Err("PermanentRedirect"));
        }
        if action == "HeadBucket" {
            return Some(Ok("".into()));
        }
        let list = |root: &str, entries: &str| format!("<{root}>{entries}</{root}>").into();
        match action {
            "ListBucketVersions" => return Some(Ok(list("ListVersionsResult", &bucket.versions))),
            "ListBucketMultipartUploads" => {
                return Some(Ok(list("ListMultipartUploadsResult", &bucket.uploads)))
            }
            "DeleteBucket" if !bucket.versions.is_empty() => return Some(Err("BucketNotEmpty")),
            "DeleteBucket" => {
                self.all.remove(text(params, "Bucket"));
                return Some(Ok("".into()));
            }
            _ => {}
        }
        let (verb, rest) = action.split_at(3);
        let named = |(_, name, _): &&(_, &str, _)| *name == rest;
        let (word, _, absent) = *SETTINGS.iter().find(named)?;
        Some(match verb {
            "Put" => {
                bucket.settings.insert(word, text(params, "Body").into());
                Ok("".into())
            }
            _ => match bucket.settings.get(word) {
                Some(found) => Ok(found.clone().into()),
                None if absent.is_empty() => Ok("<VersioningConfiguration/>".into()),
                None => Err(absent),
            },
        })
    }

    fn create(&mut self, region: &str, params: &Value) -> Reply {
        let (name, body) = (text(params, "Bucket"), text(params, "Body"));
        let lies = inner(body, "LocationConstraint").unwrap_or("us-east-1");
        assert_eq!(lies, region, "the endpoint of the region of the bucket");
        assert!(!body.contains("<LocationConstraint>us-east-1<"), "{body}");
        assert_eq!(params["Ownership"], "BucketOwnerEnforced");
        match self.all.get(name) {
            Some(bucket) if bucket.owner != ACCOUNT => return Err("BucketAlreadyExists"),
            // For the sake of old programs.
            Some(bucket) if bucket.region == region && region == "us-east-1" => {
                return Ok("".into());
            }
            Some(_) => return Err("BucketAlreadyOwnedByYou"),
            None => {}
        }
        let mut bucket = Bucket::new(ACCOUNT, region);
        if let Some(tags) = inner(body, "Tags") {
            let tags = format!("<Tagging><TagSet>{tags}</TagSet></Tagging>");
            bucket.settings.insert("tagging", tags);
        }
        self.all.insert(name.into(), bucket);
        Ok("".into())
    }
}

/// Name, region and parameters of a request to S3, or `None` if it is for another service.
pub fn request(request: &HttpRequest) -> Option<(String, String, Value)> {
    let uri = request.uri().trim_start_matches("https://");
    let (host, target) = uri.split_once('/').unwrap_or((uri, ""));
    let host = host.strip_suffix(".amazonaws.com")?;
    // https://<bucket>.s3.<region>.amazonaws.com/?<query>
    let (bucket, region) = host.split_once(".s3.")?;
    let query = target.split_once('?').map_or("", |(_, query)| query);
    let words: Vec<_> = query
        .split('&')
        .map(|part| part.split('=').next())
        .collect();
    let setting = SETTINGS
        .iter()
        .find(|(word, _, _)| words.contains(&Some(word)));
    let action = match (request.method(), setting) {
        ("HEAD", None) => "HeadBucket".into(),
        ("DELETE", None) if query.is_empty() || query == "x-id=DeleteBucket" => {
            "DeleteBucket".into()
        }
        ("GET", None) if words.contains(&Some("versions")) => "ListBucketVersions".into(),
        ("GET", None) if words.contains(&Some("uploads")) => "ListBucketMultipartUploads".into(),
        ("PUT", None) if target.trim_start_matches('/').is_empty() => "CreateBucket".into(),
        ("GET", Some((_, name, _))) => format!("Get{name}"),
        ("PUT", Some((_, name, _))) => format!("Put{name}"),
        (method, _) => format!("{method} Bucket {target}"),
    };
    let header = |name| request.headers().get(name);
    let body = request.body().bytes().unwrap_or_default();
    let mut params = json!({"Bucket": bucket});
    for (name, value) in [
        ("Owner", header("x-amz-expected-bucket-owner")),
        ("Ownership", header("x-amz-object-ownership")),
        ("Minimum", header(MINIMUM_HEADER)),
        ("Body", Some(std::str::from_utf8(body).unwrap())),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            params[name] = value.into();
        }
    }
    Some((action, region.to_owned(), params))
}

/// The answer of S3 about a bucket that `lies` in a region.
pub fn response(action: &str, reply: &Reply, lies: Option<&str>) -> HttpResponse {
    let (status, body) = match reply {
        Ok(body) => (200, body.as_str().unwrap_or_default().to_owned()),
        Err(code) => {
            let status = match *code {
                "AccessDenied" => 403,
                "PermanentRedirect" => 301,
                "OperationAborted"
                | "BucketNotEmpty"
                | "BucketAlreadyExists"
                | "BucketAlreadyOwnedByYou" => 409,
                "InternalError" => 500,
                "ExpiredToken" => 400,
                _ => 404,
            };
            let message = "<Message>refused by the test</Message>";
            (
                status,
                format!("<Error><Code>{code}</Code>{message}</Error>"),
            )
        }
    };
    // An answer to HEAD has no body, so its status is all that there is.
    let body = if action == "HeadBucket" {
        String::new()
    } else {
        body
    };
    let status = StatusCode::try_from(status).unwrap();
    let mut response = HttpResponse::new(status, SdkBody::from(body));
    if action == "GetBucketLifecycleConfiguration" && reply.is_ok() {
        response.headers_mut().insert(MINIMUM_HEADER, MINIMUM);
    }
    if let Some(region) = lies {
        let headers = response.headers_mut();
        headers.insert("x-amz-bucket-region", region.to_owned());
    }
    response
}
