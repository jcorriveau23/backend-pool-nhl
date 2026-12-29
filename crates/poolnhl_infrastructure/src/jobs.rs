//! Letting a scheduled job in.
//!
//! The automatic settlement is run by a timer on the host, not by a person, so
//! it has no Hanko account to present. It carries the shared secret from
//! [`crate::settings::Jobs`] as a bearer token instead, and this is what checks
//! it — the counterpart of the JWT extractor in [`crate::jwt`], for the one
//! caller that is a machine.
//!
//! It is deliberately the whole of the authorization story for a job: a request
//! that gets through here acts on every pool in the database, without the
//! owner-rights check a person goes through, because the thing it does has no
//! owner. What keeps that safe is that the operation carries no judgment —
//! results come from the league's feed, and running it twice changes nothing.

use axum::RequestPartsExt;
use axum::async_trait;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum_extra::TypedHeader;
use axum_extra::headers::Authorization;
use axum_extra::headers::authorization::Bearer;
use subtle::ConstantTimeEq;

use poolnhl_interface::errors::AppError;

use crate::services::ServiceRegistry;

/// A caller that presented the configured job secret.
///
/// Carries nothing: there is no identity behind it, which is the point. An
/// endpoint takes it to say "a job may do this, a person may not".
#[derive(Debug, Clone, Copy)]
pub struct JobCaller;

#[async_trait]
impl FromRequestParts<ServiceRegistry> for JobCaller
where
    ServiceRegistry: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ServiceRegistry,
    ) -> Result<Self, Self::Rejection> {
        // Unset means no job endpoint at all. Logged rather than silent: a
        // deployment that meant to run the settlement and forgot the secret
        // would otherwise look like a timer that fires and does nothing.
        let Some(expected) = state.jobs_token.as_deref() else {
            tracing::error!("a job endpoint was called but APP_JOBS__TOKEN is not set; refusing");
            return Err(AppError::AuthError {
                msg: "This deployment runs no scheduled jobs.".to_string(),
            });
        };

        let TypedHeader(Authorization(bearer)) = parts
            .extract::<TypedHeader<Authorization<Bearer>>>()
            .await
            .map_err(|err| AppError::AuthError {
                msg: err.to_string(),
            })?;

        // Constant time, so a wrong token cannot be narrowed down by timing the
        // refusals. `ct_eq` is only constant time over equal lengths, so the
        // lengths are folded into the same answer rather than compared first.
        let presented = bearer.token().as_bytes();
        let matches: bool = if presented.len() == expected.len() {
            presented.ct_eq(expected.as_bytes()).into()
        } else {
            false
        };

        if !matches {
            return Err(AppError::AuthError {
                msg: "Not a recognised job token.".to_string(),
            });
        }

        Ok(JobCaller)
    }
}
