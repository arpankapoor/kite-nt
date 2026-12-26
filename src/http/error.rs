use nautilus_network::http::HttpClientError;
use nautilus_network::retry::RetryError;
use serde::Deserialize;
use strum::Display;
use thiserror::Error;

/// Exception category returned by Kite Connect.
#[derive(Clone, Copy, Debug, Deserialize, Display, Eq, PartialEq)]
pub enum KiteException {
    /// Authentication or access-token failure.
    #[serde(rename = "TokenException")]
    #[strum(serialize = "TokenException")]
    Token,
    /// User-account failure.
    #[serde(rename = "UserException")]
    #[strum(serialize = "UserException")]
    User,
    /// Order operation failure.
    #[serde(rename = "OrderException")]
    #[strum(serialize = "OrderException")]
    Order,
    /// Invalid request input.
    #[serde(rename = "InputException")]
    #[strum(serialize = "InputException")]
    Input,
    /// Insufficient margin or related risk failure.
    #[serde(rename = "MarginException")]
    #[strum(serialize = "MarginException")]
    Margin,
    /// Holdings-related failure.
    #[serde(rename = "HoldingException")]
    #[strum(serialize = "HoldingException")]
    Holding,
    /// Network failure reported by Kite.
    #[serde(rename = "NetworkException")]
    #[strum(serialize = "NetworkException")]
    Network,
    /// Market-data failure.
    #[serde(rename = "DataException")]
    #[strum(serialize = "DataException")]
    Data,
    /// Unclassified Kite failure.
    #[serde(rename = "GeneralException")]
    #[strum(serialize = "GeneralException")]
    General,
}

/// Structured error returned by Kite Connect.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
#[error("{error_type} (HTTP {status}): {message}")]
pub struct KiteApiError {
    /// HTTP status code.
    pub status: u16,
    /// Kite exception category.
    pub error_type: KiteException,
    /// Human-readable Kite error message.
    pub message: String,
}

/// Failure from a Kite Connect HTTP request or response conversion.
#[derive(Debug, Error)]
pub enum KiteHttpError {
    /// Nautilus HTTP client failure.
    #[error(transparent)]
    Transport(#[from] HttpClientError),

    /// JSON response decoding failure.
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    /// Structured error returned by Kite Connect.
    #[error(transparent)]
    Api(#[from] KiteApiError),

    /// Non-success response without a decodable Kite error body.
    #[error("unexpected HTTP status {0}")]
    HttpStatus(u16),

    /// Retry manager exhausted or aborted the operation.
    #[error(transparent)]
    Retry(#[from] RetryError),
}
