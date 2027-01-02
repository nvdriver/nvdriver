#!/bin/sh
# Manage the space-free M= path the kernel's external-module build can accept
# for a kernel-open directory, and move build artifacts between the mirror and
# the real tree.
#
# The kernel Makefile rejects any M= value containing whitespace ("building
# multiple external modules is not supported" -- it counts words) and forbids
# '%' and ':' in it, then re-derives the physical path with $(realpath), which
# resolves symlinks:
#
#   - abs_output := $(realpath $(output)) goes into the unquoted -C of the
#     __sub-make recipe, so a symlinked M= leaks a spaced path back out;
#   - srcroot := $(realpath $(KBUILD_EXTMOD)) is prepended to every source
#     prerequisite of scripts/Makefile.build, and make splits prerequisites
#     on whitespace.
#
# A repository under a spaced directory therefore cannot be handed to kbuild
# directly. Workaround: mirror the kernel-open entries into a space-free
# directory and pass that as M=.
#
#   - Plain entries (files and object directories such as nvidia/ or common/)
#     become symlinks: compilation reads the real sources through them and the
#     .o/.cmd files written under them land back in the real tree.
#   - Directories that are themselves an M= target (the two bridges) must be
#     real directories inside the mirror, or realpath(M=) resolves the symlink
#     back to the spaced path. Their contents are symlinked; artifacts written
#     into them stay in the mirror, so `sync` copies them back afterwards and
#     `unsync` removes the copies after `make clean`, guided by a manifest
#     that `sync` writes into the real tree beside those copies. A bridge's
#     `sync` names its own subdirectory, so the two bridges' syncs under
#     `make -j` publish disjoint subtrees (see sync's scope argument).
#   - kernel-open/modeset_bridge/Kbuild probes $(src)/../../src/nvidia/src/profile
#     for compiled-in driver profiles. From the mirror that probe lands above
#     the M root, whose only entry is kernel-open, so the repo's src/ is linked
#     next to the mirrored kernel-open.
#
# `unsync` also sweeps the kernel's clean patterns through the symlinked
# object directories: kbuild's clean runs `find .` from the mirror root and
# plain find does not descend into symlinks, so without the sweep the .o/.cmd
# files written through nvidia/ and friends survive in the real tree.
#
# With a space-free input nothing is mirrored: mirror prints the path
# unchanged and sync/unsync are no-ops, so a plain checkout behaves exactly
# as before.
#
# Usage:
#   kbuild_m.sh mirror <kernel-open> [M=-target-dir-name...]
#   kbuild_m.sh sync   <mirror-dir> <real-dir> [subdir | --exclude subdir...]
#   kbuild_m.sh unsync <mirror-dir> <real-dir>
set -eu

mode=${1:-}
manifest=.kbuild-sync-manifest

uid=$(id -u 2>/dev/null || echo 0)

# Echo a base directory safe for this builder's temporary files (mirrors and
# keep lists). Two attacks share one shape: in a group/other-writable
# directory WITHOUT the sticky bit, another local account can rename a file
# (or the base itself) after a check passes and plant its own at the path the
# builder then reopens. Ownership alone opens the same hole: an account always
# has write access to the directories it owns, whatever their mode or sticky
# bit, so an ancestor owned by anyone other than the builder or root can
# rename the base too -- the sticky bit only shields the entries of a
# directory the builder or root owns. Only the builder or root may own the
# chain; a group/other-writable, non-sticky directory is unsafe at any owner.
# An unsafe chain falls back to /tmp, world-writable but sticky.
#
# The base is resolved first: a spaced TMPDIR that resolves to a plain
# directory is safe (the files live at the resolved location); a plain TMPDIR
# that is a symlink into a spaced directory is not; and a relative TMPDIR
# would resolve differently once kbuild changes directories, so the result is
# absolute and space-free -- and free of the other two characters kbuild
# rejects in M= ('%' and ':'): a resolved base holding any of them falls back
# to /tmp as well, or the mirror path built from it would violate the
# documented M= contract.
safe_tmp_base() {
	b=${TMPDIR:-/tmp}
	# The base is created with an explicit 0700 for the same reason the mirror
	# levels get one: a default mkdir under umask 0002 yields 0775, and the
	# ancestor walk below would then refuse the base this invocation just
	# created -- a fresh TMPDIR would be silently discarded in favour of
	# /tmp. An existing directory keeps its mode and is judged as it is.
	mkdir -p -m 0700 -- "$b"
	resolved=$(realpath "$b" 2>/dev/null) || resolved=$b
	case $resolved in
	*[[:space:]]*|*:*|*%*) b=/tmp ;;
	*) b=$resolved ;;
	esac
	d=$b
	while :; do
		if [ -n "$(find "$d" -maxdepth 0 \( -perm -g+w -o -perm -o+w \) ! -perm -1000 2>/dev/null)" ] \
			|| [ -z "$(find "$d" -maxdepth 0 \( -uid "$uid" -o -uid 0 \) 2>/dev/null)" ]; then
			b=/tmp
			break
		fi
		[ "$d" = / ] && break
		d=${d%/*}
		[ -n "$d" ] || d=/
	done
	printf '%s\n' "$b"
}

# Echo $1 as an absolute path. An absolute value passes through; a relative
# one resolves against the current directory; a cd that fails (the path does
# not exist) echoes the value unchanged. CDPATH is cleared so the cd cannot
# land somewhere else through a CDPATH entry.
abs_path() {
	case $1 in
	/*) printf '%s\n' "$1" ;;
	*)
		p=$(CDPATH= cd -- "$1" 2>/dev/null && pwd) || p=
		if [ -n "$p" ]; then printf '%s\n' "$p"; else printf '%s\n' "$1"; fi
		;;
	esac
}

# Succeed when the manifest of the real tree $1 records the relative path $2
# as the output of an earlier sync.
is_recorded() {
	awk -F '\t' -v p="$2" '$2 == p { found = 1 } END { exit !found }' "$1/$manifest" 2>/dev/null
}

case $mode in
mirror)
	src=$2
	shift 2
	case $src in
	*[[:space:]]*) spaced=1 ;;
	*) spaced=0 ;;
	esac
	if [ "$spaced" = 0 ]; then
		# The kernel's walls are on $(realpath M=), not on the M= string:
		# a space-free path that resolves through a symlink into a spaced
		# location would leak the spaces back into srcroot and the unquoted
		# -C. Mirror when either form has a space.
		resolved=$(realpath "$src" 2>/dev/null) || resolved=$src
		case $resolved in
		*[[:space:]]*) spaced=1 ;;
		esac
	fi
	if [ "$spaced" = 0 ]; then
		printf '%s\n' "$src"
		exit 0
	fi

	# The entry links point at $src and resolve from the mirror's location,
	# not the caller's cwd: a relative src would create links like
	# Kbuild -> my repo/kernel-open/Kbuild that dangle inside the mirror.
	# Anchor src so every link target is absolute; the mirror name below is
	# derived from the anchored path, so it stays stable across runs. The
	# trailing slash comes off first: abs_path passes an absolute value
	# through unchanged, and "dir/" would cksum to a SECOND mirror of the
	# same directory, splitting kbuild's .cmd state across both.
	src=$(abs_path "$src")
	if [ "$src" != / ]; then src=${src%/}; fi

	base=$(safe_tmp_base)

	# Stable per-checkout mirror location: the name must not change between
	# runs or kbuild's .cmd dependency state would be invalidated every build.
	sum=$(printf '%s' "$src" | cksum | tr -d ' ')
	parent="$base/nvdriver-kbuild-$uid-$sum"
	dst="$parent/kernel-open"

	# The mirror name is predictable (builder uid + cksum of the checkout
	# path) and the default base is shared, so another local account could
	# pre-create it and leave build rules for kbuild to read as the builder
	# (CWE-377): a UID in the pathname proves nothing. Create both levels
	# exclusively; whether just created or found, they must then be real
	# directories owned by the builder with no group/other write bit. The
	# sticky bit on /tmp stops a non-owner renaming what passed the check.
	# New directories get an explicit 0700: the umask only clears bits, so
	# 0700 holds under any umask, while a default mkdir under umask 0002
	# would create 0775 and the check below would refuse it. Existing
	# directories keep their mode and are refused, not loosened, when unsafe.
	mkdir -m 0700 -- "$parent" 2>/dev/null || :
	mkdir -m 0700 -- "$dst" 2>/dev/null || :
	for d in "$parent" "$dst"; do
		if [ ! -d "$d" ] || [ -L "$d" ]; then
			echo "kbuild_m.sh: $d exists and is not a real directory" >&2
			exit 1
		fi
		# find reports matching paths, not a status: empty output means the
		# directory failed the ownership/permission requirement.
		if [ -z "$(find "$d" -maxdepth 0 -uid "$uid" ! -perm -g+w ! -perm -o+w 2>/dev/null)" ]; then
			echo "kbuild_m.sh: $d is not owned by uid $uid or is writable by group/other; remove it and retry" >&2
			exit 1
		fi
	done

	# Create-then-rename a source link. A plain rm+ln can interleave with a
	# parallel mirror run (make -j with two goals that expand
	# NV_RS_KBUILD_M) so that this ln -s follows the other run's fresh
	# directory link and nests the new link inside the real repo;
	# rename(2) never follows the destination. The temp name carries the
	# pid, so two runs never share it, and the rename replaces whatever a
	# parallel run left at the destination instead of racing it into EEXIST.
	link_entry() {
		tmp_link="$2.tmp.$$"
		rm -f "$tmp_link"
		ln -s "$1" "$tmp_link" || { rm -f "$tmp_link"; return 1; }
		mv -Tf "$tmp_link" "$2" || { rm -f "$tmp_link"; return 1; }
	}

	# The repo's src/ next to the mirrored kernel-open (see the header): the
	# modeset_bridge profile probe walks out of the M root and must find it.
	# The link target may contain spaces -- only the wildcard pattern, built
	# from the space-free $(src), has to be space-free, and globbing and stat
	# follow the link.
	if [ -d "$src/../src" ]; then
		linked=$(realpath "$src/../src" 2>/dev/null) || linked="$src/../src"
		# Recreate only when the link is missing or points elsewhere:
		# unlinking a healthy link on every run churns it ~11x per build.
		if [ ! -L "$dst/../src" ] || [ "$(readlink "$dst/../src" 2>/dev/null)" != "$linked" ]; then
			link_entry "$linked" "$dst/../src"
		fi
	fi

	# Snapshot legacy outputs before linking them. Only a file actually
	# linked by this mirror can qualify for first publication after a move.
	remember_output() {
		case ${2##*/} in
		Module.symvers|modules.order|*.ko|*.o|*.mod|*.mod.c|*.mod.S|.*.cmd|.*.d|*.symtypes|*.ko.*|*.o.thinlto.bc) ;;
		*) return ;;
		esac
		[ -f "$1" ] && [ ! -L "$1" ] || return 0
		[ ! -L "$dst/$manifest" ] || exit 1
		sum=$(cksum <"$1")
		printf '%s\t%s\n' "${sum%% *}" "$2" >>"$dst/$manifest"
	}

	# Cleanup removes the manifest but retains user replacements in the
	# keep ledger. Never link them or claim them as legacy outputs.
	excluded_output() {
		is_recorded "$src" "$1" && return 0
		[ -f "$src/.kbuild-unsync-keep" ] || return 1
		grep -Fx -- "$1" "$src/.kbuild-unsync-keep" >/dev/null && return 0
		[ "$?" = 1 ] || exit 1
		return 1
	}

	# Both loops leave out paths the manifest records: those are copies an
	# earlier sync published, not sources. A recreated mirror that linked
	# them would let kbuild write through the link into the real file, whose
	# recorded digest then goes stale: the next sync skips the link and
	# unsync keeps the file as a user replacement. Left out, kbuild rebuilds
	# them as regular files in the mirror and sync publishes them again.
	for entry in "$src"/* "$src"/.[!.]*; do
		[ -e "$entry" ] || [ -L "$entry" ] || continue
		name=${entry##*/}

		is_m_target=0
		for m in "$@"; do
			if [ "$name" = "$m" ]; then
				is_m_target=1
				break
			fi
		done

		if [ "$is_m_target" = 1 ]; then
			# A real directory in the mirror; replace a stale symlink
			# from an older layout of this script.
			if [ -L "$dst/$name" ] || [ -f "$dst/$name" ]; then
				rm -f "$dst/$name"
			fi
			mkdir -p "$dst/$name"
			for sub in "$entry"/* "$entry"/.[!.]*; do
				[ -e "$sub" ] || [ -L "$sub" ] || continue
				sname=${sub##*/}
				# Keep whatever is already there: healthy source
				# symlinks and artifacts of earlier builds alike.
				# Replace broken leftover links.
				if [ -e "$dst/$name/$sname" ] || excluded_output "$name/$sname"; then
					continue
				fi
				remember_output "$sub" "$name/$sname"
				link_entry "$sub" "$dst/$name/$sname"
			done
			continue
		fi

		# -e follows the symlink: an existing valid entry (including a
		# healthy link) is kept; a broken leftover link is replaced.
		if [ -e "$dst/$name" ] || excluded_output "$name"; then
			continue
		fi
		[ "$name" != "$manifest" ] && [ "$name" != .kbuild-unsync-keep ] || continue
		remember_output "$entry" "$name"
		link_entry "$entry" "$dst/$name"
	done

	printf '%s\n' "$dst"
	;;

sync)
	dst=$2
	real=$3
	# Optional scope: a subdirectory of the mirror (and of the real tree
	# under the same name) whose regular files this sync publishes. The
	# two bridge targets pass their own directory: under make -j their
	# syncs run concurrently, and an unscoped sync scans and copies the
	# WHOLE mirror -- the peer bridge's in-flight outputs included. A peer
	# can then stage an earlier or incomplete copy and publish it after the
	# producing bridge has published and recorded its own, and a scan
	# landing between one sync's publication and its manifest append reads
	# the published file as an unrecorded collision and fails. Scoped, each
	# sync's scan, publication and recording cover only its own subtree:
	# the spans are disjoint, so neither the stale publication nor the
	# spurious collision can happen, and the merge-base property holds
	# again -- a bridge recipe copies its own outputs, not the peer's. The
	# only state the two share is the manifest, and one O_APPEND write per
	# entry needs no lock. The modules target passes the bridge directories
	# after --exclude: a bridge output the user replaced must not fail a
	# sync that did not build it. The plain form publishes everything the
	# mirror holds.
	shift 3
	scope=
	if [ "${1:-}" = --exclude ]; then
		shift
		# Turn each name into a find test in place: the loop walks the
		# original list while every pass drops one name and appends its test.
		for d in "$@"; do
			shift
			set -- "$@" ! -path "./$d/*"
		done
	else
		scope=${1:-}
		set --
	fi
	if [ "$dst" = "$real" ]; then
		exit 0
	fi
	# The collision guard and the copy subshell use $real from inside the
	# mirror's directory (the subshell runs with the mirror as its cwd), so
	# a relative real must be anchored before either sees it -- the same
	# rule mirror applies to its src.
	real=$(abs_path "$real")
	real_dir=$(realpath -- "$real" 2>/dev/null) || real_dir=$real
	# The manifest is the ledger sync appends to and unsync removes by path:
	# a symlink there would send the touch and every >> append below through
	# a target the checkout does not own, writing artifact records into a
	# user file. A manifest must be a regular file or absent.
	if [ -L "$real/$manifest" ] || { [ -e "$real/$manifest" ] && [ ! -f "$real/$manifest" ]; }; then
		echo "kbuild_m.sh: $real/$manifest is not a regular file; refusing to write through it" >&2
		exit 1
	fi
	if [ -n "$scope" ]; then
		if [ ! -d "$dst/$scope" ]; then
			echo "kbuild_m.sh: mirror $dst has no directory $scope to sync" >&2
			exit 1
		fi
		scan_root=./$scope
	else
		scan_root=.
	fi
	# Regular files in the mirror are build artifacts: sources are symlinks,
	# and find does not follow the symlinked object directories (their
	# artifacts already live in the real tree). cp --parents keeps any
	# subdirectory layout (.tmp_versions/ and the like).
	#
	# Collision guard: a build can leave a regular file X in the mirror
	# while a later checkout adds a tracked X at the same relative path.
	# A plain copy would overwrite the tracked source, the manifest would
	# record it, and unsync would delete the source. cp also writes
	# THROUGH a destination symlink, clobbering its target while the
	# manifest records the link -- so a destination is safe to overwrite
	# only when it is a regular file an earlier sync recorded; a symlink
	# (recorded or not) and any unrecorded file are refused. The copy loop
	# re-checks the recorded digest before overwriting such a file, so a
	# replacement made after the recording survives too (see below).
	collisions=$(cd "$dst" && find "$scan_root" -type f ! -name "$manifest" "$@" | sed 's|^\./||' | while IFS= read -r rel; do
		if [ -L "$real/$rel" ] \
			|| { [ -e "$real/$rel" ] \
				&& ! is_recorded "$real" "$rel" && ! is_recorded . "$rel"; }; then
			printf '%s\n' "$rel"
		fi
	done)
	if [ -n "$collisions" ]; then
		echo "kbuild_m.sh: mirror artifacts collide with symlinks or unrecorded files in $real:" >&2
		printf '  %s\n' "$collisions" >&2
		exit 1
	fi
	#
	# find -exec does not propagate a failed cp as find's exit status (a
	# batch reports zero even when cp failed), so the copies run under a
	# shell that collects the statuses: sync fails outright on an incomplete
	# publication instead of letting the manifest record files that never
	# landed next to a stale, still-passing checkout copy.
	#
	# The manifest lives in the real tree, next to the copies it describes:
	# unsync then cleans the checkout even when the mirror is gone, instead
	# of depending on a ledger that lives only in the temporary mirror.
	# Each entry is recorded only AFTER its rename published the artifact,
	# so the ledger covers exactly the files that landed. Recording before
	# the copy would leave a failed publication's path recorded, and the
	# collision guard reads "recorded" as ownership: the next sync would
	# then overwrite whatever a user placed at that path for recovery in
	# the meantime. An entry whose recording fails after the publish takes
	# the published file back out: an unrecorded copy would be refused as
	# a collision by the next sync and missed by unsync. An entry is
	# "<cksum field><TAB><relative path>": unsync removes a recorded path
	# only while its content still matches the recorded digest, so a user
	# file that replaced a build output survives the clean.
	#
	# A copy is staged in a private directory and published by rename: cp
	# can fail halfway (a full filesystem, RLIMIT_FSIZE) and leave a
	# truncated destination whose digest never matches the recorded one --
	# unsync would read it as a user replacement and strand it. Staged, a
	# failed copy removes its stage file and leaves the destination absent
	# (or holding the previous run's published artifact); only a completed
	# copy reaches the final path. The staging directory is mktemp'd inside
	# the real tree -- 0700, randomly named, created exclusively -- because
	# a guessable "<artifact>.tmp.<pid>" name beside a group-writable
	# destination could be planted as a symlink and cp would write through
	# it into a target outside the checkout. Inside the private directory
	# the staged pathname cannot be swapped by another account, so
	# reopening it at cp time is equivalent to holding the opened file,
	# and the real tree keeps the publish a same-filesystem rename. The two
	# bridge syncs running under make -j each get their own directory.
	#
	# The manifest is created before the copies, not by them: a fresh
	# mirror holds only symlinks and bridge directories, the copy loop
	# then never runs, and an empty sync must still leave the ledger
	# present. touch never truncates the previous run's entries.
	touch "$real/$manifest"
	# The staged copy and its rename follow the destination's parent
	# directory: a checkout whose output directory is a symlink out of the
	# tree would otherwise publish artifacts into storage the checkout does
	# not own, so a destination parent is only used while it resolves
	# inside the real tree (the same rule the clean sweep applies to the
	# mirror's links, in the other direction). The check runs twice: on the
	# nearest EXISTING ancestor before mkdir -p (otherwise a redirected
	# parent gets its missing subdirectory created outside the tree even
	# though the publication is refused) and on the destination itself
	# after it (a directory swapped between the two checks must not become
	# the publication path).
	#
	# A signal defers to the artifact boundary instead of ending the batch
	# where it lands: one between the rename and the manifest append would
	# leave the published file unrecorded -- a collision the next sync
	# refuses and unsync cannot remove -- so the trap raises a flag and the
	# batch fails once the current file is fully published and recorded.
	# The EXIT trap still removes the staging directory a mid-copy signal
	# would strand in the real tree. SIGKILL cannot be trapped; it can
	# still land in that window, and only manual removal recovers the file.
	(cd "$dst" && NV_RS_SYNC_REAL="$real" NV_RS_SYNC_REAL_DIR="$real_dir" NV_RS_SYNC_MANIFEST="$manifest" \
		find "$scan_root" -type f ! -name "$manifest" "$@" \
		-exec sh -c 'inside_real() {
			case $(readlink -f -- "$1" 2>/dev/null) in
			"$NV_RS_SYNC_REAL_DIR"|"$NV_RS_SYNC_REAL_DIR"/*) return 0 ;;
			esac
			return 1
		}
			stage=$(mktemp -d "$NV_RS_SYNC_REAL/.kbuild-sync-stage.XXXXXX" 2>/dev/null)
			if [ -z "$stage" ]; then
				echo "kbuild_m.sh: failed to create a staging directory under $NV_RS_SYNC_REAL" >&2
				exit 1
			fi
			trap "rm -rf -- \"\$stage\" 2>/dev/null" EXIT
			interrupted=
			# XFSZ joins the deferrable signals: a manifest append that
			# crosses RLIMIT_FSIZE would otherwise kill the batch shell
			# (default action) before the failure branch can cut the
			# fragment back; trapped, the write surfaces as a printf
			# error and the record is rolled back like any other failed
			# append. A shell whose trap rejects XFSZ degrades to the
			# old behavior.
			trap "interrupted=1" HUP INT TERM XFSZ
			rc=0; for f do
			rel=${f#./}
			# The digest recorded in the manifest is the identity of
			# the artifact: unsync reads it back to tell the synced
			# file from a user replacement. An unreadable artifact would publish under an
			# empty digest and the next unsync would classify the
			# published file as a replacement, strand it and drop its
			# manifest entry. Checksum first, or not at all.
			out=$(cksum <"$f" 2>/dev/null) || {
				echo "kbuild_m.sh: could not checksum $f; not publishing $rel" >&2
				rc=1
				continue
			}
			d=${rel%/*}
			[ "$d" = "$rel" ] && d=.
			gp="$NV_RS_SYNC_REAL/$d"
			while [ ! -e "$gp" ] && [ ! -L "$gp" ]; do
				gp=${gp%/*}
				[ -n "$gp" ] || gp=/
			done
			if ! inside_real "$gp" || ! mkdir -p -- "$NV_RS_SYNC_REAL/$d" || ! inside_real "$NV_RS_SYNC_REAL/$d"; then
				echo "kbuild_m.sh: $NV_RS_SYNC_REAL/$d resolves outside the real tree; not publishing $rel" >&2
				rc=1
				continue
			fi
			# The collision guard admits an existing regular destination
			# only because the manifest records it as the output an
			# earlier sync published. Overwrite it only while its
			# content still matches that recorded digest: a user file
			# that replaced the artifact stays put and the batch
			# fails -- unsync already spares such a replacement, and
			# a silent overwrite here would destroy what the clean
			# keeps. A rebuilt output still matches its last recorded
			# digest, so the normal rebuild path is unchanged.
			dest="$NV_RS_SYNC_REAL/$rel"
			if [ -f "$dest" ] && [ ! -L "$dest" ]; then
				# The last recorded digest for this path (a rebuilt
				# artifact appends a newer entry; the loop keeps the
				# last match). Split on the literal tab, the same
				# idiom unsync uses -- no quotes needed inside the
				# single-quoted batch program.
				rec=
				for ledger in "$NV_RS_SYNC_MANIFEST" "$NV_RS_SYNC_REAL/$NV_RS_SYNC_MANIFEST"; do
					[ -f "$ledger" ] || continue
					while IFS= read -r line; do
						[ -n "$line" ] || continue
						if [ "${line#*	}" = "$rel" ]; then
							rec=${line%%	*}
						fi
					done <"$ledger"
				done
				cur=$(cksum <"$dest" 2>/dev/null) || cur=
				if [ "${cur%%[!0-9]*}" != "$rec" ]; then
					echo "kbuild_m.sh: $dest no longer matches its recorded artifact; not overwriting it (remove or restore it, then re-run sync)" >&2
					rc=1
					continue
				fi
			fi
			if cp -p -- "$f" "$stage/${rel##*/}" && mv -Tf -- "$stage/${rel##*/}" "$NV_RS_SYNC_REAL/$rel"; then
				# The size before this append: a write that fails partway
				# (a full filesystem, RLIMIT_FSIZE) can leave part of the
				# record in the file, and the NEXT append would land on
				# the fragment, welding two records into one line no
				# reader can parse. The fragment is cut back on failure.
				# (A concurrent bridge append landing in the same window
				# rides with it: a partial write means the filesystem is
				# full or the writer is size-limited, and the one-checkout-
				# pair ledger contract already assumes serialized goals.)
				prev_size=$(wc -c <"$NV_RS_SYNC_REAL/$NV_RS_SYNC_MANIFEST" 2>/dev/null) || prev_size=
				if printf "%s\t%s\n" "${out%%[!0-9]*}" "$rel" >>"$NV_RS_SYNC_REAL/$NV_RS_SYNC_MANIFEST"; then
					:
				else
					# Published but unrecorded: the next sync would refuse
					# the path as a collision and unsync would miss the
					# file, so take the copy back and fail the batch.
					if [ -n "$prev_size" ]; then
						truncate -s "$prev_size" "$NV_RS_SYNC_REAL/$NV_RS_SYNC_MANIFEST" 2>/dev/null || :
					fi
					rm -f -- "$NV_RS_SYNC_REAL/$rel"
					echo "kbuild_m.sh: published $rel but could not record it; removed the copy again" >&2
					rc=1
				fi
			else
				rm -f -- "$stage/${rel##*/}"
				rc=1
			fi
			if [ -n "$interrupted" ]; then
				exit 1
			fi
			done
			trap - HUP INT TERM XFSZ
			exit $rc' _ {} +) || {
		echo "kbuild_m.sh: failed to copy mirror artifacts into $real (the manifest records what landed; unsync removes it)" >&2
		exit 1
	}
	# No dedupe rewrite (sort -u) here on purpose: the two bridge syncs can
	# run concurrently under make -j, and a read-modify-write rewrite could
	# drop the other sync's concurrent append -- an unrecorded copy the next
	# sync would then refuse as a collision. The scoped bridge syncs publish
	# disjoint subtrees, so their appends carry different paths and the
	# manifest is the only state they share. Duplicate lines stay harmless
	# regardless: unsync removes each recorded path and the manifest itself.
	#
	# The ledger coordinates one checkout's sync/unsync pair, not several
	# cleanups racing it: a sync recording while an unsync driven by a
	# DIFFERENT mirror reads the manifest can still leave that mirror's
	# artifact unrecorded. make drives build and clean as separate goals --
	# and separate make invocations -- so the pair does not overlap in a
	# normal tree; coordinating concurrent mirrors would need a lock the
	# script deliberately does not take.
	;;

unsync)
	dst=$2
	real=$3
	if [ "$dst" = "$real" ]; then
		exit 0
	fi
	# The sweep below reaches the checkout's artifacts through the mirror's
	# links; without the mirror it cannot run at all, and a cleanup that
	# skips it while removing the manifest would strand whatever the sweep
	# was the only record of. Fail before any destructive step -- manifest,
	# keep ledger or file removal -- so the cleanup state stays intact for
	# a retry. make recreates the mirror on every build and clean, so only
	# a direct invocation with a missing mirror reaches this.
	if [ ! -d "$dst" ]; then
		echo "kbuild_m.sh: mirror $dst is missing; leaving $real/$manifest and its artifacts in place for a retry" >&2
		exit 1
	fi
	# The manifest loop below lets the ledger decide what gets removed: a
	# symlinked manifest would let a target outside the checkout drive that
	# decision. Require a regular file or absence, as sync does before it
	# writes.
	if [ -L "$real/$manifest" ] || { [ -e "$real/$manifest" ] && [ ! -f "$real/$manifest" ]; }; then
		echo "kbuild_m.sh: $real/$manifest is not a regular file; refusing to clean through it" >&2
		exit 1
	fi
	# The physical real tree: the manifest loop below checks recorded paths
	# against it, and the sweep receives it as its containment root.
	real_dir=$(realpath -- "$real" 2>/dev/null) || real_dir=$real
	# The manifest lives in the real tree (see sync), so removal is driven
	# by the ledger beside the copies rather than by the mirror's state. A
	# recorded path is removed only while its content still matches the
	# digest sync recorded; a file that no longer matches was replaced after
	# the sync and is left in place with a warning. The keep list carries
	# each such verdict into the clean sweep below, which would otherwise
	# reach the same files through the mirror's links and delete them.
	#
	# The keep list lives in a private 0700 directory under a validated base
	# -- the same ownership and permission checks mirror runs -- so another
	# local account with write access to a non-sticky TMPDIR cannot swap the
	# keep file's pathname after mktemp returns and have the appends below
	# follow its replacement into a target it owns (CWE-367). Creation is
	# not best effort: with no keep list the sweep would delete the very
	# replacements the manifest loop spares, so a failure stops the cleanup
	# before the manifest is removed.
	keep_base=$(safe_tmp_base)
	keep_dir=$(mktemp -d "$keep_base/kbuild-unsync-keep.XXXXXX" 2>/dev/null) || {
		echo "kbuild_m.sh: failed to create the keep-list directory under $keep_base" >&2
		exit 1
	}
	keep="$keep_dir/keep"
	# Created up front: the persistence loop below reads the file even on a
	# run that spares nothing.
	: >"$keep"
	# The verdicts outlive the manifest: this run's replacements are
	# persisted beside the real tree so a LATER cleanup still spares them.
	# The manifest is removed below, so a second unsync has no verdict left
	# to restore; without this ledger its sweep would follow the mirror's
	# links and delete a file the first unsync classified as user-owned.
	# (A later sync already refuses such a path as a collision -- it is an
	# unrecorded file by then -- so the ledger only guards the sweeps.)
	persist="$real/.kbuild-unsync-keep"
	if [ -f "$persist" ]; then
		# Entries are stored relative to the real tree (see the publish
		# below) so a checkout that moved between the run that wrote
		# them and this one still matches: an absolute entry from the
		# old location would spare nothing at the new one, and the
		# sweep below would delete the very replacements the ledger
		# exists to protect. Entries recorded outside the tree (a
		# redirected parent resolving to storage beside it) stay
		# absolute and pass through unchanged. The rebuild cannot
		# widen a match: the sweep compares resolved absolute paths
		# by exact string equality, and a relative entry always
		# names a path under the real tree.
		while IFS= read -r kr; do
			[ -n "$kr" ] || continue
			case $kr in
			/*) printf '%s\n' "$kr" ;;
			*) printf '%s\n' "$real_dir/$kr" ;;
			esac
		done <"$persist" >"$keep"
	fi
	if [ -f "$real/$manifest" ]; then
		# sync appends a record per publication, so a path can hold several
		# over its life; the LAST one is its current identity -- the same
		# last-wins rule sync's overwrite guard applies. An obsolete
		# earlier record must not decide ownership here: a file restored
		# to an older artifact's content matches that record and would be
		# deleted even though the latest record says it is a replacement.
		#
		# The reduction lands in a file of the private keep directory and
		# its status is checked: a pipeline would hide an awk failure --
		# an unreadable manifest would feed the loop nothing, the run
		# would proceed with an empty keep list and the sweep below
		# would delete the very replacements this loop spares. On failure
		# the manifest and its verdicts stay for a retry.
		last_records="$keep_dir/last-records"
		awk -F '\t' 'NF >= 2 { last[$NF] = $0 } END { for (p in last) print last[p] }' "$real/$manifest" >"$last_records" 2>/dev/null || {
			rm -rf -- "$keep_dir"
			echo "kbuild_m.sh: could not reduce $real/$manifest to its last records; leaving the cleanup in place for a retry" >&2
			exit 1
		}
		while IFS= read -r line; do
			[ -n "$line" ] || continue
			sum=${line%%	*}
			f=${line#*	}
			[ -n "$f" ] || continue
			# A dangling symlink counts as present: -e alone is false
			# for it, and an unchecked removal below would delete the
			# user's replacement link without ever reading it. sync
			# publishes only regular files, so anything else is a
			# replacement: it gets no digest and is spared without
			# being opened (reading a FIFO would block the cleanup).
			if [ -e "$real/$f" ] || [ -L "$real/$f" ]; then
				out=
				if [ -f "$real/$f" ] && [ ! -L "$real/$f" ]; then
					out=$(cksum <"$real/$f" 2>/dev/null) || out=
				fi
				# Where the recorded path resolves NOW: the verdict
				# below and the keep-list entry both speak of the
				# resolved path, not the recorded one.
				rf=$(readlink -f -- "$real/$f" 2>/dev/null) || rf=
				if [ -z "$out" ] || [ "${out%%[!0-9]*}" != "$sum" ]; then
					echo "kbuild_m.sh: $real/$f no longer matches the recorded artifact; leaving it in place" >&2
					if [ -n "$rf" ]; then
						printf '%s\n' "$rf" >>"$keep"
					fi
					continue
				fi
				# A matching digest does not prove the path is still
				# the synced one: the parent may have been redirected
				# since the sync, and rm follows a symlinked parent
				# into a file outside the real tree. Remove only
				# while the resolved path stays inside it.
				case $rf in
				"$real_dir"/*) ;;
				*)
					echo "kbuild_m.sh: $real/$f resolves outside the real tree; leaving it in place" >&2
					if [ -n "$rf" ]; then
						printf '%s\n' "$rf" >>"$keep"
					fi
					continue
					;;
				esac
				rm -f "$real/$f"
				# Drop the parent directory only when this run actually
				# removed a file from it (scoped, unlike a blanket
				# empty-dir sweep): an absent recorded path under a
				# redirected ancestor would otherwise rmdir an empty
				# directory outside the real tree. The removed file's
				# resolved path is inside the tree, so the parent it
				# hangs from resolves inside it too.
				d=${f%/*}
				[ "$d" = "$f" ] && d=.
				rmdir "$real/$d" >/dev/null 2>&1 || :
			fi
		done <"$last_records"
	fi
	# Persist this run's verdicts for later cleanups, dropping entries whose
	# file is gone: a replacement the user deleted in the meantime no longer
	# needs sparing, and a path a later sync recorded and this script removed
	# legitimately must not stay excluded from the sweep.
	#
	# Published BEFORE the manifest goes, and atomically (stage + rename):
	# a failed publication after the manifest was removed would leave the
	# verdicts with no ledger to restore them -- the next unsync would sweep
	# the very replacements this run spared, and the direct redirect would
	# have truncated the previous ledger before failing. On failure the
	# manifest stays, so a retry re-runs the whole cleanup.
	new_keep=
	while IFS= read -r kr; do
		[ -n "$kr" ] || continue
		[ -e "$kr" ] || continue
		# Stored relative to the real tree when inside it (the load
		# above rebuilds the absolute path against wherever the
		# checkout lives now); entries outside it stay absolute.
		case $kr in
		"$real_dir"/*) kr=${kr#"$real_dir"/} ;;
		esac
		new_keep="$new_keep$kr
"
	done <"$keep"
	if [ -n "$new_keep" ]; then
		# mktemp creates the staged ledger exclusively under a random
		# name: a guessable "<persist>.tmp.<pid>" beside a group-writable
		# checkout root could be planted as a symlink and the write below
		# would follow it into a target outside the tree. The staged file
		# keeps mktemp's 0600; only the builder reads the ledger. The
		# assignment sits inside the condition: under set -e a bare
		# failing one would end the script before the branch below
		# removes $keep_dir, leaking the private directory.
		if persist_tmp=$(mktemp "$persist.XXXXXX" 2>/dev/null) && [ -n "$persist_tmp" ] && printf '%s' "$new_keep" >"$persist_tmp" && mv -Tf -- "$persist_tmp" "$persist"; then
			:
		else
			rm -f -- "$persist_tmp"
			rm -rf -- "$keep_dir"
			echo "kbuild_m.sh: failed to publish $persist; leaving $real/$manifest in place for a retry" >&2
			exit 1
		fi
	else
		rm -f -- "$persist"
	fi
	rm -f "$real/$manifest" "$dst/$manifest"
	# Clean parity for the symlinked object directories: kbuild's clean sweeps
	# its own cwd (the mirror root) with `find .`, and plain find does not
	# descend into symlinked directories, so the .o/.cmd files written through
	# nvidia/, common/, nvidia-drm/, ... survive a clean of a spaced tree. Sweep
	# the same artifact patterns with find -L. The list is copied from the
	# kernel's clean rule on purpose: it must delete exactly what a space-free
	# `make clean` deletes, no more (the rule's `.tmp_*` branch only matches
	# build directories at the mirror root, real entries kbuild's own find
	# already removes). The repo src/ link sits next to the kernel-open root,
	# outside `.`, so the sweep never walks into the real source tree.
	# Module.symvers joins the list even though kbuild removes it with $(RM)
	# rather than its find: a checkout built before it moved to a spaced path
	# carries the real file, the mirror represents it as a link, and clean
	# unlinking the link leaves the real file behind -- sync never records
	# it (find -type f does not match the link) and the manifest cannot
	# spare what it never saw. The guards below still apply to it.
	#
	# Every match is decided on its RESOLVED target, not on the matched
	# path's own shape: a root-level entry can be a link back into the real
	# tree (a checkout built before it moved to a spaced path), and find -L
	# also walks symlinked ANCESTOR directories, so a plain file matched
	# there says nothing about where it lives. Only targets inside the real
	# tree (the mirror's own links point back into it) or inside the mirror
	# itself (the bridges' own artifacts) are ours to remove; a checkout can
	# also carry artifact-named links or directories pointing at anything
	# (shared.o into a scratch directory), and rm on the resolved target
	# would delete files nobody mirrored: a match whose real-tree counterpart
	# is itself a symlink is skipped, preserving the checkout link and its
	# target. Replaced artifacts -- the paths the manifest loop just spared
	# via the keep list -- are skipped here too, so the sweep cannot undo the
	# digest verdict by reaching the file through the mirror's links.
	#
	# Best effort per file -- a failed removal does not stop the others --
	# but the batch status is not best effort: a stale mirror with dangling
	# links (a source removed or the repo moved mid-life) makes find report
	# an error, and a removal that fails must reach make, or `make clean`
	# reports success while artifacts remain. The verdicts are already
	# persisted beside the real tree when the sweep runs, so a failed sweep
	# leaves a state a retry can re-run.
	sweep_rc=0
	(cd "$dst" && NV_RS_UNSYNC_MIRROR=$(pwd -P) NV_RS_UNSYNC_REAL="$real_dir" NV_RS_UNSYNC_KEEP="$keep" find -L . \
		\( -name '*.[aios]' -o -name '*.rsi' -o -name '*.ko' -o -name '.*.cmd' \
		-o -name '.depcheck.mk*' \
		-o -name '*.ko.*' -o -name '*.o.thinlto.bc' \
		-o -name '*.dtb' -o -name '*.dtbo' \
		-o -name '*.dtb.S' -o -name '*.dtbo.S' \
		-o -name '*.dt.yaml' -o -name 'dtbs-list' \
		-o -name '*.dwo' -o -name '*.lst' \
		-o -name '*.su' -o -name '*.mod' \
		-o -name '.*.d' -o -name '.*.tmp' -o -name '*.mod.c' -o -name '*.mod.S' \
		-o -name '*.lex.c' -o -name '*.tab.[ch]' \
		-o -name '*.asn1.[ch]' \
		-o -name '*.symtypes' -o -name 'modules.order' -o -name 'Module.symvers' \
		-o -name '*.c.[012]*.*' \
		-o -name '*.ll' \
		-o -name '*.gcno' \
		-o -name '*.long-type-*.txt' \
		-o -name '*.header-check' \
		\) -type f -exec sh -c 'rc=0; for p do
			r=$(readlink -f -- "$p" 2>/dev/null) || r=
			[ -n "$r" ] || continue
			case $r in
			"$NV_RS_UNSYNC_REAL"/*|"$NV_RS_UNSYNC_MIRROR"/*) ;;
			*) continue ;;
			esac
			# A checkout can carry an artifact-named symlink of its own
			# (shared.o -> pci_driver.c): find -L follows it into the
			# real tree and the resolved target passes the containment
			# check above, so removing the target would delete a source
			# file. The counterpart in the real tree at the matched
			# relative path is that link itself: skip it, preserving
			# both the checkout link and its target. Helper-created mirror links
			# stand for regular files (the artifacts they name) and stay
			# eligible.
			if [ -L "$NV_RS_UNSYNC_REAL/${p#./}" ]; then
				continue
			fi
			if [ -n "$NV_RS_UNSYNC_KEEP" ] && [ -f "$NV_RS_UNSYNC_KEEP" ]; then
				if grep -Fxq -- "$r" "$NV_RS_UNSYNC_KEEP"; then
					continue
				fi
			fi
			if [ -f "$r" ]; then
				rm -f -- "$r" || rc=1
			fi
		done; exit $rc' _ {} +) || sweep_rc=1
	rm -rf -- "$keep_dir"
	if [ "$sweep_rc" -ne 0 ]; then
		echo "kbuild_m.sh: the clean sweep in $dst did not complete; build artifacts may remain" >&2
		exit 1
	fi
	;;

*)
	echo "usage: kbuild_m.sh mirror <kernel-open> [M=-target-dir-name...]" >&2
	echo "       kbuild_m.sh sync <mirror-dir> <real-dir> [subdir | --exclude subdir...]" >&2
	echo "       kbuild_m.sh unsync <mirror-dir> <real-dir>" >&2
	exit 2
	;;
esac