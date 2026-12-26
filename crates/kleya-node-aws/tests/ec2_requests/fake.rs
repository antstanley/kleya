//! An EC2 endpoint in memory that answers a fixed list of calls and refuses every other one.

use aws_sdk_ec2::config::{retry::RetryConfig, BehaviorVersion, Credentials, Region};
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
use kleya_node_aws::ec2::AwsEc2Provider;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

/// The parameters of one request.
pub type Call = BTreeMap<String, String>;

/// How the endpoint answers one call.
#[derive(Debug, Clone)]
pub enum Answer {
    Reply(String),
    Refusal(u16, &'static str),
    /// A refusal with status 400, a code and a message.
    Because(&'static str, &'static str),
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

    pub fn provider(&self) -> AwsEc2Provider {
        let connector = SharedHttpConnector::new(self.clone());
        let http: SharedHttpClient = http_client_fn(move |_, _| connector.clone());
        let region = Region::new("eu-west-1");
        let keys = Credentials::new("test", "test", None, None, "test");
        let ec2 = aws_sdk_ec2::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(region.clone())
            .credentials_provider(keys.clone())
            .retry_config(RetryConfig::disabled())
            .http_client(http.clone())
            .build();
        let ssm = aws_sdk_ssm::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(region)
            .credentials_provider(keys)
            .http_client(http)
            .build();
        AwsEc2Provider {
            ec2: aws_sdk_ec2::Client::from_conf(ec2),
            ssm: aws_sdk_ssm::Client::from_conf(ssm),
            region: "eu-west-1".into(),
            scope: "000000000000/eu-west-1".into(),
            setup: None,
        }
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
    fn answer(&self, body: &[u8]) -> (String, Answer) {
        let call: Call = form_urlencoded::parse(body).into_owned().collect();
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

fn refusal(code: &str, message: &str) -> String {
    format!(
        "<Response><Errors><Error><Code>{code}</Code><Message>{message}</Message></Error>\
         </Errors><RequestID>r-1</RequestID></Response>"
    )
}

impl HttpConnector for FakeEc2 {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let (action, answer) = self.answer(request.body().bytes().unwrap_or_default());
        let (status, body) = match answer {
            Answer::Lost => {
                let lost = ConnectorError::io("connection reset".into());
                return HttpConnectorFuture::ready(Err(lost));
            }
            Answer::Reply(body) => (200, format!("<{action}Response>{body}</{action}Response>")),
            Answer::Refusal(status, code) => (status, refusal(code, "refused by the test")),
            Answer::Because(code, message) => (400, refusal(code, message)),
        };
        let status = StatusCode::try_from(status).unwrap();
        HttpConnectorFuture::ready(Ok(HttpResponse::new(status, SdkBody::from(body))))
    }
}
