#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BASE="$(mktemp -d "${TMPDIR:-/tmp}/f-toolbox-fs-matrix.XXXXXX")"
SRC="$BASE/src"
IMG_EXT4="$BASE/ext4.img"
IMG_BTRFS="$BASE/btrfs.img"
MOUNTS=()
REQUIRE="${FS_MATRIX_REQUIRE:-0}"

log() { printf '\n== %s ==\n' "$*" >&2; }

cleanup() {
  for ((i = ${#MOUNTS[@]} - 1; i >= 0; i--)); do
    mp="${MOUNTS[$i]}"
    if mountpoint -q "$mp" 2>/dev/null; then
      sudo umount "$mp" 2>/dev/null || sudo umount -l "$mp" 2>/dev/null || true
    fi
  done
  rm -rf "$BASE"
}
trap cleanup EXIT

need_sudo() {
  if ! sudo -n true 2>/dev/null; then
    if [[ "$REQUIRE" == "1" ]]; then
      echo "error: passwordless sudo is required for the filesystem matrix" >&2
      exit 1
    fi
    echo "skipping filesystem matrix: passwordless sudo is unavailable" >&2
    exit 0
  fi
}

prepare_images() {
  truncate -s 512M "$IMG_EXT4"
  mkfs.ext4 -q -F "$IMG_EXT4"
  truncate -s 512M "$IMG_BTRFS"
  mkfs.btrfs -q -f "$IMG_BTRFS" >/dev/null
}

mount_fs() {
  local fs=$1 dir=$2
  mkdir -p "$dir"
  case "$fs" in
    tmpfs) sudo mount -t tmpfs -o size=512m tmpfs "$dir" ;;
    ext4) sudo mount -o loop "$IMG_EXT4" "$dir" ;;
    btrfs) sudo mount -o loop "$IMG_BTRFS" "$dir" ;;
    *) echo "unknown fs: $fs" >&2; exit 1 ;;
  esac
  MOUNTS+=("$dir")
  sudo chown "$(id -u):$(id -g)" "$dir"
}

umount_fs() {
  local dir=$1
  if mountpoint -q "$dir" 2>/dev/null; then
    sudo umount "$dir"
  fi
}

run_fs_tests() {
  TMPDIR="$SRC" cargo test --locked --offline --quiet
}

FFIND_BIN="$ROOT/target/debug/ffind"

need_sudo
log "building test binaries"
cargo build --locked --quiet
cargo test --no-run --locked --quiet
prepare_images

for fs in tmpfs ext4 btrfs; do
  log "matrix: tests with TMPDIR on $fs"
  mount_fs "$fs" "$SRC"
  run_fs_tests
  umount_fs "$SRC"
done

log "matrix: root-owned files + one-file-system (ext4 with nested tmpfs)"
mount_fs ext4 "$SRC"
TREE="$SRC/tree"
sudo mkdir -p "$TREE"
printf 'outside\n' | sudo tee "$TREE/outside.txt" >/dev/null
out=$(sudo "$FFIND_BIN" --json "outside" "$TREE")
printf '%s\n' "$out" | grep -q 'outside.txt'
echo "root read ok" >&2

TREE2="$SRC/tree2"
sudo mkdir -p "$TREE2/mnt"
printf 'keep\n' | sudo tee "$TREE2/keep.txt" >/dev/null
mount_fs tmpfs "$TREE2/mnt"
printf 'inside\n' | sudo tee "$TREE2/mnt/inside.txt" >/dev/null
"$FFIND_BIN" --one-file-system -t f "" "$TREE2" >"$BASE/out_xdev.txt"
grep -q 'keep.txt' "$BASE/out_xdev.txt"
if grep -q 'inside.txt' "$BASE/out_xdev.txt"; then
  echo "error: --one-file-system descended into nested mount" >&2
  exit 1
fi
echo "one-file-system skip ok" >&2
umount_fs "$TREE2/mnt"
umount_fs "$SRC"

echo "filesystem matrix passed: ext4/tmpfs/btrfs, normal user + root" >&2
