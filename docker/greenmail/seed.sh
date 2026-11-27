#!/bin/sh
# Loads the seed messages (docker/greenmail/seed/*.eml) into the INBOX of the GreenMail test
# account over IMAP APPEND. Needs curl and a running GreenMail:
#
#   docker compose -f docker/greenmail/compose.yml up -d
#   sh docker/greenmail/seed.sh
#
# The INBOX is emptied first, so running the script twice does not duplicate mail.
# Environment overrides: GREENMAIL_HOST, GREENMAIL_IMAP_PORT, GREENMAIL_USER, GREENMAIL_PASSWORD.
set -eu

host="${GREENMAIL_HOST:-127.0.0.1}"
port="${GREENMAIL_IMAP_PORT:-3143}"
user="${GREENMAIL_USER:-gleaner}"
password="${GREENMAIL_PASSWORD:-gleaner-test}"
seed_dir="$(cd "$(dirname "$0")" && pwd)/seed"
url="imap://${host}:${port}/INBOX"

imap() {
    curl --silent --show-error --fail --user "${user}:${password}" "$@"
}

# Empty the INBOX. Fails harmlessly when it is already empty.
imap --url "$url" -X 'STORE 1:* +FLAGS (\Deleted)' >/dev/null 2>&1 || true
imap --url "$url" -X 'EXPUNGE' >/dev/null 2>&1 || true

cr="$(printf '\r')"
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT

count=0
for file in "$seed_dir"/*.eml; do
    # The files have LF line endings (and curl cannot convert while appending); IMAP wants CRLF.
    tr -d '\r' <"$file" | sed "s/\$/${cr}/" >"$tmp"
    imap --url "$url" --upload-file "$tmp"
    count=$((count + 1))
    echo "loaded $(basename "$file")"
done
echo "seeded ${count} messages into ${user}@${host}:${port}"
