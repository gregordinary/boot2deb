# The `data-volume` feature

This feature mounts a second disk for data, and keeps that data when you flash a new
image. The disk is recognized by its label, so a new image mounts it again.

It suits a board whose system is on one medium and whose large disk is another:

- A Turing RK1, with the system on eMMC and data on an NVMe disk. `tpi flash` writes only
  the eMMC, so the data stays.
- A Chromebook, with the system on eMMC and data on an SD card.
- A single-board computer, with the system on an SD card and data on a USB disk.

Keep the bootloader, the kernel and the root filesystem on the medium you flash, and only
data on the other one.

## Configuration

Add the feature and at least one `[[data_volumes]]` entry to the recipe. boot2deb rejects
one without the other.

```toml
features = ["data-volume"]

[[data_volumes]]
match  = { kind = "nvme" }   # or { device = "/dev/nvme0n1" }
label  = "b2d-data"
mount  = "/srv"
fstype = "ext4"
create = "if-blank"
```

| Key | Meaning |
|---|---|
| `match` | Which disk to use: a kind (`nvme`, `sata`, `usb` or `mmc`), or one device node. |
| `label` | The filesystem label. It identifies the volume after a new image is flashed. |
| `mount` | Where to mount it: an absolute path without spaces, and not a system directory such as `/usr` or `/home`. |
| `fstype` | The filesystem. `ext4` is the default and the only value. |
| `create` | `if-blank` creates the volume on a blank disk, and is the default. `never` creates nothing. |

If a kind matches more than one disk, the board refuses to choose. Set `device` instead.

The kernel reports how each disk is connected, and a disk must match the kind you set. A
`/dev/sd*` disk with no reported connection is skipped, because it could be SATA or USB.
The eMMC's boot partitions (`mmcblk<n>boot<n>`) never match `mmc`.

The build adds the volume to `/etc/fstab` with `nofail` and a 10-second timeout. A missing
or broken data disk does not stop the board from booting.

## First boot

On first boot, a script handles each volume. It takes the first of these steps that
applies:

1. **Use it.** If a filesystem already has the label, mount it. It is never formatted.
2. **Create it.** If the disk is blank and `create` is `if-blank`, make one partition,
   format it with the label, and mount it.
3. **Refuse.** Otherwise, write the reason to the log and leave the disk alone.

> [!CAUTION]
> Creating a volume overwrites the disk. The script does it only on a disk that passes all
> of the checks below. To rule it out completely, set `create = "never"` and prepare the
> volume yourself.

A disk is blank only if all of these are true:

- It is one whole disk that can be written, and not a partition.
- It is not under the root filesystem. The script follows LUKS, RAID and device-mapper
  layers down to the disk. If it cannot, it creates no volume on that boot.
- Nothing on it is mounted, it has no partitions, and nothing else uses it.
- `wipefs` finds no signature: no partition table, filesystem, RAID or LUKS header.
- 64 samples of 1 MiB, spread evenly from its first MiB to its last, are all zeros or all
  ones.

If a check fails to run, or its tool is missing, the disk does not count as blank.

The samples find data that has no signature, such as encryption without a header. They do
not cover the whole disk, so data that lies only between two samples is not found.

Before it writes the partition table, the script records the new partition's PARTUUID in
`/var/lib/boot2deb`. If the power fails before the filesystem is ready, the next boot
recognizes the partition by that record. It formats the partition only if that is still
blank, and otherwise logs the command to run by hand.

## Changing the label

An image with a different label does not recognize the old volume, and refuses the disk. To
change the label, run `e2label` on the board and change the recipe at the same time.

## Tests

`test-ladder.sh` checks that the script never formats a disk it should refuse. It uses
fake disk tools and no real disk. `cargo test` runs it, or you can run it from the
`boot2deb` directory:

```sh
sh features/data-volume/test-ladder.sh
```
