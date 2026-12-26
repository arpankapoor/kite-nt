use nautilus_network::http::HttpResponse;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::http::error::KiteApiError;
use crate::http::models::KiteResponse;

/// Error produced by [`ensure_success`] when checking an HTTP response status.
///
/// Kept separate from [`KiteResponseError`] because `ensure_success` does not decode a success
/// body as JSON, so callers never have to handle `serde_json::Error` (or unreachable branches)
/// when only status checking is performed.
#[derive(Debug, Error)]
pub(crate) enum KiteStatusError {
    #[error(transparent)]
    Api(#[from] KiteApiError),

    #[error("unexpected HTTP status {0}")]
    HttpStatus(u16),
}

/// Error produced by [`decode`] when parsing a Kite JSON response envelope.
#[derive(Debug, Error)]
pub(crate) enum KiteResponseError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Api(#[from] KiteApiError),

    #[error("unexpected HTTP status {0}")]
    HttpStatus(u16),
}

pub(crate) fn decode<T>(response: HttpResponse) -> Result<T, KiteResponseError>
where
    T: DeserializeOwned,
{
    match serde_json::from_slice::<KiteResponse<T>>(&response.body)? {
        KiteResponse::Success { data } => Ok(data),
        KiteResponse::Error {
            message,
            error_type,
            ..
        } => Err(KiteApiError {
            status: response.status.as_u16(),
            error_type,
            message,
        }
        .into()),
    }
}

pub(crate) fn ensure_success(response: HttpResponse) -> Result<HttpResponse, KiteStatusError> {
    if response.status.is_success() {
        return Ok(response);
    }

    let status = response.status.as_u16();
    if let Ok(KiteResponse::Error {
        message,
        error_type,
        ..
    }) = serde_json::from_slice::<KiteResponse<serde_json::Value>>(&response.body)
    {
        return Err(KiteApiError {
            status,
            error_type,
            message,
        }
        .into());
    }

    Err(KiteStatusError::HttpStatus(status))
}

impl From<KiteStatusError> for KiteResponseError {
    fn from(error: KiteStatusError) -> Self {
        match error {
            KiteStatusError::Api(error) => Self::Api(error),
            KiteStatusError::HttpStatus(status) => Self::HttpStatus(status),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nautilus_network::http::{HttpResponse, HttpStatus};

    use crate::http::error::{KiteApiError, KiteException};
    use crate::http::response::{KiteStatusError, ensure_success};

    #[test]
    fn converts_unsuccessful_json_response_to_api_error() {
        let response = response(
            500,
            r#"{"status":"error","message":"Error message","error_type":"GeneralException"}"#,
        );

        let error = ensure_success(response).unwrap_err();

        assert!(matches!(
            error,
            KiteStatusError::Api(KiteApiError {
                status: 500,
                error_type: KiteException::General,
                message,
            }) if message == "Error message"
        ));
    }

    #[test]
    fn converts_unsuccessful_non_json_response_to_status_error() {
        let response = response(502, "Bad gateway");

        let error = ensure_success(response).unwrap_err();

        assert!(matches!(error, KiteStatusError::HttpStatus(502)));
    }

    fn response(status: u16, body: &'static str) -> HttpResponse {
        HttpResponse {
            status: HttpStatus::try_from(status).unwrap(),
            headers: HashMap::new(),
            body: body.into(),
        }
    }
}
