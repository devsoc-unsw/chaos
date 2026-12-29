#!/bin/bash
# The dev container's command: set up the checkout, then idle so that shells can
# attach. Every step is safe to repeat. A failed step exits the container, which
# `docker compose up --wait` reports as an error.
set -euo pipefail

ready=/tmp/setup-complete
rm -f "$ready"

# A Linux bind mount keeps the host's ownership, so give `dev` the owner's ids.
# Docker Desktop maps ownership itself, so there is nothing to do there.
read -r uid gid < <(stat -c '%u %g' .)
if [ "$uid" != 0 ] && [ "$uid" != "$(id -u)" ]; then
    echo "Remapping dev to $uid:$gid"
    # Edits /etc/passwd because usermod refuses while dev has running processes.
    exec sudo -E bash -euc '
        find /home/dev -xdev -exec chown -h "$1:$2" {} +
        groupmod --non-unique --gid "$2" dev
        sed -i -E "s/^dev:x:[0-9]+:[0-9]+:/dev:x:$1:$2:/" /etc/passwd
        exec env HOME=/home/dev PATH="$3" \
            setpriv --reuid "$1" --regid "$2" --init-groups bash "$0"
    ' "$0" "$uid" "$gid" "$PATH"
fi

if [ ! -w . ]; then
    echo "The checkout is not writable by dev. Rootless Docker is not supported." >&2
    exit 1
fi

# Docker creates the mount points of new named volumes as root.
sudo find ~/.cargo/registry "$CARGO_TARGET_DIR" \
    frontend-nextjs/node_modules frontend-nextjs/.next \
    -maxdepth 0 ! -user dev -exec chown -R dev:dev {} +

cd backend

# buf empties the output directory first, so the marker exists only after a
# complete run.
generated=server/src/spicedb/generated
if [ ! "$generated/.complete" -nt buf.gen.yaml ]; then
    echo "Generating SpiceDB bindings"
    buf generate buf.build/authzed/api --include-imports --template buf.gen.yaml
    touch "$generated/.complete"
fi

echo "Migrating the database"
sqlx database create
sqlx migrate run

touch "$ready"
echo "Dev container ready"
exec sleep infinity
