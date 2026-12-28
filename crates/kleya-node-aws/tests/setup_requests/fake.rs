//! The endpoints of KMS, IAM, S3 and STS over a [`World`], and turns for two runs at once.

use crate::{
    buckets,
    world::{is_write, Fault, Reply, World},
};
use aws_config::{retry::RetryConfig, BehaviorVersion, Region, SdkConfig};
use aws_credential_types::{provider::SharedCredentialsProvider, Credentials};
use aws_smithy_async::rt::sleep::{SharedAsyncSleep, TokioSleep};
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
use kleya_node_aws::{
    config::AwsProviderConfig,
    setup::{self, Prepared, Stepped},
    AwsPluginError,
};
use node_core::{SetupDirection, SetupPlan, SetupSpec};
use serde_json::{Map, Value};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub const REGION: &str = "eu-west-1";

/// A teardown with what `change` adds to it.
pub fn teardown(change: impl FnOnce(&mut SetupSpec)) -> SetupSpec {
    let mut spec = SetupSpec::setup(None, Vec::new());
    spec.direction = SetupDirection::Teardown;
    change(&mut spec);
    spec.validate().unwrap();
    spec
}

/// How far a run may go before the other one has its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// This many calls.
    Calls(usize),
    /// This many calls that change something, and the reads after them.
    Writes(usize),
    End,
}

#[derive(Debug, Default)]
struct Turns(Mutex<VecDeque<(&'static str, Until)>>, Notify);

impl Turns {
    /// Whether the run `who` may make this call now. Ends its turn if that is used up.
    fn may(&self, who: &str, write: bool) -> bool {
        let mut turns = self.0.lock().unwrap();
        let Some((turn, until)) = turns.front_mut() else {
            return true;
        };
        if *turn != who {
            return false;
        }
        match until {
            Until::End => return true,
            Until::Writes(_) if !write => return true,
            Until::Calls(left) | Until::Writes(left) if *left > 0 => *left -= 1,
            _ => {
                turns.pop_front();
                self.1.notify_waiters();
                return turns.front().is_none_or(|(turn, _)| *turn == who);
            }
        }
        true
    }

    async fn wait(&self, who: &str, write: bool) {
        loop {
            let changed = self.1.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.may(who, write) {
                return;
            }
            changed.await;
        }
    }

    fn end(&self, who: &str) {
        self.0.lock().unwrap().retain(|(turn, _)| *turn != who);
        self.1.notify_waiters();
    }
}

#[derive(Debug, Clone, Default)]
pub struct FakeAws {
    world: Arc<Mutex<World>>,
    turns: Arc<Turns>,
    /// The run that this handle belongs to.
    who: &'static str,
}

impl FakeAws {
    pub fn with<T>(&self, look: impl FnOnce(&mut World) -> T) -> T {
        look(&mut self.world.lock().unwrap())
    }

    /// The runs `who` in the order in which they have their turns.
    pub fn take_turns(&self, turns: &[(&'static str, Until)]) {
        *self.turns.0.lock().unwrap() = turns.iter().copied().collect();
    }

    pub fn run(&self, who: &'static str) -> Self {
        let mut other = self.clone();
        other.who = who;
        other
    }

    pub fn end(&self) {
        self.turns.end(self.who);
    }

    pub fn sdk(&self, region: &str) -> SdkConfig {
        let connector = SharedHttpConnector::new(self.clone());
        let http: SharedHttpClient = http_client_fn(move |_, _| connector.clone());
        let keys = Credentials::new("test", "test", None, None, "test");
        SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .credentials_provider(SharedCredentialsProvider::new(keys))
            .retry_config(RetryConfig::standard())
            .sleep_impl(SharedAsyncSleep::new(TokioSleep::new()))
            .http_client(http)
            .build()
    }

    pub async fn prepare(&self, region: &str) -> Result<(Prepared, SetupPlan), AwsPluginError> {
        self.prepare_for(region, &SetupSpec::setup(None, Vec::new()))
            .await
    }

    pub async fn prepare_for(
        &self,
        region: &str,
        spec: &SetupSpec,
    ) -> Result<(Prepared, SetupPlan), AwsPluginError> {
        let cfg = AwsProviderConfig {
            region: region.into(),
            ..AwsProviderConfig::default()
        };
        setup::prepare(&self.sdk(region), spec, &cfg).await
    }

    /// Plan, and carry out every step that changes something.
    pub async fn setup(&self, region: &str) -> Result<SetupPlan, AwsPluginError> {
        self.setup_for(region, &SetupSpec::setup(None, Vec::new()))
            .await
    }

    pub async fn setup_for(
        &self,
        region: &str,
        spec: &SetupSpec,
    ) -> Result<SetupPlan, AwsPluginError> {
        let (prepared, plan) = self.prepare_for(region, spec).await?;
        for step in plan.steps.iter().filter(|step| step.action.changes()) {
            prepared.step(&step.id, &CancellationToken::new()).await?;
        }
        Ok(plan)
    }

    /// Plan a teardown, and carry out every step. A step that AWS refuses for now is asked for
    /// again, as `kleya` does.
    pub async fn tear_down(
        &self,
        region: &str,
        change: impl FnOnce(&mut SetupSpec),
    ) -> Result<SetupPlan, AwsPluginError> {
        let (prepared, plan) = self.prepare_for(region, &teardown(change)).await?;
        for step in plan.changes() {
            while prepared.step(&step.id, &CancellationToken::new()).await? != Stepped::Done {}
        }
        Ok(plan)
    }

    /// The answer to a call, once the run has its turn.
    async fn answer(self, call: Call) -> Result<HttpResponse, ConnectorError> {
        self.turns.wait(self.who, is_write(&call.action)).await;
        let answered = self.with(|world| world.answer(&call.action, &call.region, &call.params));
        match answered {
            Ok(reply) if call.wire == Wire::Rest => {
                let name = call.params["Bucket"].as_str().unwrap_or_default();
                let lies = self.with(|world| world.buckets.region_of(name));
                Ok(buckets::response(&call.action, &reply, lies.as_deref()))
            }
            Ok(reply) => Ok(call.response(&reply)),
            Err(Fault::Lost | Fault::Refused(_)) => {
                Err(ConnectorError::io("connection reset".into()))
            }
        }
    }
}

impl HttpConnector for FakeAws {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        HttpConnectorFuture::new(self.clone().answer(Call::of(&request)))
    }
}

/// How a service writes its requests and answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wire {
    Json,
    Query,
    Ec2,
    Rest,
}

struct Call {
    action: String,
    region: String,
    params: Value,
    wire: Wire,
}

impl Call {
    fn of(request: &HttpRequest) -> Self {
        if let Some((action, region, params)) = buckets::request(request) {
            let wire = Wire::Rest;
            return Self {
                action,
                region,
                params,
                wire,
            };
        }
        let body = request.body().bytes().unwrap_or_default();
        // https://kms.eu-west-1.amazonaws.com
        let region = request
            .uri()
            .split('.')
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        if let Some(target) = request.headers().get("x-amz-target") {
            let action = target.trim_start_matches("TrentService.").to_owned();
            let params = serde_json::from_slice(body).unwrap();
            let wire = Wire::Json;
            return Self {
                action,
                region,
                params,
                wire,
            };
        }
        let wire = if request.uri().contains("://ec2.") {
            Wire::Ec2
        } else {
            Wire::Query
        };
        let form = form_urlencoded::parse(body).into_owned();
        let mut params: Map<_, _> = form.map(|(key, value)| (key, value.into())).collect();
        params.remove("Version");
        let action = params.remove("Action");
        let action = action.as_ref().and_then(Value::as_str);
        Self {
            action: action.expect("an action of the query protocol").to_owned(),
            region,
            params: params.into(),
            wire,
        }
    }

    fn response(&self, reply: &Reply) -> HttpResponse {
        let (action, json) = (&self.action, self.wire == Wire::Json);
        if let (Ok(Value::String(raw)), false) = (reply, json) {
            // EC2 has no element around its result, and its lists have items.
            let body = SdkBody::from(format!("<{action}Response>{raw}</{action}Response>"));
            return HttpResponse::new(StatusCode::try_from(200).unwrap(), body);
        }
        let status = if reply.is_ok() { 200 } else { 400 };
        let body = match (reply, json) {
            (Ok(value), true) => value.to_string(),
            (Err(code), true) => {
                format!(r#"{{"__type":"{code}","message":"refused by the test"}}"#)
            }
            (Ok(value), false) => format!(
                "<{action}Response><{action}Result>{}</{action}Result></{action}Response>",
                xml(value)
            ),
            (Err(code), false) if self.wire == Wire::Ec2 => format!(
                "<Response><Errors><Error><Code>{code}</Code><Message>refused by the test\
                 </Message></Error></Errors></Response>"
            ),
            (Err(code), false) => format!(
                "<ErrorResponse><Error><Type>Sender</Type><Code>{code}</Code>\
                 <Message>refused by the test</Message></Error></ErrorResponse>"
            ),
        };
        HttpResponse::new(StatusCode::try_from(status).unwrap(), SdkBody::from(body))
    }
}

fn xml(value: &Value) -> String {
    let element = |name: &str, value| format!("<{name}>{}</{name}>", xml(value));
    let parts: Vec<_> = match value {
        Value::Object(fields) => fields.iter().map(|(name, v)| element(name, v)).collect(),
        Value::Array(items) => items.iter().map(|item| element("member", item)).collect(),
        Value::String(text) => vec![text.replace('&', "&amp;").replace('<', "&lt;")],
        other => vec![other.to_string()],
    };
    parts.concat()
}
