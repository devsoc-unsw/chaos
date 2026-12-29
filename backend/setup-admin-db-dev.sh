#!/bin/sh

# THIS SCRIPT ASSUMES THAT THE DB CONTAINER IS RUNNING.
#
# Usage: ./setup-admin-db-dev.sh <email>
# Example: ./setup-admin-db-dev.sh peter@gmail.com
#
# WARNING: this deletes every row in DATABASE_URL without asking first.

if [ $# -ne 1 ] || [ -z "$1" ]; then
  echo "Usage: $0 <email>" >&2
  echo "Example: $0 peter@gmail.com" >&2
  exit 1
fi

cd "$(dirname "$(realpath "$0")")" || exit 1
./reset-db-dev.sh || exit 1

cd database-seeding || exit 1
cargo run -- --email "$1" || exit 1

echo "\nAdmin account set up successfully!\n"
