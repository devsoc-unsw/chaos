# CHAOS Backend

CHAOS' backend is implemented in Rust and for data persistence, we use PostgreSQL.

## Table of Contents

- [Dev Setup](#dev-setup)
- [Code Structure](#code-structure)
- [Tech Stack](#tech-stack)


## Dev Setup

### Start the dev container

You need Docker with Compose 2.24 or later. From the root of the repository, run:

```sh
docker compose -f docker-compose.local.yml up -d --build --wait
```

This starts Postgres, SpiceDB, Sequin and a container with every tool the project needs. It also generates the SpiceDB bindings and runs the database migrations. The first run takes several minutes. The command returns when everything is ready.

You can run it again at any time, but `--build` can restart the dev container and stop what is running in it. Your files and data are kept. To start the containers again without that, leave out `--build`. You need it only when the `Dockerfile` changes.

In VS Code, **Dev Containers: Reopen in Container** starts the same containers.

### Run the project

Open a shell in the dev container:

```sh
docker compose -f docker-compose.local.yml exec dev-container bash
```

Then run each of these in its own shell:

- **Backend:** `cd backend/server && cargo run`, which serves <http://localhost:8080>.
- **Frontend:** `cd frontend-nextjs && bun install && bun run dev`, which serves <http://localhost:3000>.

### Seed the database

In the dev container, from `backend`, run:

```sh
./setup-admin-db-dev.sh <your-gmail>
```

This **deletes everything in your local database**, adds demo data, and gives your account the superuser role. To get an empty database instead, run `./reset-db-dev.sh`.

Permissions come from SpiceDB. Sequin fills it by calling the backend, so new permissions only take effect while the backend is running.

Don't drop the database by hand. That removes the replication slot Sequin reads from, and Sequin doesn't recover from it. If that has happened, [start again with empty data](#if-something-goes-wrong).

### Use your own settings

The containers start with placeholder settings from `.devcontainer/dev.env`. To sign in with Google, upload files or send email, put your real `GOOGLE_*`, `S3_*` and `SMTP_*` values in `backend/.env`, then run the `up` command again. The addresses and keys for Postgres, SpiceDB and Sequin always come from `docker-compose.local.yml`.

### If something goes wrong

- **`up` fails:** run `docker compose -f docker-compose.local.yml logs dev-container` to see which setup step failed.
- **The database is broken or was dropped, or an applied migration has changed or is missing** (for example, after switching branches)**:** run `docker compose -f docker-compose.local.yml down -v`, then the `up` command. This deletes all data in the containers, including build caches.
- **On Linux, `bun install` outside the container says permission denied:** run `sudo chown "$USER" frontend-nextjs/node_modules frontend-nextjs/.next`. Docker creates these empty folders as root.
- **A port is already in use:** stop the other program. The stack uses ports 3000, 5432, 5434, 7376, 8080, 8443 and 50051.

### Authentication
Some routes are only accessible by Users/Admins/SuperAdmins. To login your browser with a respective User/Admin/SuperAdmin cookie, [seed your database](#seed-the-database), and then call one of the following routes in your browser:
- **Normal User:** `/api/v1/dev/user_login`
- **Organisation Admin User:** `/api/v1/dev/org_admin_login`
- **Super Admin User:** `/api/v1/dev/super_admin_login`

## Code Structure

### Handler
The handler module takes care of request handling. It implements the framework or library we are using, invokes the
service functions and responds via HTTP  with their return values.

### Middleware
The middleware module contains middlewares, functions that run before or after the function handlers. A common use case
is authorization, where middleware is used to find the userId from the user's token.

### Models
Models are Rust structs that represent the data. There must be a struct for each table in the database, as well as a
struct to describe the fully joined data. E.g. A campaign struct with a array of questions, even though questions are
stored as rows in a separate table. These models implement all functions that conduct business logic on the respective
entity, and also interact with the database. This separation from request handling makes it easy to swap out any new
form of requests, but reuse the same logic functions.

### Service
The service module contains all helper functions. For example, functions for determining a user's authorization to
mutate an object are defined here.

#### Request Path
Request -> Middleware (optional) -> Handler -> Service -> Middleware (Optional) -> Response


## Tech Stack

### Web Server
- [Axum](https://github.com/tokio-rs/axum)

### Persistence
- [SQLx](https://github.com/launchbadge/sqlx) - Queries and Migrations
- PostgreSQL

### AuthN
- OAuth 2 (Google)

### AuthZ
- JWT

### Storage
- Object storage

### Working with SpiceDB in the backend
1. Make changes to the schema in `spicedb/schema.yaml`
2. Update the Rust version of policies and the schema in `server/src/spicedb/policies.rs` and `server/src/spicedb/schema.rs` respectively.
3. For any handler that mutates the DB state, make sure to also call the respective command to create a SpiceDB relationship. The `models/` directory functions should only interact with Postgres.