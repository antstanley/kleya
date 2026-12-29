//! Reads the store's own time from the `Date` header of a response.

use aws_sdk_s3::{
    config::{
        interceptors::BeforeDeserializationInterceptorContextRef, ConfigBag, Intercept,
        RuntimeComponents,
    },
    error::BoxError,
    primitives::{DateTime, DateTimeFormat},
};
use std::sync::{Arc, Mutex, PoisonError};

/// Interceptor for one request that keeps the `Date` header of the last response.
///
/// The SDK does not expose `Date` in its outputs, and an error response has none at all there.
#[derive(Debug, Clone, Default)]
pub(crate) struct DateCapture {
    last: Arc<Mutex<Option<DateTime>>>,
}

impl DateCapture {
    /// Time in the last response, or `None` if it had no well-formed `Date`.
    pub(crate) fn last(&self) -> Option<DateTime> {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Intercept for DateCapture {
    fn name(&self) -> &'static str {
        "DateCapture"
    }

    fn read_before_deserialization(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let date = context
            .response()
            .headers()
            .get("date")
            .and_then(|value| DateTime::from_str(value, DateTimeFormat::HttpDate).ok());
        // A later response without a date must not inherit the time of an earlier attempt.
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = date;
        Ok(())
    }
}
