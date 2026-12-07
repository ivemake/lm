# Invoked with /bin/sh -c, not a login shell. Only lm supplies the arguments.
set -eu
umask 077
unset CDPATH
PATH=/usr/bin:/bin
export PATH
operation=$1
logs=$2
id=$3
root=$4
scratch=${logs%/*}
name=${logs##*/}

mount_id() {
    while read -r key value rest; do
        if [ "$key" = mnt_id: ]; then
            printf '%s\n' "$value"
            return
        fi
    done < "/proc/self/fdinfo/$1"
    return 1
}

# Microsandbox mounts guest-only tmpfs at /tmp for a RAM-backed root. Match
# the opened directory's mount ID, not just the path in the mount table.
is_scratch_tmpfs() {
    while IFS=' ' read -r mount parent device fs_root target rest; do
        if [ "$mount" = "$scratch_mount" ] && [ "$fs_root" = / ] && [ "$target" = "$scratch" ]; then
            fields=${rest#* - }
            [ "$fields" != "$rest" ] && [ "${fields%% *}" = tmpfs ]
            return
        fi
    done < /proc/self/mountinfo
    return 1
}

# Keep the opened working directory as the anchor for all mutations. The log
# directory and staging file must both stay on the validated scratch mount.
exec 4< "$root"
root_mount=$(mount_id 4)
cd -P -- "$scratch"
[ "$(pwd -P)" = "$scratch" ]
exec 5< .
scratch_mount=$(mount_id 5)
[ "$scratch_mount" = "$root_mount" ] || is_scratch_tmpfs
on_scratch_mount() {
    [ "$(mount_id "$1")" = "$scratch_mount" ]
}
if [ "$operation" = write ]; then
    mkdir -- "$name" 2>/dev/null || :
fi
cd -P -- "$name"
[ "$(pwd -P)" = "$logs" ]
exec 5< .
on_scratch_mount 5

case "$operation" in
    write)
        part=$(mktemp ".$id.XXXXXXXXXX")
        # Open without writing first; validate the descriptor, not the name.
        # Even if the staging name was swapped, writes cannot follow it to a
        # guest bind mount. Reopening the proc fd addresses the same inode.
        [ -f "$part" ] && [ ! -L "$part" ] || exit 1
        exec 3< "$part"
        [ -f /proc/self/fd/3 ]
        on_scratch_mount 3
        exec cat > /proc/self/fd/3
        ;;
    publish)
        # An EOF only completes staging. Only lm can request publication after
        # observing a successful writer exit and a completed user command.
        set -- ".$id".*
        [ "$#" = 1 ] && [ -f "$1" ] && [ ! -L "$1" ] || exit 1
        mv -fT -- "$1" "$id.log"
        ;;
    discard)
        rm -f -- ".$id".* "$id.log"
        ;;
    *) exit 1 ;;
esac
