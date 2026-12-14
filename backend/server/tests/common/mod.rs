//! Shared fixtures for server integration tests.
//!
//! Each `#[sqlx::test]` gets its own fresh database with every migration
//! applied, so fixtures insert directly with plain SQL and return the new ids.
//! Interview fixtures (`seed_director`, `seed_weekly`, `seed_booking`) are
//! added with the Phase 1 schema they depend on.

#![allow(dead_code)]

use sqlx::PgPool;
use std::sync::atomic::{AtomicI64, Ordering};

/// Source of unique ids for fixture rows. Starts high so ids are clearly
/// fixture ids, and is shared across tests, which is harmless because each
/// test has its own database.
static NEXT_ID: AtomicI64 = AtomicI64::new(1_000_000);

/// Returns a new id, unique within this test binary.
pub fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Inserts a user and returns its id. The email is derived from the id, so
/// repeated calls never collide on the unique email index.
pub async fn seed_user(pool: &PgPool) -> i64 {
    let id = next_id();
    sqlx::query("INSERT INTO users (id, email, name) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(format!("user{id}@example.com"))
        .bind(format!("User {id}"))
        .execute(pool)
        .await
        .expect("seed_user");
    id
}

/// Inserts an organisation and returns its id.
pub async fn seed_organisation(pool: &PgPool) -> i64 {
    let id = next_id();
    sqlx::query(
        "INSERT INTO organisations (id, slug, name, contact_email) VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(format!("org-{id}"))
    .bind(format!("Organisation {id}"))
    .bind(format!("org{id}@example.com"))
    .execute(pool)
    .await
    .expect("seed_organisation");
    id
}

/// Inserts a new organisation and a published campaign in it, open from a day
/// ago to thirty days from now. Returns the campaign id.
pub async fn seed_campaign(pool: &PgPool) -> i64 {
    let organisation_id = seed_organisation(pool).await;
    let id = next_id();
    sqlx::query(
        "INSERT INTO campaigns (id, organisation_id, slug, name, starts_at, ends_at, published)
         VALUES ($1, $2, $3, $4, now() - interval '1 day', now() + interval '30 days', true)",
    )
    .bind(id)
    .bind(organisation_id)
    .bind(format!("campaign-{id}"))
    .bind(format!("Campaign {id}"))
    .execute(pool)
    .await
    .expect("seed_campaign");
    id
}

/// Inserts a role (port) in the given campaign and returns its id.
pub async fn seed_role(pool: &PgPool, campaign_id: i64, name: &str) -> i64 {
    let id = next_id();
    sqlx::query(
        "INSERT INTO campaign_roles (id, campaign_id, name, min_available, max_available, finalised)
         VALUES ($1, $2, $3, 1, 2, false)",
    )
    .bind(id)
    .bind(campaign_id)
    .bind(name)
    .execute(pool)
    .await
    .expect("seed_role");
    id
}

/// Inserts a submitted application by `user_id` to `campaign_id`, applying for
/// each `(campaign_role_id, preference_percentage)` in `roles_with_prefs`.
/// The percentages must sum to 100, which the database checks on submit.
/// Returns the application id.
pub async fn seed_application(
    pool: &PgPool,
    campaign_id: i64,
    user_id: i64,
    roles_with_prefs: &[(i64, i32)],
) -> i64 {
    let id = next_id();
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("INSERT INTO applications (id, campaign_id, user_id) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(campaign_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .expect("seed_application: application");
    for (campaign_role_id, preference_percentage) in roles_with_prefs {
        sqlx::query(
            "INSERT INTO application_roles (application_id, campaign_role_id, preference_percentage)
             VALUES ($1, $2, $3)",
        )
        .bind(id)
        .bind(campaign_role_id)
        .bind(preference_percentage)
        .execute(&mut *tx)
        .await
        .expect("seed_application: role");
    }
    sqlx::query("UPDATE applications SET submitted = true WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .expect("seed_application: submit");
    tx.commit().await.expect("commit");
    id
}
