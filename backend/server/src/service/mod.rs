//! Service layer for the Chaos application.
//!
//! This module contains the business logic layer of the application, handling all core functionality
//! and database operations. Each submodule represents a specific domain of the application:
//!
//! - `answer`: Manages application answers and their data
//! - `application`: Handles application creation, updates, and retrieval
//! - `auth`: Manages authentication and authorization
//! - `campaign`: Handles campaign-related operations
//! - `comment`: Handles comment-related operations
//! - `email_template`: Manages email template operations
//! - `interview`: Holds, confirms, moves and cancels interviews, and saves directors' hours
//! - `interview_scheduling`: Translates interview data to and from the `scheduler` crate
//! - `jwt`: Handles JWT token generation and validation
//! - `oauth2`: Manages OAuth2 authentication flow
//! - `question`: Handles question management for applications
//! - `reconcile`: Periodically converges SpiceDB with Postgres
//! - `role`: Handles role management within campaigns
//! - `sequin`: Maps Sequin change messages onto SpiceDB relationships

pub mod answer;
pub mod application;
pub mod auth;
pub mod campaign;
pub mod comment;
pub mod email_template;
pub mod interview;
pub mod interview_scheduling;
pub mod jwt;
pub mod oauth2;
pub mod question;
pub mod reconcile;
pub mod role;
pub mod sequin;
pub mod user;
