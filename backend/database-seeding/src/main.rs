use crate::seeder::*;
use clap::Parser;
pub mod seeder;

/// Seed data for development use
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// Your Google account email - will be used to provide Organisation Admin & SuperUser privileges
    #[arg(short, long)]
    pub email: String,
}

#[tokio::main]
async fn main() {
    // Env vars may be set without a .env file, e.g. via Docker.
    if let Err(error) = dotenvy::dotenv() {
        assert!(error.not_found(), "Could not load .env: {error}");
    }
    let args = Args::parse();

    let seeder = init().await;

    seed_database(args.email.to_lowercase(), seeder).await;
}
