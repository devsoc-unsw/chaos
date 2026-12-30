#!/bin/sh

# THIS SCRIPT ASSUMES THAT THE DB CONTAINER IS RUNNING.
#
# WARNING: this deletes every row in DATABASE_URL without asking first.

# sqlx finds .env and migrations/ from the current directory.
cd "$(dirname "$(realpath "$0")")" || exit 1

# psql does not read .env, and would fall back to some other local database.
if [ -z "$DATABASE_URL" ] && [ -f .env ]; then
  # The first entry wins, as it does for the seeder. A value that needs escapes
  # or substitution is refused, because a misread would empty another database.
  DATABASE_URL="$(tr -d '\r' <.env |
    sed -nE 's/^[[:space:]]*(export[[:space:]]+)?DATABASE_URL[[:space:]]*=[[:space:]]*//p' |
    head -n 1 |
    sed -nE \
      -e 's/^"([^"\$]*)"[[:space:]]*(#.*)?$/\1/p' -e t \
      -e "s/^'([^']*)'[[:space:]]*(#.*)?\$/\\1/p" -e t \
      -e 's/[[:space:]]+(#.*)?$//' \
      -e "/[\"'\\\$[:space:]]/!p")"
fi
export DATABASE_URL="${DATABASE_URL:?must be set, or be a plain value in backend/.env}"

command -v psql >/dev/null || { echo "psql is not installed." >&2; exit 1; }

echo "Creating the database..."
sqlx database create || exit 1
echo "Running the migrations..."
if ! sqlx migrate run; then
  cat >&2 <<'MSG'

If a migration that was already applied has changed or is missing, start again
with an empty database. From the root of the repository, run:
  docker compose -f docker-compose.local.yml down -v
  docker compose -f docker-compose.local.yml up -d --build --wait
MSG
  exit 1
fi

# Delete the rows instead of dropping the database. A drop also destroys the
# replication slot and publication, and Sequin does not recover from losing
# them. Row deletes replicate, so Sequin removes the old rows' relationships
# from SpiceDB. TRUNCATE sends no per-row changes.
echo "Deleting every row..."
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -q <<'SQL' || exit 1
DO $$
DECLARE
    t regclass;
BEGIN
    -- Skip foreign key checks, so the order of the tables does not matter.
    -- Only a superuser can set this, such as the postgres role.
    SET LOCAL session_replication_role = replica;
    FOR t IN
        SELECT format('%I.%I', schemaname, tablename)::regclass
        FROM pg_tables
        WHERE schemaname = 'public' AND tablename <> '_sqlx_migrations'
    LOOP
        EXECUTE format('DELETE FROM %s', t);
    END LOOP;
END $$;
SQL

echo "\nDatabase reset successfully!\n"
