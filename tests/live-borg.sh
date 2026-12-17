#!/usr/bin/env bash
# keel live test — multi-method (btrfs stream + borg) on a scratch subvolume.
#
# SAFE BY DESIGN:
#   - uses a throwaway subvolume /keel-live (deleted at the end)
#   - uses throwaway borg repo /tmp/borg-keel-test + passphrase /tmp/keel-bp-test
#   - destination is a scratch dir /tmp/keel-live-dest (NOT your backups tree)
#   - cleans up after itself (including on failure)
#
# Needs root (snapshots + btrfs). Run:  sudo bash tests/live-borg.sh
set -u

KEEL="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/target/debug/keel"
SNAP="/keel-live"
DEST="/tmp/keel-live-dest"
REPO="/tmp/borg-keel-test"
BP="/tmp/keel-bp-test"
RECV="/keel-live-recv"   # must be on a btrfs fs (/tmp is not btrfs)
PROFILE="/tmp/keel-live-profile.yaml"
EXT1="/tmp/keel-borg-ext1"
EXT2="/tmp/keel-borg-ext2"
TAR_SRC="/tmp/keel-tarsrc"
REPO_TAR="/tmp/borg-keel-test-tar"
TAR_PROFILE="/tmp/keel-tar-profile.yaml"
EXT3="/tmp/keel-tar-ext3"
EXT4="/tmp/keel-borg-ext4"
FAIL=0

cleanup() {
    btrfs subvolume delete "$SNAP" 2>/dev/null
    # received subvolumes must be deleted as subvolumes before rm -rf
    local sv
    while IFS= read -r sv; do btrfs subvolume delete "$sv" 2>/dev/null; done < <(find "$RECV" -type d 2>/dev/null)
    rm -rf "$DEST" "$REPO" "$BP" "$RECV" "$PROFILE" "$EXT1" "$EXT2" \
           "$TAR_SRC" "$REPO_TAR" "$TAR_PROFILE" "$EXT3" "$EXT4"
}
trap cleanup EXIT

# --- scratch directories (keel requires the destination to exist) ---------
mkdir -p "$DEST" "$RECV"

step() { echo; echo "=== $* ==="; }
check() { if [ "$1" -ne 0 ]; then echo "❌ FAIL: $2"; FAIL=1; else echo "✔ $2"; fi; }

command -v "$KEEL" >/dev/null || { echo "keel binary not found at $KEEL (run cargo build first)"; exit 2; }
[ "$(id -u)" = 0 ] || { echo "this test needs root: sudo bash $0"; exit 2; }

# --- scratch subvolume with known data ------------------------------------
btrfs subvolume delete "$SNAP" 2>/dev/null
btrfs subvolume create "$SNAP"
printf 'keel live test %s\n' "$(date -u)" > "$SNAP/hello.txt"
dd if=/dev/urandom of="$SNAP/blob.bin" bs=1M count=8 status=none
orig_sha=$(sha256sum "$SNAP/hello.txt" | cut -d' ' -f1)

# --- profile: one source, BOTH methods, borg bootstrap (no repo, no bp yet)
cat > "$PROFILE" <<EOF
name: keel-live-test
destination:
  candidates: []
  mount_point: $DEST
  backups_dir: backups
sources:
  - name: live
    path: $SNAP
    category: extra
    methods: [btrfs, borg]
methods:
  borg:
    repo: $REPO
    passphrase_file: $BP
    compression: zstd,6
    keep_daily: 1
    keep_weekly: 0
    keep_monthly: 0
engines:
  zstd_level: 6
retention:
  keep: 2
EOF

# --- run 1 -----------------------------------------------------------------
step "keel run #1 (btrfs + borg, passphrase bootstrap)"
"$KEEL" run --profile "$PROFILE" --yes
check $? "run #1 exit code"

DAY="$DEST/backups/$(date -u +%F)/$(hostname -s)"
STREAM="$DAY/extra/live.zst"

step "verify stream artifact"
[ -f "$STREAM" ]; check $? "stream file exists ($STREAM)"
zstd -tq "$STREAM"; check $? "zstd integrity of stream"

step "verify stream content (btrfs receive)"
zstd -dc "$STREAM" | btrfs receive "$RECV"
check "${PIPESTATUS[1]}" "btrfs receive"
received=$(find "$RECV" -name hello.txt | head -1)
[ -n "$received" ]; check $? "hello.txt inside received subvolume"
if [ -n "$received" ]; then
    got_sha=$(sha256sum "$received" | cut -d' ' -f1)
    [ "$got_sha" = "$orig_sha" ]; check $? "content matches original (sha256)"
fi

step "verify manifest"
grep -q "ok: true" "$DAY/manifest.yaml"; check $? "manifest lists ok methods"
grep -q "archive: " "$DAY/manifest.yaml"; check $? "manifest lists borg archive"
grep -q "bootstrapped" "$DAY/manifest.yaml" 2>/dev/null || true

step "verify borg repo + bootstrap passphrase file"
[ -f "$BP" ]; check $? "passphrase file created"
stat -c '%a' "$BP" | grep -q 400; check $? "passphrase file is 0400"
list1=$(BORG_PASSPHRASE="$(cat "$BP")" BORG_RELOCATED_REPO_ACCESS_IS_OK=yes borg list --short "$REPO" 2>/dev/null)
echo "$list1"
n1=$(echo "$list1" | grep -c 'live-[0-9]')
[ "$n1" -ge 1 ]; check $? "repo has >=1 archive (found $n1)"

step "verify borg content (extract)"
# borg stores paths relative to the filesystem root (keel-live/hello.txt),
# so extract the whole archive to a scratch dir and locate the file
arch1=$(echo "$list1" | grep 'live-[0-9]' | tail -1)
EXT1="/tmp/keel-borg-ext1"
rm -rf "$EXT1"; mkdir -p "$EXT1"
# borg extract restores into the CWD (extra args are filters, not a target)
(cd "$EXT1" && BORG_PASSPHRASE="$(cat "$BP")" BORG_RELOCATED_REPO_ACCESS_IS_OK=yes borg extract "$REPO::$arch1" >/dev/null 2>&1)
out=$(find "$EXT1" -name hello.txt 2>/dev/null | head -1 | xargs -r cat)
echo "$out"
[ "$out" = "$(cat "$SNAP/hello.txt")" ]; check $? "borg-extracted hello.txt matches original"
rm -rf "$EXT1"

# --- run 2 (same day → exercises the keep-within=1d same-day safety net) ----
sleep 2   # archive names carry seconds — guarantee distinct names
step "keel run #2 (keep-within=1d: run 1's archive must SURVIVE, expect 2)"
"$KEEL" run --profile "$PROFILE" --yes
check $? "run #2 exit code"

list2=$(BORG_PASSPHRASE="$(cat "$BP")" BORG_RELOCATED_REPO_ACCESS_IS_OK=yes borg list --short "$REPO" 2>/dev/null)
echo "$list2"
n2=$(echo "$list2" | grep -c 'live-[0-9]')
# df7f29:1 — borg's period rules keep only the newest archive per day, so
# without --keep-within=1d run 2's own prune would delete run 1's same-day
# archive (keep_daily=1 → exactly 1 left). With the safety flag both survive.
[ "$n2" -eq 2 ]; check $? "both same-day archives survive prune (keep-within=1d, found $n2)"
arch2=$(echo "$list2" | grep 'live-[0-9]' | tail -1)
EXT2="/tmp/keel-borg-ext2"
rm -rf "$EXT2"; mkdir -p "$EXT2"
(cd "$EXT2" && BORG_PASSPHRASE="$(cat "$BP")" BORG_RELOCATED_REPO_ACCESS_IS_OK=yes borg extract "$REPO::$arch2" >/dev/null 2>&1)
out2=$(find "$EXT2" -name hello.txt 2>/dev/null | head -1 | xargs -r cat)
[ "$out2" = "$(cat "$SNAP/hello.txt")" ]; check $? "retained archive still readable"
rm -rf "$EXT2"

# --- tar engine on a NON-btrfs tree (any filesystem) ------------------------
mkdir -p "$TAR_SRC/a" "$TAR_SRC/blobs" "$TAR_SRC/ollama-models/blobs" "$TAR_SRC/x/blobs"
cp "$SNAP/hello.txt" "$TAR_SRC/a/hello.txt"
echo junk  > "$TAR_SRC/blobs/j.bin"
echo junk2 > "$TAR_SRC/ollama-models/blobs/deep.bin"
echo junk3 > "$TAR_SRC/x/blobs/n.bin"
cat > "$TAR_PROFILE" <<EOF
name: keel-live-test-tar
destination:
  candidates: []
  mount_point: $DEST
  backups_dir: backups
sources:
  - name: tarsrc
    path: $TAR_SRC
    category: extra
    methods: [tar, borg]
    excludes: ["**/blobs"]
methods:
  borg:
    repo: $REPO_TAR
    passphrase_file: $BP
    compression: zstd,6
    keep_daily: 2
    keep_weekly: 0
    keep_monthly: 0
engines:
  zstd_level: 6
retention:
  keep: 2
EOF

step "keel tar run (non-btrfs tree + excludes, tar + borg)"
"$KEEL" run --profile "$TAR_PROFILE" --yes
check $? "tar run exit code"

TARTAR="$DEST/backups/$(date -u +%F)/$(hostname -s)/extra/tarsrc.tar.zst"
[ -f "$TARTAR" ]; check $? "tar artifact exists ($TARTAR)"
zstd -tq "$TARTAR"; check $? "zstd integrity of tar artifact"

tlst=$(zstd -dc "$TARTAR" | tar -t 2>/dev/null | sort)
echo "$tlst"
echo "$tlst" | grep -q 'a/hello.txt'; check $? "tar contains a/hello.txt"
! echo "$tlst" | grep -q 'blobs'; check $? "tar excluded all **/blobs (top-level, nested, ollama-models/blobs)"

rm -rf "$EXT3"; mkdir -p "$EXT3"
tar -xf "$TARTAR" -C "$EXT3"
out3=$(find "$EXT3" -name hello.txt 2>/dev/null | head -1 | xargs -r cat)
[ "$out3" = "$(cat "$SNAP/hello.txt")" ]; check $? "tar-extracted hello.txt matches original"
[ -z "$(find "$EXT3" -path '*blobs*' 2>/dev/null)" ]; check $? "no blobs dirs in extracted tar tree"
rm -rf "$EXT3"

tlist=$(BORG_PASSPHRASE="$(cat "$BP")" BORG_RELOCATED_REPO_ACCESS_IS_OK=yes borg list --short "$REPO_TAR" 2>/dev/null)
echo "$tlist"
tarch=$(echo "$tlist" | grep -i 'tarsrc-[0-9]' | tail -1)
[ -n "$tarch" ]; check $? "borg repo has tarsrc archive"
tarchfiles=$(BORG_PASSPHRASE="$(cat "$BP")" BORG_RELOCATED_REPO_ACCESS_IS_OK=yes borg list --short "$REPO_TAR::$tarch" 2>/dev/null | sort)
echo "$tarchfiles" | grep -q 'a/hello.txt'; check $? "borg archive contains a/hello.txt"
! echo "$tarchfiles" | grep -q 'blobs'; check $? "borg archive excluded all **/blobs"
rm -rf "$EXT4"; mkdir -p "$EXT4"
(cd "$EXT4" && BORG_PASSPHRASE="$(cat "$BP")" BORG_RELOCATED_REPO_ACCESS_IS_OK=yes borg extract "$REPO_TAR::$tarch" >/dev/null 2>&1)
out4=$(find "$EXT4" -name hello.txt 2>/dev/null | head -1 | xargs -r cat)
[ "$out4" = "$(cat "$SNAP/hello.txt")" ]; check $? "borg-extracted hello.txt (non-btrfs tree) matches"
[ -z "$(find "$EXT4" -path '*blobs*' 2>/dev/null)" ]; check $? "borg-extracted tree has no blobs"
rm -rf "$EXT4"

step "NEGATIVE TEST: missing passphrase file + existing repo must REFUSE"
mv "$BP" "$BP.hidden"
neg_out=$("$KEEL" run --profile "$PROFILE" --yes 2>&1)
neg_rc=$?
mv "$BP.hidden" "$BP"
echo "$neg_out" | grep -q "will not invent a passphrase"; check $? "refused to invent a passphrase (rc=$neg_rc)"

echo
if [ "$FAIL" -eq 0 ]; then
    echo "🎉 LIVE TEST: ALL CHECKS PASSED"
else
    echo "❌ LIVE TEST: FAILURES — see above"
fi
exit "$FAIL"
