//! The domain error every OneHall API returns.
//!
//! 来源：feat/hall 62e8bdb4c src-tauri/src/app_error.rs (`AppCommandError`),
//! without Codeg's i18n key constants. The JSON shape (`code`, `message`,
//! `detail`, `i18n_key`, `i18n_params`) is unchanged so the moved web client
//! can keep reading it.
use std::collections::BTreeMap;

use onehall_store::StoreError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidInput,
    ConfigurationMissing,
    ConfigurationInvalid,
    NotFound,
    AlreadyExists,
    PermissionDenied,
    DependencyMissing,
    NetworkError,
    AuthenticationFailed,
    DatabaseError,
    IoError,
    ExternalCommandFailed,
    TaskExecutionFailed,
    /// A prompt was rejected because a turn is already running (HTTP 409).
    TurnInProgress,
}

#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct HallError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional dotted i18n key the web client renders instead of `message`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i18n_key: Option<String>,
    /// Named parameters for the localized template, pre-stringified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i18n_params: Option<BTreeMap<String, String>>,
}

impl HallError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
            i18n_key: None,
            i18n_params: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_i18n(mut self, key: impl Into<String>, params: BTreeMap<String, String>) -> Self {
        self.i18n_key = Some(key.into());
        if !params.is_empty() {
            self.i18n_params = Some(params);
        }
        self
    }

    /// A storage failure. The cause goes to `detail`, never to `message`.
    pub fn db(err: impl Into<StoreError>) -> Self {
        Self::new(ErrorCode::DatabaseError, "Database operation failed")
            .with_detail(err.into().to_string())
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message)
    }

    pub fn configuration_missing(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ConfigurationMissing, message)
    }

    pub fn configuration_invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ConfigurationInvalid, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn already_exists(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AlreadyExists, message)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PermissionDenied, message)
    }

    pub fn dependency_missing(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DependencyMissing, message)
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NetworkError, message)
    }

    pub fn authentication_failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AuthenticationFailed, message)
    }

    pub fn database_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DatabaseError, message)
    }

    pub fn io_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::IoError, message)
    }

    pub fn task_execution_failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TaskExecutionFailed, message)
    }

    pub fn external_command(message: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(ErrorCode::ExternalCommandFailed, message).with_detail(detail)
    }

    pub fn io(err: std::io::Error) -> Self {
        let code = match err.kind() {
            std::io::ErrorKind::NotFound => ErrorCode::NotFound,
            std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
            std::io::ErrorKind::AlreadyExists => ErrorCode::AlreadyExists,
            _ => ErrorCode::IoError,
        };
        let message = match code {
            ErrorCode::NotFound => "Resource not found",
            ErrorCode::PermissionDenied => "Permission denied",
            ErrorCode::AlreadyExists => "Resource already exists",
            _ => "I/O operation failed",
        };
        Self::new(code, message).with_detail(err.to_string())
    }

    /// HTTP status the server maps this error to (same table as Codeg's
    /// `web/handlers/error.rs`).
    pub fn http_status(&self) -> u16 {
        match self.code {
            ErrorCode::InvalidInput => 400,
            ErrorCode::NotFound => 404,
            ErrorCode::AlreadyExists | ErrorCode::TurnInProgress => 409,
            ErrorCode::PermissionDenied => 403,
            ErrorCode::ConfigurationMissing
            | ErrorCode::ConfigurationInvalid
            | ErrorCode::DependencyMissing
            | ErrorCode::AuthenticationFailed => 422,
            ErrorCode::NetworkError
            | ErrorCode::DatabaseError
            | ErrorCode::IoError
            | ErrorCode::ExternalCommandFailed
            | ErrorCode::TaskExecutionFailed => 500,
        }
    }
}

impl From<StoreError> for HallError {
    fn from(value: StoreError) -> Self {
        Self::db(value)
    }
}

impl From<sea_orm::DbErr> for HallError {
    fn from(value: sea_orm::DbErr) -> Self {
        Self::db(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_shape_matches_codeg() {
        let e = HallError::not_found("Member not found").with_detail("x");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["code"], "not_found");
        assert_eq!(v["message"], "Member not found");
        assert_eq!(v["detail"], "x");
        assert!(v.get("i18n_key").is_none());
        assert_eq!(e.http_status(), 404);
    }

    #[test]
    fn database_cause_stays_in_detail() {
        let e = HallError::from(StoreError::Validation("secret".into()));
        assert_eq!(e.code, ErrorCode::DatabaseError);
        assert_eq!(e.message, "Database operation failed");
        assert!(e.detail.unwrap().contains("secret"));
    }
}
