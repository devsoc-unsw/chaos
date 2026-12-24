//! Error handling module for the Chaos application.
//!
//! This module defines the core error types and their conversion to HTTP responses.
//! It provides a unified error handling system that covers both application-specific
//! errors and errors from external dependencies.

use crate::models::app::AppMessage;
use axum::response::{IntoResponse, Response};

/// Custom error enum for Chaos.
///
/// Handles all errors thrown by libraries (when `?` is used) alongside
/// specific errors for business logic. Each variant represents a different
/// type of error that can occur in the application, from authentication
/// failures to database errors.
#[derive(thiserror::Error, Debug)]
pub enum ChaosError {
    /// User is not authenticated
    #[error("Not logged in")]
    NotLoggedIn,

    /// User is authenticated but not authorized for the operation
    #[error("Not authorized")]
    Unauthorized,

    /// Operation is forbidden for the current user
    #[error("Forbidden operation")]
    ForbiddenOperation,

    /// Invalid request parameters or data
    #[error("Bad request")]
    BadRequest,

    /// Invalid request parameters or data with detailed message
    #[error("Bad request: {0}")]
    BadRequestWithMessage(String),

    /// Resource not found
    #[error("Not found")]
    NotFound,

    /// The request clashes with the current state, with a message saying how
    #[error("Conflict: {0}")]
    Conflict(String),

    /// Application period has ended
    #[error("Application closed")]
    ApplicationClosed,

    /// Campaign period has ended or not started
    #[error("Campaign closed")]
    CampaignClosed,

    /// Campaign is published
    #[error("Campaign open")]
    CampaignOpen,

    /// Database operation failed
    #[error("SQLx error")]
    DatabaseError(#[source] sqlx::Error),

    #[error("Migration error")]
    MigrationError(#[from] sqlx::migrate::MigrateError),

    /// HTTP request failed
    #[error("Reqwest error")]
    ReqwestError(#[from] reqwest::Error),

    /// OAuth2 authentication failed
    #[error("OAuth2 error")]
    OAuthError(
        #[from]
        oauth2::RequestTokenError<
            oauth2::reqwest::Error<reqwest::Error>,
            oauth2::StandardErrorResponse<oauth2::basic::BasicErrorResponseType>,
        >,
    ),

    /// S3 storage operation failed
    #[error("S3 error")]
    StorageError(#[from] s3::error::S3Error),

    /// Environment variable loading failed
    #[error("DotEnvy error")]
    DotEnvyError(#[from] dotenvy::Error),

    /// Template parsing failed
    #[error("Templating error")]
    TemplateError(#[from] handlebars::TemplateError),

    /// Template rendering failed
    #[error("Template rendering error")]
    TemplateRenderError(#[from] handlebars::RenderError),

    /// Email sending failed
    #[error("Lettre error")]
    LettreError(#[from] lettre::error::Error),

    /// Invalid email address
    #[error("Email address error")]
    AddressError(#[from] lettre::address::AddressError),

    /// SMTP transport failed
    #[error("SMTP transport error")]
    SmtpTransportError(#[from] lettre::transport::smtp::Error),

    /// Internal server error with detailed message
    #[error("Internal server error: {0}")]
    InternalServerErrorWithMessage(String),

    // not covered by any other error
    #[error("Internal server error")]
    InternalServerError,
}

/// SQLSTATE for a lock that wasn't free within `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// Giving up on a lock is a conflict the user can retry; every other database
/// error is kept as it is.
impl From<sqlx::Error> for ChaosError {
    fn from(error: sqlx::Error) -> Self {
        let code = error.as_database_error().and_then(|error| error.code());
        if code.as_deref() == Some(LOCK_NOT_AVAILABLE) {
            return ChaosError::Conflict("Busy, please try again".to_string());
        }
        ChaosError::DatabaseError(error)
    }
}

impl ChaosError {
    pub fn print(&self) {
        match &self {
            ChaosError::NotLoggedIn
            | ChaosError::Unauthorized
            | ChaosError::ForbiddenOperation
            | ChaosError::BadRequest
            | ChaosError::NotFound
            | ChaosError::ApplicationClosed
            | ChaosError::CampaignClosed
            | ChaosError::CampaignOpen
            | ChaosError::InternalServerError => println!("{:?}", self),
            ChaosError::BadRequestWithMessage(e) => println!("Bad Request: {}", e),
            ChaosError::Conflict(e) => println!("Conflict: {}", e),
            ChaosError::InternalServerErrorWithMessage(e) => {
                println!("Internal server error: {}", e)
            } // TODO: Handle error message internally and only send vague message
            ChaosError::DatabaseError(e) => println!("Database error: {}", e),
            ChaosError::MigrationError(e) => println!("Migration error: {}", e),
            ChaosError::ReqwestError(e) => println!("Reqwest error: {}", e),
            ChaosError::OAuthError(e) => println!("OAuth2 error: {}", e),
            ChaosError::StorageError(e) => println!("Storage error: {}", e),
            ChaosError::DotEnvyError(e) => println!("DotEnvy error: {}", e),
            ChaosError::TemplateError(e) => println!("Template error: {}", e),
            ChaosError::TemplateRenderError(e) => println!("TemplateRender error: {}", e),
            ChaosError::LettreError(e) => println!("Lettre error: {}", e),
            ChaosError::AddressError(e) => println!("Address error: {}", e),
            ChaosError::SmtpTransportError(e) => println!("SmtpTransport error: {}", e),
        };
    }
}

/// Implementation for converting errors into HTTP responses.
///
/// This implementation maps each error type to an appropriate HTTP status code
/// and response format. It handles both application-specific errors and
/// errors from external dependencies.
impl IntoResponse for ChaosError {
    fn into_response(self) -> Response {
        // TODO: Change to logging to OpenTelemetry collector
        self.print();

        // Don't leak real error, only return a generic error message
        match self {
            ChaosError::NotLoggedIn => {
                AppMessage::NotLoggedInMessage("Not logged in").into_response()
            } // User is not logged in
            ChaosError::Unauthorized => {
                AppMessage::UnauthorizedMessage("Unauthorized").into_response()
            } // Unauthorized to complete the action
            ChaosError::ForbiddenOperation => {
                AppMessage::UnauthorizedMessage("Forbidden operation").into_response()
            }
            ChaosError::BadRequest => AppMessage::BadRequestMessage("Bad request").into_response(),
            ChaosError::BadRequestWithMessage(msg) => {
                AppMessage::BadRequestMessage(msg).into_response()
            }
            ChaosError::NotFound => AppMessage::NotFoundMessage("Not found").into_response(),
            ChaosError::Conflict(msg) => AppMessage::ConflictMessage(msg).into_response(),
            ChaosError::ApplicationClosed => {
                AppMessage::BadRequestMessage("Application closed").into_response()
            }
            ChaosError::CampaignClosed => {
                AppMessage::BadRequestMessage("Campaign closed").into_response()
            }
            ChaosError::CampaignOpen => {
                AppMessage::BadRequestMessage("Campaign open").into_response()
            }
            // We only care about the RowNotFound error, as others are miscellaneous DB errors.
            ChaosError::DatabaseError(e) => match e {
                sqlx::Error::RowNotFound => {
                    AppMessage::NotFoundMessage("Not found").into_response()
                }
                sqlx::Error::Database(_) => {
                    AppMessage::BadRequestMessage("Bad request").into_response()
                }
                _ => AppMessage::ErrorMessage("Internal server error").into_response(),
            },
            _ => AppMessage::ErrorMessage("Internal server error").into_response(),
        }
    }
}
