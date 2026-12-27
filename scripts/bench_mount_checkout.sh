#!/usr/bin/env bash
# Measures how long new files and a checkout take on the mount of a Space, as the change spec
# .specs/changes/2026-12-26-macos_mount_files.md asks. Run it by hand on a Mac, not in CI.
#
#   kleya space ws attach SPACE bench
#   scripts/bench_mount_checkout.sh MOUNTPOINT bench
#   kleya space ws release SPACE bench
#
# The workspace has to be attached and empty. It is empty again afterwards. The script changes
# nothing else in the Space, but its files count for "nfsstat -c", like those of all other
# programs that use an NFS mount meanwhile. So run nothing else there.
#
# It prints, each as the median, the fastest and the slowest run:
#   files     milliseconds for each of 100 new files of 4 KiB, made one after another
#   checkout  seconds for "git worktree add" of COMMIT with the settings of the Space
#   look      seconds for "ls -lR" and "git status" of that checkout, which ask about each file
# Then come the calls of the NFS client for one run of each.
#
#   RUNS      runs of each, an odd number, default 5
#   COMMIT    commit in the repository of the Space, default 569c49a, with about 700 files
#   KEEP_DIR  directory for the raw output of "nfsstat -c", default a temporary one
set -euo pipefail

FILES=100
FILE_BYTES=4096
# Longer than the mount lets the client keep a listing (acdirmax, 3 seconds).
LISTING_SECONDS=4
RUNS=${RUNS:-5}
COMMIT=${COMMIT:-569c49a}

die() {
  echo "bench_mount_checkout: $*" >&2
  exit 1
}

[ $# -eq 2 ] || die "usage: $0 MOUNTPOINT WORKSPACE"
[[ $RUNS =~ ^[0-9]*[13579]$ ]] || die "RUNS has to be an odd number"
[[ $2 =~ ^[a-z0-9][a-z0-9-]*$ ]] || die "'$2' is no name of a workspace"
command -v perl >/dev/null || die "perl is missing"
MOUNT=$(cd "$1" && pwd)
WORKSPACE=$2
TREE=$MOUNT/ws/$WORKSPACE
REPO=$MOUNT/repo/.git
WORKTREE=$REPO/worktrees/$WORKSPACE
[ -d "$TREE" ] || die "$TREE does not exist. Attach the workspace first"
[ -z "$(ls -A "$TREE")" ] || die "$TREE is not empty"
[ ! -e "$WORKTREE" ] || die "$WORKTREE exists. Take a workspace that was never used"
git -C "$REPO" cat-file -e "$COMMIT^{commit}" 2>/dev/null ||
  die "the repository of the Space has no commit $COMMIT. Set COMMIT to one that it has"
KEEP_DIR=${KEEP_DIR:-$(mktemp -d)}
mkdir -p "$KEEP_DIR"

# macOS removes the file for the attributes with its file, so "rm" can miss one that it has listed.
# "rm -f" does not mind.
clear_tree() {
  find "$TREE" -mindepth 1 -maxdepth 1 -exec rm -rf {} + 2>/dev/null || true
  rm -rf "$WORKTREE" 2>/dev/null || true
  [ -z "$(ls -A "$TREE")" ] || die "cannot empty $TREE"
  [ ! -e "$WORKTREE" ] || die "cannot remove $WORKTREE"
}
trap clear_tree EXIT

# Prints the seconds that a command takes.
seconds() {
  perl -MTime::HiRes=time -e '
    my $start = time;
    system(@ARGV) == 0 or exit 1;
    printf "%.3f\n", time - $start;' "$@"
}

# Prints the milliseconds for each file. One process makes them all.
make_files() {
  perl -MTime::HiRes=time -e '
    my ($dir, $files, $bytes) = @ARGV;
    my $start = time;
    for my $n (1 .. $files) {
      open(my $file, ">", "$dir/$n") or die "$dir/$n: $!\n";
      print $file "x" x $bytes or die "$!\n";
      close($file) or die "$!\n";
    }
    printf "%.2f\n", (time - $start) * 1000 / $files;' "$TREE/files" "$FILES" "$FILE_BYTES"
}

check_out() {
  seconds git -C "$REPO" worktree add --quiet --detach "$TREE" "$COMMIT"
}

look() {
  seconds sh -c 'ls -lR "$1" >/dev/null && git -C "$1" status --porcelain >/dev/null' sh "$TREE"
}

# Prints "NAME COUNT" for each kind of call. nfsstat prints a line of names above one of numbers.
calls() {
  tr -d '\r' <"$1" | sed 's/[0-9.]*%//g' | awk '
    /^[ \t]*[A-Za-z][A-Za-z_]*([ \t]+[A-Za-z][A-Za-z_]*)*[ \t]*$/ { split($0, names); n = NF; next }
    /^[ \t]*[0-9]+([ \t]+[0-9]+)*[ \t]*$/ && NF == n {
      for (i = 1; i <= n; i++) count[tolower(names[i])] += $i
    }
    { n = 0 }
    END { for (name in count) print name, count[name] }' | sort
}

count_calls() {
  if command -v nfsstat >/dev/null; then
    nfsstat -c >"$KEEP_DIR/$1" 2>/dev/null || true
  else
    : >"$KEEP_DIR/$1"
  fi
}

# Runs a measurement RUNS times. The calls are counted for the last one.
measure() {
  local name=$1 unit=$2 run
  shift 2
  : >"$KEEP_DIR/$name.times"
  for ((run = 1; run <= RUNS; run++)); do
    clear_tree
    if [ "$name" = files ]; then
      mkdir "$TREE/files"
    else
      if [ "$name" = look ]; then
        check_out >/dev/null
      fi
      # What macOS remembers of a directory would make the run faster than usual.
      sleep "$LISTING_SECONDS"
    fi
    count_calls "$name.before"
    "$@" >>"$KEEP_DIR/$name.times"
    count_calls "$name.after"
  done
  attributes=$(find "$TREE" -name '._*' | wc -l | tr -d ' ')
  sort -n "$KEEP_DIR/$name.times" | awk -v name="$name" -v unit="$unit" -v made="$attributes" '
    { times[NR] = $1 }
    END {
      printf "%-9s %8s %s  (%s to %s, %d runs, %d files ._* in the last)\n",
        name, times[(NR + 1) / 2], unit, times[1], times[NR], NR, made
    }'
}

print_calls() {
  echo
  echo "calls of the last run of $1:"
  calls "$KEEP_DIR/$1.before" >"$KEEP_DIR/$1.first"
  calls "$KEEP_DIR/$1.after" |
    join - "$KEEP_DIR/$1.first" |
    awk '$2 > $3 { printf "  %-12s %d\n", $1, $2 - $3; n++ }
      END { if (!n) print "  nfsstat -c has not counted any" }'
}

echo "$(uname -sr), $(git --version), checkout.workers=$(
  git -C "$REPO" config checkout.workers || echo unset
), commit $COMMIT with $(git -C "$REPO" ls-tree -r --name-only "$COMMIT" | wc -l | tr -d ' ') files"
measure files "ms/file" make_files
measure checkout "s" check_out
measure look "s" look
print_calls files
print_calls checkout
print_calls look
echo
echo "raw numbers: $KEEP_DIR"
