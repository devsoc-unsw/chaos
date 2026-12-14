//! Phase 0: checks that the integration test harness itself works.

mod common;

use sqlx::PgPool;

/// Every migration in `backend/migrations` is applied, and all succeeded.
#[sqlx::test(migrations = "../migrations")]
async fn migrations_apply_cleanly(pool: PgPool) {
    let on_disk = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../migrations"))
        .expect("read migrations dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "sql"))
        .count() as i64;

    let (applied, failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE NOT success) FROM _sqlx_migrations",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    assert_eq!(applied, on_disk, "every migration file is applied");
    assert_eq!(failed, 0, "no migration failed");
}

/// The fixtures build one consistent campaign: roles and the application
/// belong to the same campaign, and the submitted preferences sum to 100.
#[sqlx::test(migrations = "../migrations")]
async fn fixtures_create_consistent_campaign(pool: PgPool) {
    let campaign_id = common::seed_campaign(&pool).await;
    let marketing = common::seed_role(&pool, campaign_id, "Marketing").await;
    let events = common::seed_role(&pool, campaign_id, "Events").await;
    let user_id = common::seed_user(&pool).await;
    let application_id = common::seed_application(
        &pool,
        campaign_id,
        user_id,
        &[(marketing, 60), (events, 40)],
    )
    .await;

    let (submitted, status): (bool, String) =
        sqlx::query_as("SELECT submitted, status::text FROM applications WHERE id = $1")
            .bind(application_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(submitted);
    assert_eq!(status, "Pending");

    let roles: Vec<(i64, i32, String)> = sqlx::query_as(
        "SELECT ar.campaign_role_id, ar.preference_percentage, ar.role_status::text
         FROM application_roles ar
         JOIN campaign_roles cr ON cr.id = ar.campaign_role_id
         JOIN applications a ON a.id = ar.application_id
         WHERE ar.application_id = $1 AND cr.campaign_id = a.campaign_id
         ORDER BY ar.preference_percentage DESC",
    )
    .bind(application_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        roles,
        vec![
            (marketing, 60, "Pending".to_string()),
            (events, 40, "Pending".to_string()),
        ]
    );
}

/// Inserts a fixed user into an empty database. Run by two tests: if the
/// databases were shared, one would find the other's row or hit the unique
/// email index.
async fn assert_fresh_database(pool: &PgPool) {
    let (before,): (i64,) = sqlx::query_as("SELECT count(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(before, 0, "database starts empty");

    sqlx::query("INSERT INTO users (id, email, name) VALUES (1, 'same@example.com', 'Same')")
        .execute(pool)
        .await
        .expect("insert succeeds in a fresh database");
}

/// Each `#[sqlx::test]` gets its own database (see the companion test).
#[sqlx::test(migrations = "../migrations")]
async fn sqlx_test_databases_are_isolated(pool: PgPool) {
    assert_fresh_database(&pool).await;
}

/// Companion to `sqlx_test_databases_are_isolated`: inserts the same row.
#[sqlx::test(migrations = "../migrations")]
async fn sqlx_test_databases_are_isolated_companion(pool: PgPool) {
    assert_fresh_database(&pool).await;
}
