//! An EC2 endpoint in memory that answers a fixed list of calls and refuses every other one.

use aws_config::SdkConfig;
use aws_sdk_ec2::config::{
    retry::RetryConfig, BehaviorVersion, Credentials, Region, SharedCredentialsProvider,
};
use aws_smithy_runtime_api::{
    client::{
        http::{
            http_client_fn, HttpConnector, HttpConnectorFuture, SharedHttpClient,
            SharedHttpConnector,
        },
        orchestrator::{HttpRequest, HttpResponse},
        result::ConnectorError,
    },
    http::StatusCode,
};
use aws_smithy_types::body::SdkBody;
use aws_types::service_config::{LoadServiceConfig, ServiceConfigKey};
use kleya_node_aws::{
    backend::ComputeBackend,
    config::AwsProviderConfig,
    ec2::{AwsEc2Provider, Ec2Backend},
    identity::Identity,
    setup::{Place, Setup},
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

const ACCOUNT: &str = "000000000000";
const REGION: &str = "eu-west-1";
/// Where [`FakeEc2::provider`] works.
pub const SCOPE: &str = "000000000000/eu-west-1";

fn config() -> AwsProviderConfig {
    AwsProviderConfig {
        region: REGION.into(),
        ..AwsProviderConfig::default()
    }
}

/// The parameters of one request.
pub type Call = BTreeMap<String, String>;

/// How the endpoint answers one call.
#[derive(Debug, Clone)]
pub enum Answer {
    Reply(String),
    Refusal(u16, &'static str),
    /// A refusal with status 400, a code and a message.
    Because(&'static str, &'static str),
    /// The value of a parameter of SSM, which answers in JSON.
    Parameter(&'static str),
    /// The connection ends after the request was sent.
    Lost,
}

#[derive(Debug, Default)]
struct State {
    script: VecDeque<(&'static str, Answer)>,
    calls: Vec<Call>,
    unexpected: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FakeEc2(Arc<Mutex<State>>);

impl FakeEc2 {
    pub fn answering(script: Vec<(&'static str, Answer)>) -> Self {
        let state = State {
            script: script.into(),
            ..State::default()
        };
        Self(Arc::new(Mutex::new(state)))
    }

    fn sdk(&self) -> SdkConfig {
        let connector = SharedHttpConnector::new(self.clone());
        let http: SharedHttpClient = http_client_fn(move |_, _| connector.clone());
        let keys = Credentials::new("test", "test", None, None, "test");
        SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(REGION))
            .credentials_provider(SharedCredentialsProvider::new(keys))
            .retry_config(RetryConfig::disabled())
            .http_client(http)
            .build()
    }

    /// The provider after AWS has named the account.
    pub fn provider(&self) -> AwsEc2Provider {
        let sdk = self.sdk();
        let identity = Identity {
            account: ACCOUNT.into(),
            partition: "aws".into(),
            arn: String::new(),
        };
        let place = Place::of(&identity, REGION, None);
        AwsEc2Provider {
            ec2: aws_sdk_ec2::Client::new(&sdk),
            ssm: aws_sdk_ssm::Client::new(&sdk),
            region: REGION.into(),
            scope: place.scope(),
            setup: Some(Setup::new(&sdk, place)),
            is_aws: true,
        }
    }

    /// The provider as a command of `kleya` gets it, which asks AWS for the account first.
    pub async fn connected(&self) -> AwsEc2Provider {
        Self::connect(self.sdk()).await
    }

    /// The backend behind its trait, as the plugin uses it.
    pub fn backend(&self) -> Box<dyn ComputeBackend> {
        Box::new(Ec2Backend::new(self.sdk(), config()))
    }

    /// The same if the endpoint of `service` alone, or of all with `None`, is not that of AWS.
    pub async fn redirected(&self, service: Option<&'static str>) -> AwsEc2Provider {
        Self::connect(self.redirected_sdk(service)).await
    }

    /// [`Self::backend`] with the endpoint of [`Self::redirected`].
    pub fn redirected_backend(&self, service: Option<&'static str>) -> Box<dyn ComputeBackend> {
        Box::new(Ec2Backend::new(self.redirected_sdk(service), config()))
    }

    fn redirected_sdk(&self, service: Option<&'static str>) -> SdkConfig {
        const EMULATOR: &str = "http://localhost:4566";
        let sdk = self.sdk().into_builder();
        let sdk = match service {
            Some(service) => sdk.service_config(Redirected(service, EMULATOR)),
            None => sdk.endpoint_url(EMULATOR),
        };
        sdk.build()
    }

    async fn connect(sdk: SdkConfig) -> AwsEc2Provider {
        AwsEc2Provider::connect(&sdk, &config()).await.unwrap()
    }

    /// The calls that were made. Fails if one was not expected, or an expected one is missing.
    pub fn calls(&self) -> Vec<Call> {
        let state = self.0.lock().unwrap();
        assert!(state.unexpected.is_empty(), "{:?}", state.unexpected);
        assert!(state.script.is_empty(), "not called: {:?}", state.script);
        state.calls.clone()
    }

    /// The parameters of the only call of `action`.
    pub fn call(&self, action: &str) -> Call {
        let calls = self.calls();
        let mut found = calls.into_iter().filter(|call| call["Action"] == action);
        let call = found.next().expect(action);
        assert!(found.next().is_none(), "{action} was called twice");
        call
    }

    /// The name of the called action, and the answer to it.
    fn answer(&self, target: Option<&str>, body: &[u8]) -> (String, Answer) {
        let call = match target.and_then(|target| target.strip_prefix("AmazonSSM.")) {
            Some(action) => ssm_call(action, body),
            None => form_urlencoded::parse(body).into_owned().collect(),
        };
        let action = call.get("Action").cloned().unwrap_or_default();
        let mut state = self.0.lock().unwrap();
        state.calls.push(call);
        let answer = match state.script.pop_front() {
            Some((expected, answer)) if expected == action => answer,
            other => {
                state
                    .unexpected
                    .push(format!("{action} instead of {other:?}"));
                Answer::Refusal(400, "UnexpectedCall")
            }
        };
        (action, answer)
    }
}

/// A request to SSM in the form of those to EC2.
fn ssm_call(action: &str, body: &[u8]) -> Call {
    let mut call: Call = serde_json::from_slice(body).unwrap();
    call.insert("Action".into(), action.into());
    call
}

/// A profile or an environment with an endpoint for one service.
#[derive(Debug)]
struct Redirected(&'static str, &'static str);

impl LoadServiceConfig for Redirected {
    fn load_config(&self, key: ServiceConfigKey<'_>) -> Option<String> {
        let is_asked = key.service_id() == self.0 && key.env() == "AWS_ENDPOINT_URL";
        is_asked.then(|| self.1.to_owned())
    }
}

/// The answer of STS that the credentials belong to [`ACCOUNT`].
pub fn account() -> (&'static str, Answer) {
    let body = format!(
        "<GetCallerIdentityResult><Arn>arn:aws:iam::{ACCOUNT}:user/test</Arn><UserId>u</UserId>\
         <Account>{ACCOUNT}</Account></GetCallerIdentityResult>"
    );
    ("GetCallerIdentity", Answer::Reply(body))
}

fn refusal(code: &str, message: &str) -> String {
    format!(
        "<Response><Errors><Error><Code>{code}</Code><Message>{message}</Message></Error>\
         </Errors><RequestID>r-1</RequestID></Response>"
    )
}

impl HttpConnector for FakeEc2 {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let target = request.headers().get("x-amz-target");
        let (action, answer) = self.answer(target, request.body().bytes().unwrap_or_default());
        let (status, body) = match answer {
            Answer::Lost => {
                let lost = ConnectorError::io("connection reset".into());
                return HttpConnectorFuture::ready(Err(lost));
            }
            Answer::Parameter(value) => {
                let body = serde_json::json!({ "Parameter": { "Value": value } });
                (200, body.to_string())
            }
            Answer::Reply(body) => (200, format!("<{action}Response>{body}</{action}Response>")),
            Answer::Refusal(status, code) => (status, refusal(code, "refused by the test")),
            Answer::Because(code, message) => (400, refusal(code, message)),
        };
        let status = StatusCode::try_from(status).unwrap();
        HttpConnectorFuture::ready(Ok(HttpResponse::new(status, SdkBody::from(body))))
    }
}
