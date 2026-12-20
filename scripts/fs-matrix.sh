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

for module in ntfs3 exfat xfs fuse; do
  sudo modprobe "$module" >/dev/null 2>&1 || true
done

COMPAT_TESTED=()

test_compat_fs() {
  local fs=$1
  local img="$BASE/$fs.img" mnt="$BASE/mnt-$fs"
  local mkfs_cmd="" type="$fs" mount_opts="" size="128M"
  case "$fs" in
    ntfs3)
      mkfs_cmd="mkfs.ntfs -F -Q"
      mount_opts="uid=$(id -u),gid=$(id -g),umask=022"
      ;;
    ntfs-3g)
      type="ntfs-3g"
      mkfs_cmd="mkfs.ntfs -F -Q"
      mount_opts="uid=$(id -u),gid=$(id -g),umask=022"
      ;;
    exfat)
      mkfs_cmd="mkfs.exfat"
      mount_opts="uid=$(id -u),gid=$(id -g),umask=022"
      ;;
    vfat)
      mkfs_cmd="mkfs.vfat"
      mount_opts="uid=$(id -u),gid=$(id -g),umask=022"
      ;;
    xfs)
      mkfs_cmd="mkfs.xfs -f"
      size="512M"
      ;;
    *)
      echo "unknown compat fs: $fs" >&2
      exit 1
      ;;
  esac

  local mkfs_bin=${mkfs_cmd%% *}
  if ! command -v "$mkfs_bin" >/dev/null 2>&1; then
    echo "skip $fs: $mkfs_bin is not installed" >&2
    return 0
  fi
  truncate -s "$size" "$img"
  if ! $mkfs_cmd "$img" >/dev/null 2>&1; then
    echo "skip $fs: $mkfs_cmd failed" >&2
    return 0
  fi
  mkdir -p "$mnt"
  if ! sudo mount -t "$type" -o "loop${mount_opts:+,$mount_opts}" "$img" "$mnt" >/dev/null 2>&1; then
    echo "skip $fs: mount -t $type is unavailable" >&2
    return 0
  fi
  MOUNTS+=("$mnt")
  sudo chown "$(id -u):$(id -g)" "$mnt" 2>/dev/null || true

  local tree="$mnt/tree"
  mkdir -p "$tree/sub/deep" "$tree/empty-dir" "$tree/System Volume Information"
  printf 'alpha\nbeta\n' > "$tree/file.txt"
  printf 'rust\n' > "$tree/sub/deep/MAIN.RS"
  : > "$tree/zero.bin"
  printf 'ignored\n' > "$tree/System Volume Information/tracking.txt"

  local symlink_ok=0
  if ln -s sub "$tree/link" 2>/dev/null; then
    symlink_ok=1
    ln -s .. "$tree/sub/up" 2>/dev/null || true
  fi

  local out
  out=$("$FFIND_BIN" --json -e rs "$tree")
  grep -q '"type":"file"' <<<"$out"
  grep -q 'MAIN.RS' <<<"$out"

  out=$("$FFIND_BIN" --json -t d -m 2 deep "$tree")
  grep -q '"type":"directory"' <<<"$out"

  out=$("$FFIND_BIN" --json txt "$tree")
  grep -q 'file.txt' <<<"$out"
  if grep -q 'tracking.txt' <<<"$out"; then
    echo "error: $fs: smart ignore did not skip System Volume Information" >&2
    exit 1
  fi

  out=$("$FFIND_BIN" --json --hash --hash-algo sha256 -e rs "$tree")
  local expected_sha
  expected_sha=$(printf 'rust\n' | sha256sum | awk '{print $1}')
  grep -q "$expected_sha" <<<"$out"

  out=$("$FFIND_BIN" --json --lines -e rs "$tree")
  grep -q '"lines":1' <<<"$out"

  out=$("$FFIND_BIN" --json --empty "$tree")
  grep -q 'zero.bin' <<<"$out"
  grep -q 'empty-dir' <<<"$out"

  out=$("$FFIND_BIN" --json --size +5 file "$tree")
  grep -q 'file.txt' <<<"$out"

  out=$("$FFIND_BIN" --json --owner "$(id -u)" file "$tree")
  grep -q 'file.txt' <<<"$out"

  printf 'tree\n' > "$BASE/$fs.roots"
  out=$(cd "$mnt" && "$FFIND_BIN" --json --files-from "$BASE/$fs.roots" -e rs)
  grep -q 'MAIN.RS' <<<"$out"

  if [ "$symlink_ok" -eq 1 ]; then
    out=$(timeout 20 "$FFIND_BIN" -L -e rs "$tree")
    grep -q 'MAIN.RS' <<<"$out"
  fi

  out=$("$FFIND_BIN" -l -m 3 "" "$tree")
  grep -q 'MAIN.RS' <<<"$out"

  echo "$fs ok" >&2
  COMPAT_TESTED+=("$fs")
  sudo umount "$mnt" 2>/dev/null || true
}

for fs in ntfs3 ntfs-3g exfat vfat xfs; do
  log "compat: $fs"
  test_compat_fs "$fs"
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

echo "filesystem matrix passed: ext4/tmpfs/btrfs + ${COMPAT_TESTED[*]:-no optional fs}, normal user + root" >&2
