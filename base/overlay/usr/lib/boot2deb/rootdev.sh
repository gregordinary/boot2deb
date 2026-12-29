# Find what the root filesystem is on. A script sources this file, which only defines
# functions.

# Set `root_source` to the device / is mounted from, `root_devices` to that device and
# every device under it, and `root_disk` to the path of the first disk among them.
#
# `root_devices` has one "MAJ:MIN TYPE PATH" line for each device, from the source down.
# `lsblk -s` walks through every device-mapper and RAID layer to the disks. `findmnt -v`
# names the device alone, without the [/subvolume] a btrfs root adds to it.
#
# When any of this cannot be established, set `root_why` to the reason and return 1.
# A caller that has to keep away from the root's disk must then stop: without an answer,
# any disk can be that one.
find_root() {
    root_why=''
    root_devices=''
    root_disk=''
    root_source="$(findmnt -nvo SOURCE / 2>/dev/null)" || root_source=''
    case "$root_source" in
        '') root_why="findmnt cannot name root's source"; return 1 ;;
        /dev/*) ;;
        *) root_why="root's source $root_source is not a block device"; return 1 ;;
    esac
    if ! root_devices="$(lsblk -rnso MAJ:MIN,TYPE,PATH "$root_source" 2>/dev/null)"; then
        root_why="lsblk cannot walk the devices under $root_source"
        return 1
    fi
    root_disk="$(printf '%s\n' "$root_devices" | awk '$2 == "disk" && !n++ { print $3 }')"
    if [ -z "$root_disk" ]; then
        root_why="the devices under $root_source reach no disk"
        return 1
    fi
}

# Whether the device with number $1 (MAJ:MIN) is the root's source or under it. The
# number is what is compared, because one device has several paths. Call it only after
# find_root succeeds. No tool is run, so there is none whose failure reads as "no".
root_is_on() {
    case "
$root_devices" in
        *"
$1 "*) return 0 ;;
    esac
    return 1
}
