#!/usr/bin/env sh
# Create a disk image for persistent /etc and /root. Usage: make-disk.sh [FILE] [SIZE]
# For a real disk or USB partition run instead:  sudo mkfs.ext4 -L MOOPERSIST /dev/sdXN
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FILE="${1:-$ROOT_DIR/build/persist.img}"
SIZE="${2:-256M}"
PATH="$PATH:/usr/sbin:/sbin"

if [ -e "$FILE" ]; then
    echo "Error: $FILE already exists; not overwriting it" >&2
    exit 1
fi
mkdir -p "$(dirname "$FILE")"
truncate -s "$SIZE" "$FILE"
mkfs.ext4 -q -L MOOPERSIST "$FILE"
echo "Created $FILE ($SIZE, ext4, label MOOPERSIST)"
