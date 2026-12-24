use crate::handler::answer::AnswerHandler;
use crate::handler::application::ApplicationHandler;
use crate::handler::auth::{google_auth_init, google_callback, logout, DevLoginHandler};
use crate::handler::campaign::CampaignHandler;
use crate::handler::comment::CommentHandler;
use crate::handler::email_template::EmailTemplateHandler;
use crate::handler::invite::InviteHandler;
use crate::handler::offer::OfferHandler;
use crate::handler::organisation::OrganisationHandler;
use crate::handler::question::QuestionHandler;
use crate::handler::rating::RatingHandler;
use crate::handler::role::RoleHandler;
use crate::handler::role_status::RoleStatusHandler;
use crate::handler::sequin::SequinHandler;
use crate::handler::user::UserHandler;
use crate::models::email::{ChaosEmail, EmailCredentials};
use crate::models::error::ChaosError;
use crate::models::storage::Storage;
use crate::service::oauth2::build_oauth_client;
use crate::spicedb::authzed::api::v1::permissions_service_client::PermissionsServiceClient;
use crate::spicedb::authzed::api::v1::ZedToken;
use crate::spicedb::check_permission;
use axum::http::{header, Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use oauth2::basic::BasicClient;
use reqwest::Client as ReqwestClient;
use s3::Bucket;
use serde::Serialize;
use snowflake::SnowflakeIdGenerator;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Pool, Postgres};
use std::env;
use std::sync::{Arc, RwLock};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tonic::transport::Channel;
use tower_http::cors::CorsLayer;

#[derive(Serialize)]
pub enum AppMessage<T: Serialize> {
    OkMessage(T),
    BadRequestMessage(T),
    NotFoundMessage(T),
    ConflictMessage(T),
    ErrorMessage(T),
    NotLoggedInMessage(T),
    UnauthorizedMessage(T),
}

#[derive(Serialize)]
pub struct MessageWrapper<T: Serialize> {
    message: T,
}

#[derive(Serialize)]
pub struct ErrorMessageWrapper<T: Serialize> {
    error: T,
}

impl<T: Serialize> IntoResponse for AppMessage<T> {
    fn into_response(self) -> axum::response::Response {
        match self {
            Self::OkMessage(value) => {
                (StatusCode::OK, Json(MessageWrapper { message: value })).into_response()
            }
            Self::BadRequestMessage(value) => (
                StatusCode::BAD_REQUEST,
                Json(ErrorMessageWrapper { error: value }),
            )
                .into_response(),
            Self::NotFoundMessage(value) => (
                StatusCode::NOT_FOUND,
                Json(ErrorMessageWrapper { error: value }),
            )
                .into_response(),
            Self::ConflictMessage(value) => (
                StatusCode::CONFLICT,
                Json(ErrorMessageWrapper { error: value }),
            )
                .into_response(),
            Self::ErrorMessage(value) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorMessageWrapper { error: value }),
            )
                .into_response(),
            Self::NotLoggedInMessage(value) => (
                StatusCode::UNAUTHORIZED,
                Json(ErrorMessageWrapper { error: value }),
            )
                .into_response(),
            Self::UnauthorizedMessage(value) => (
                StatusCode::FORBIDDEN,
                Json(ErrorMessageWrapper { error: value }),
            )
                .into_response(),
        }
    }
}

#[derive(Serialize)]
pub struct IdMessage {
    #[serde(serialize_with = "crate::models::serde_string::serialize")]
    pub id: i64,
}

#[derive(Clone)]
pub struct AppState {
    pub db: Pool<Postgres>,
    pub ctx: ReqwestClient,
    pub oauth2_client: BasicClient,
    pub decoding_key: DecodingKey,
    pub encoding_key: EncodingKey,
    pub jwt_header: Header,
    pub jwt_validator: Validation,
    pub snowflake_generator: SnowflakeIdGenerator,
    pub storage_bucket: Bucket,
    pub is_dev_env: bool,

    /// Public base URL of the frontend, from `FRONTEND_URL`, for example
    /// `http://localhost:3000`. Stored without a trailing slash so callers can
    /// format paths directly as `format!("{}/dashboard", frontend_url)`.
    ///
    /// This is the single source of truth for where users are sent after
    /// authentication and for links in emails, so no hostname is hardcoded.
    pub frontend_url: String,

    /// Domain the auth cookie is scoped to, from `COOKIE_DOMAIN`, for example
    /// `localhost`. Kept separate from [`AppState::frontend_url`] because a
    /// cookie domain carries no scheme and must cover both the API and the
    /// frontend.
    pub cookie_domain: String,

    /// Whether the auth cookie may only be sent over HTTPS. Derived from the
    /// scheme of [`AppState::frontend_url`] so the two cannot disagree.
    pub cookie_secure: bool,

    pub email_credentials: EmailCredentials,
    pub spicedb: PermissionsServiceClient<Channel>,
    pub spicedb_key: String,
    pub spicedb_zedtoken: Arc<RwLock<Option<ZedToken>>>,
    pub spicedb_token_tx: UnboundedSender<ZedToken>,

    /// Shared secret Sequin presents as a bearer token on its webhook, from
    /// `SEQUIN_WEBHOOK_SECRET`. Required, because it gates the fallback that
    /// repairs SpiceDB writes the request path could not complete.
    pub sequin_webhook_secret: String,
}

impl AppState {
    /// Checks whether a user holds a permission on a SpiceDB resource, using
    /// the application's shared SpiceDB client and credentials.
    ///
    /// Call this directly in handlers whose resource ID does not come from a
    /// path parameter, for example when the ID is taken from the request body,
    /// derived from a slug, or only known after a database lookup. When the
    /// resource ID is a path parameter, prefer the [`SpiceDbAuth`] extractor.
    ///
    /// # Arguments
    ///
    /// * `user_id` - Chaos user to authorize
    /// * `resource_type` - SpiceDB object type, such as `chaos/organisation`
    /// * `resource_id` - Chaos ID of the resource, sent as the SpiceDB object ID
    /// * `permission` - SpiceDB permission to check, such as `manage`
    ///
    /// # Returns
    ///
    /// * `Ok(())` if the user holds the permission
    /// * `Err(ChaosError::ForbiddenOperation)` if the user does not
    /// * `Err(ChaosError::InternalServerError)` if the SpiceDB call fails
    pub async fn check_permission(
        &self,
        user_id: i64,
        resource_type: &str,
        resource_id: i64,
        permission: &str,
    ) -> Result<(), ChaosError> {
        check_permission(
            &self.spicedb,
            &self.spicedb_key,
            &self.spicedb_zedtoken,
            user_id,
            resource_type,
            resource_id,
            permission,
        )
        .await
    }
}

/// Initialises the shared application state and the ZedToken channel.
///
/// # Returns
///
/// * `AppState` with the state used by handlers
/// * `UnboundedReceiver<ZedToken>` for the token task, which is the only
///   writer of [`AppState::spicedb_zedtoken`]. The receiver is returned
///   rather than stored so the channel starts unconsumed; write paths send
///   through [`AppState::spicedb_token_tx`].
pub async fn init_app_state() -> (AppState, UnboundedReceiver<ZedToken>) {
    // Initialise DB connection
    let db_url = env::var("DATABASE_URL")
        .expect("Error getting DATABASE_URL")
        .to_string();
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(db_url.as_str())
        .await
        .expect("Cannot connect to database");

    // Initialise JWT settings
    let jwt_secret = env::var("JWT_SECRET")
        .expect("Error getting JWT_SECRET")
        .to_string();
    // let jwt_secret = "I want to cry";
    let encoding_key = EncodingKey::from_secret(jwt_secret.as_bytes());
    let decoding_key = DecodingKey::from_secret(jwt_secret.as_bytes());
    let jwt_header = Header::new(Algorithm::HS512);
    let mut jwt_validator = Validation::new(Algorithm::HS512);
    jwt_validator.set_issuer(&["Chaos"]);
    jwt_validator.set_audience(&["chaos.devsoc.app"]);

    // Initialise reqwest client
    let ctx = reqwest::Client::new();

    // Initialise oauth2 client
    let client_id = env::var("GOOGLE_CLIENT_ID")
        .expect("Error getting GOOGLE_CLIENT_ID")
        .to_string();
    let client_secret = env::var("GOOGLE_CLIENT_SECRET")
        .expect("Error getting GOOGLE_CLIENT_SECRET")
        .to_string();
    let oauth2_client = build_oauth_client(client_id, client_secret);

    let dev_env = env::var("DEV_ENV")
        .expect("Error getting DEV_ENV")
        .to_string();

    let mut is_dev_env = false;

    if dev_env == "dev" {
        is_dev_env = true;
    }

    // Where users land after authenticating, and the origin of every link in an
    // email. Trailing slashes are stripped so callers can append paths directly.
    let frontend_url = env::var("FRONTEND_URL")
        .expect("FRONTEND_URL must be set: it is the post-authentication redirect target")
        .trim_end_matches('/')
        .to_string();

    // The scheme decides whether the auth cookie may be sent over plain HTTP, so
    // the cookie is never more permissive than the frontend it belongs to.
    let cookie_secure = frontend_url.starts_with("https://");

    let cookie_domain = env::var("COOKIE_DOMAIN")
        .expect("COOKIE_DOMAIN must be set: it is the domain the auth cookie is scoped to");

    // Initialise Snowflake Generator
    let snowflake_generator = SnowflakeIdGenerator::new(1, 1);

    // Initialise S3 bucket
    let storage_bucket = Storage::init_bucket();

    // Initialise email credentials
    let email_credentials = ChaosEmail::setup_credentials();

    // Initialise the generated SpiceDB gRPC client
    let spicedb_endpoint =
        env::var("SPICEDB_GRPC_ENDPOINT").expect("SPICEDB_GRPC_ENDPOINT must be set");
    let spicedb_key = env::var("SPICEDB_KEY").expect("SPICEDB_KEY must be set");
    let spicedb_channel = Channel::from_shared(spicedb_endpoint)
        .expect("SPICEDB_GRPC_ENDPOINT must be a valid URI")
        .connect_lazy();
    let spicedb = PermissionsServiceClient::new(spicedb_channel);
    let spicedb_zedtoken = Arc::new(RwLock::new(None));
    let (spicedb_token_tx, spicedb_token_rx) = mpsc::unbounded_channel();

    // Required. `DBTransaction::commit` logs a failed SpiceDB write and returns
    // Ok, on the assumption that Sequin re-applies the change from Postgres. If
    // the secret were optional, a deployment could silently have no such
    // fallback and a failed revocation would leave the permission in place
    // indefinitely, so treat a missing secret as fatal.
    let sequin_webhook_secret = env::var("SEQUIN_WEBHOOK_SECRET")
        .expect("SEQUIN_WEBHOOK_SECRET must be set: it authenticates the Sequin webhook that repairs failed SpiceDB writes");

    // Add all data to AppState

    let state = AppState {
        db: pool,
        ctx,
        oauth2_client,
        encoding_key,
        decoding_key,
        jwt_header,
        jwt_validator,
        snowflake_generator,
        storage_bucket,
        is_dev_env,
        frontend_url,
        cookie_domain,
        cookie_secure,
        email_credentials,
        spicedb,
        spicedb_key,
        spicedb_zedtoken,
        spicedb_token_tx,
        sequin_webhook_secret,
    };

    (state, spicedb_token_rx)
}

/// Builds the Axum router and the shared application state.
///
/// # Returns
///
/// * `Router` with every route and the CORS layer applied
/// * `AppState` for background tasks (the router holds its own clone)
/// * `UnboundedReceiver<ZedToken>` for the token task, the only writer of
///   [`AppState::spicedb_zedtoken`]. Hand this to
///   `spicedb::apply_zedtokens`; if the receiver is dropped, tokens published
///   by write paths are silently lost.
pub async fn app() -> Result<(Router, AppState, UnboundedReceiver<ZedToken>), ChaosError> {
    let (state, spicedb_token_rx) = init_app_state().await;
    let state_clone = state.clone();

    // Comma-separated so each deployment lists only its own frontend origins,
    // rather than every environment's hostnames being compiled in.
    let allowed_origins = env::var("ALLOWED_ORIGINS")
        .expect("ALLOWED_ORIGINS must be set: comma-separated frontend origins allowed to call this API")
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(|origin| {
            origin
                .parse()
                .expect("ALLOWED_ORIGINS entries must be valid origins, e.g. http://localhost:3000")
        })
        .collect::<Vec<_>>();

    let cors = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::DELETE,
            Method::PUT,
            Method::PATCH,
        ])
        .allow_headers([
            header::ACCEPT,
            header::COOKIE,
            header::SET_COOKIE,
            header::CONTENT_TYPE,
        ])
        .allow_credentials(true)
        .allow_origin(allowed_origins);

    let router = Router::new()
        .route("/", get(|| async { "Join DevSoc! https://devsoc.app/" }))
        .route("/auth/google", get(google_auth_init))
        .route("/auth/logout", get(logout))
        .route("/api/auth/callback/google", get(google_callback))
        .route(
            "/api/v1/dev/super_admin_login",
            get(DevLoginHandler::dev_super_admin_login),
        )
        .route(
            "/api/v1/dev/org_admin_login",
            get(DevLoginHandler::dev_org_admin_login),
        )
        .route(
            "/api/v1/dev/user_login",
            get(DevLoginHandler::dev_user_login),
        )
        .route("/api/v1/user", get(UserHandler::get))
        .route("/api/v1/user/is_superuser", get(UserHandler::is_superuser))
        .route("/api/v1/user/name", patch(UserHandler::update_name))
        .route("/api/v1/user/pronouns", patch(UserHandler::update_pronouns))
        .route("/api/v1/user/gender", patch(UserHandler::update_gender))
        .route("/api/v1/user/zid", patch(UserHandler::update_zid))
        .route("/api/v1/user/degree", patch(UserHandler::update_degree))
        .route(
            "/api/v1/user/applications",
            get(ApplicationHandler::get_from_curr_user),
        )
        .route(
            "/api/v1/user/organisations",
            get(OrganisationHandler::get_all_for_user),
        )
        .route("/api/v1/organisation", post(OrganisationHandler::create))
        .route(
            "/api/v1/organisation/slug_check",
            post(OrganisationHandler::check_organisation_slug_availability),
        )
        .route(
            "/api/v1/organisation/:organisation_id",
            get(OrganisationHandler::get).delete(OrganisationHandler::delete),
        )
        .route(
            "/api/v1/organisation/:organisation_id/role",
            get(OrganisationHandler::get_user_role),
        )
        .route(
            "/api/v1/organisation/slug/:slug",
            get(OrganisationHandler::get_by_slug),
        )
        .route(
            "/api/v1/organisation/:organisation_id/campaign",
            post(OrganisationHandler::create_campaign),
        )
        .route(
            "/api/v1/organisation/:organisation_id/campaign/slug_check",
            post(OrganisationHandler::check_campaign_slug_availability),
        )
        .route(
            "/api/v1/organisation/:organisation_id/campaigns",
            get(OrganisationHandler::get_campaigns),
        )
        .route(
            "/api/v1/organisation/:organisation_id/email_template",
            post(OrganisationHandler::create_email_template),
        )
        .route(
            "/api/v1/organisation/:organisation_id/email_templates",
            get(OrganisationHandler::get_all_email_templates),
        )
        .route(
            "/api/v1/organisation/:organisation_id/logo",
            patch(OrganisationHandler::update_logo),
        )
        .route(
            "/api/v1/organisation/:organisation_id/members",
            get(OrganisationHandler::get_members).put(OrganisationHandler::update_members),
        )
        .route(
            "/api/v1/organisation/:organisation_id/user",
            post(OrganisationHandler::invite_user).delete(OrganisationHandler::remove_user),
        )
        .route(
            "/api/v1/organisation/:organisation_id/member",
            put(OrganisationHandler::update_member),
        )
        .route(
            "/api/v1/organisation/:organisation_id/admins",
            get(OrganisationHandler::get_admins).put(OrganisationHandler::update_admins),
        )
        .route(
            "/api/v1/organisation/:organisation_id/admin",
            delete(OrganisationHandler::remove_admin),
        )
        .route(
            "/api/v1/organisation/:organisation_id/users",
            get(OrganisationHandler::get_users),
        )
        .route(
            "/api/v1/organisation/:organisation_id/users",
            put(OrganisationHandler::get_users),
        )
        // Campaign Rating Categories
        .route(
            "/api/v1/campaign/:campaign_id/rating_category",
            post(RatingHandler::create_category),
        )
        .route(
            "/api/v1/campaign/:campaign_id/rating_categories",
            get(RatingHandler::get_categories_by_campaign),
        )
        .route(
            "/api/v1/campaign/:campaign_id/rating_category/:category_id",
            patch(RatingHandler::update_category).delete(RatingHandler::delete_category),
        )
        // Application Ratings (with comment and category scores)
        .route(
            "/api/v1/application/:application_id/rating",
            post(RatingHandler::create).get(RatingHandler::get_all_by_application),
        )
        .route(
            "/api/v1/rating/:rating_id",
            patch(RatingHandler::update_comment).delete(RatingHandler::delete),
        )
        .route(
            "/api/v1/rating/:rating_id/category",
            post(RatingHandler::create_category_rating_from_existing_application_rating),
        )
        .route(
            "/api/v1/rating/:rating_id/category/:category_rating_id",
            patch(RatingHandler::update_category_rating)
                .delete(RatingHandler::delete_category_rating),
        )
        .route(
            "/api/v1/campaign/:campaign_id/avg_ratings",
            get(ApplicationHandler::get_application_ratings_summary),
        )
        .route(
            "/api/v1/campaign/:campaign_id/role",
            post(CampaignHandler::create_role),
        )
        .route(
            "/api/v1/campaign/:campaign_id/role/:role_id/questions",
            get(QuestionHandler::get_all_by_campaign_and_role),
        )
        .route(
            "/api/v1/campaign/:campaign_id/roles",
            get(CampaignHandler::get_roles),
        )
        .route(
            "/api/v1/campaign/:campaign_id/applications",
            get(CampaignHandler::get_applications),
        )
        .route(
            "/api/v1/role/:role_id",
            get(RoleHandler::get)
                .patch(RoleHandler::update)
                .delete(RoleHandler::delete),
        )
        .route(
            "/api/v1/role/:role_id/applications",
            get(RoleHandler::get_applications),
        )
        .route(
            "/api/v1/campaign/:campaign_id",
            get(CampaignHandler::get)
                .put(CampaignHandler::update)
                .delete(CampaignHandler::delete),
        )
        .route(
            "/api/v1/campaign/:campaign_id/publish",
            patch(CampaignHandler::publish),
        )
        .route(
            "/api/v1/organisation/slug/:organisation_slug/campaign/slug/:campaign_slug",
            get(CampaignHandler::get_by_slugs),
        )
        .route("/api/v1/campaigns", get(CampaignHandler::get_all))
        .route(
            "/api/v1/campaign/:campaign_id/apply",
            post(ApplicationHandler::create_or_get),
        )
        .route(
            "/api/v1/campaign/:campaign_id/application/exists",
            get(ApplicationHandler::check_application_exists),
        )
        .route(
            "/api/v1/campaign/:campaign_id/question",
            post(QuestionHandler::create),
        )
        .route(
            "/api/v1/campaign/:campaign_id/question/:id",
            patch(QuestionHandler::update).delete(QuestionHandler::delete),
        )
        .route(
            "/api/v1/campaign/:campaign_id/questions/common",
            get(QuestionHandler::get_all_common_by_campaign),
        )
        .route(
            "/api/v1/campaign/:campaign_id/banner",
            patch(CampaignHandler::update_banner),
        )
        .route(
            "/api/v1/campaign/:campaign_id/attachments",
            get(CampaignHandler::get_attachments).patch(CampaignHandler::upload_attachments),
        )
        .route(
            "/api/v1/campaign/:campaign_id/attachment/:attachment_id",
            delete(CampaignHandler::delete_attachment),
        )
        .route(
            "/api/v1/campaign/:campaign_id/application",
            post(CampaignHandler::create_application),
        )
        .route(
            "/api/v1/campaign/:campaign_id/offer",
            post(CampaignHandler::create_offer),
        )
        .route(
            "/api/v1/campaign/:campaign_id/offers",
            get(CampaignHandler::get_offers),
        )
        .route(
            "/api/v1/application/:application_id",
            get(ApplicationHandler::get),
        )
        .route(
            "/api/v1/application/:application_id/inprogress",
            get(ApplicationHandler::get_in_progress),
        )
        .route(
            "/api/v1/application/:application_id/status",
            patch(ApplicationHandler::set_status),
        )
        .route(
            "/api/v1/application/:application_id/private",
            patch(ApplicationHandler::set_private_status),
        )
        .route(
            "/api/v1/application/:application_id/rolestatus/:campaign_role_id",
            put(RoleStatusHandler::update_role_status),
        )
        .route(
            "/api/v1/application/:application_id/rolestatus",
            get(RoleStatusHandler::get_role_statuses_for_application),
        )
        .route(
            "/api/v1/campaign/:campaign_id/rolestatus/:campaign_role_id",
            get(RoleStatusHandler::get_role_statuses_for_campaign_role),
        )
        .route(
            "/api/v1/campaign/:campaign_id/rolestatus",
            get(RoleStatusHandler::get_role_statuses_for_campaign),
        )
        .route(
            "/api/v1/application/:application_id/answers/common",
            get(AnswerHandler::get_all_common_by_application),
        )
        .route(
            "/api/v1/application/:application_id/questions_answers",
            get(ApplicationHandler::get_questions_and_answers),
        )
        .route(
            "/api/v1/application/:application_id/answer",
            post(AnswerHandler::create),
        )
        .route(
            "/api/v1/application/:application_id/role/:role_id/answers",
            get(AnswerHandler::get_all_by_application_and_role),
        )
        .route(
            "/api/v1/application/:application_id/roles",
            get(ApplicationHandler::get_roles).patch(ApplicationHandler::update_roles),
        )
        .route(
            "/api/v1/application/:application_id/submit",
            post(ApplicationHandler::submit),
        )
        .route(
            "/api/v1/application/:application_id/comment",
            post(CommentHandler::create_comment),
        )
        .route(
            "/api/v1/application/:application_id/comment/:comment_id",
            put(CommentHandler::edit_comment),
        )
        .route(
            "/api/v1/application/:application_id/comment/:comment_id",
            delete(CommentHandler::delete_comment),
        )
        .route(
            "/api/v1/application/:application_id/comment/:comment_id/read",
            patch(CommentHandler::mark_comment_read),
        )
        .route(
            "/api/v1/application/:application_id/comment/read_all",
            patch(CommentHandler::mark_all_comments_read),
        )
        .route(
            "/api/v1/application/:application_id/comment/unread_count",
            get(CommentHandler::get_unread_comment_count),
        )
        .route(
            "/api/v1/application/:application_id/comment",
            get(CommentHandler::get_comments_by_application),
        )
        .route(
            "/api/v1/answer/:answer_id",
            patch(AnswerHandler::update).delete(AnswerHandler::delete),
        )
        .route(
            "/api/v1/email_template/:template_id",
            get(EmailTemplateHandler::get)
                .patch(EmailTemplateHandler::update)
                .delete(EmailTemplateHandler::delete),
        )
        .route(
            "/api/v1/email_template/:template_id/duplicate",
            post(EmailTemplateHandler::duplicate),
        )
        .route(
            "/api/v1/offer/:offer_id",
            get(OfferHandler::get)
                .delete(OfferHandler::delete)
                .post(OfferHandler::reply),
        )
        .route(
            "/api/v1/offer/:offer_id/preview",
            get(OfferHandler::preview_email),
        )
        .route(
            "/api/v1/offer/:offer_id/send",
            post(OfferHandler::send_offer),
        )
        // change below, needs to also create offers.
        .route(
            "/api/v1/offer/:campaign_id/outcome-emails/queue",
            post(OfferHandler::queue_outcome_emails),
        )
        // Invite routes
        // - GET  /api/v1/invite/:code  -> invite details
        // - POST /api/v1/invite/:code  -> accept invite
        // Sequin CDC sink
        // - POST /api/v1/sequin/spicedb -> apply a batch of changed rows
        .route(
            "/api/v1/invite/:code",
            get(InviteHandler::get).post(InviteHandler::use_invite),
        )
        // Sequin's CDC sink, which converges SpiceDB with Postgres. Not
        // user-facing: it authenticates with a shared secret rather than a
        // session and is only ever called server-to-server.
        .route(
            "/api/v1/sequin/spicedb",
            post(SequinHandler::spicedb_webhook),
        )
        .layer(cors)
        .with_state(state);

    Ok((router, state_clone, spicedb_token_rx))
}
