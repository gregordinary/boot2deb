# Data volumes

A data volume is a second disk for your data and nothing else. The operating system
isn't on it, so you can reflash the board and keep your files. The new image finds the disk by
its label and mounts it again.

## When to use one

Many boards can only be flashed on one disk, which often isn't the big one. The Turing RK1 is
a good example. The Turing Pi can write its eMMC over the network, but not its NVMe disk.

If you put the system on the eMMC and your data on the NVMe disk, you can flash a new image at
any time. The data stays where it is.

The same goes for a Chromebook with an SD card, or a small board with a USB disk. If you want
the whole system on the NVMe disk instead, see [Turing RK1](boards/turing-rk1.md).

## Declaring one

No recipe that ships with boot2deb has a data volume, because only you know which disks your
board has. Add one to a recipe of your own, as in
[Adapting a shipped recipe](tutorials/adapting-a-recipe.md). It needs both of these, and
boot2deb refuses the recipe if one is missing:

- The `data-volume` feature, which sets up the disk on the first boot.
- A `[[data_volumes]]` block, which says which disk to use and where to mount it.

```toml
features = ["jellyfin", "media-accel-rockchip", "data-volume"]

[[data_volumes]]
match  = { kind = "nvme" }   # or { device = "/dev/nvme0n1" }
label  = "b2d-data"
mount  = "/srv"
fstype = "ext4"              # optional, the default
create = "if-blank"          # optional, the default; or "never"
```

| Field | What it means |
| --- | --- |
| `match` | Which disk to use. See [Choosing the disk](#choosing-the-disk) |
| `label` | The label that identifies the volume, up to 16 bytes. A later image has to use the same one |
| `mount` | Where to mount it. See [Choosing the mount point](#choosing-the-mount-point) |
| `fstype` | The filesystem. Only `ext4` for now |
| `create` | `if-blank` formats the disk if it's empty. `never` only uses a volume that you prepared yourself |

Before you build, run `boot2deb resolve` to see what the first boot will look for:

```
data volume  : b2d-data on nvme -> /srv (ext4, create if blank)
```

### Choosing the disk

`kind` picks a disk by how it's connected: `nvme`, `sata`, `usb` or `mmc`. It works if the
board has exactly one disk of that kind. If it has more, the image doesn't guess, and leaves
them all alone. In that case, name the disk:

```toml
match = { device = "/dev/sda" }
```

This has to be a whole, writable disk. A link such as
`/dev/disk/by-id/...` works too, and it keeps pointing at the same disk if the names change.

To see how the disks are connected, run `lsblk -o NAME,TRAN` on the board. The name isn't
enough, because SATA and USB disks are both called `/dev/sd*`. The disk that the system runs
from is never used, even if you name it here.

### Choosing the mount point

`mount` is an absolute path without spaces, such as `/srv` or `/mnt/media`. boot2deb refuses a
path that would hide part of the system:

- `/`, and anything in `/usr`, `/etc`, `/boot`, `/dev`, `/run`, `/tmp`, `/root` or another
  system directory.
- `/home`, `/var` and `/var/lib` themselves. A directory below them, such as `/home/media` or
  `/var/lib/jellyfin`, is fine.

## The first boot

For each volume, the image does the first of these that fits:

1. **Use it.** If a filesystem already has the label, mount it. It's never formatted. A board
   that you reflash gets its data back this way.
2. **Create it.** If the matching disk is blank and `create` is `if-blank`, partition it,
   format it with the label and mount it.
3. **Leave it alone.** In every other case, log the reason and don't touch the disk.

A disk only counts as blank if the image can prove it. It has to be readable, with nothing
mounted from it, and with no trace of a partition table, filesystem, RAID or encryption. If a
check can't run, or the disk is smaller than 2 MiB, the image leaves the disk alone.

The image also reads 64 samples of 1 MiB, spread from the start of the disk to the end. Every
one has to be empty. This finds most data that has no label of its own, such as a disk that's
encrypted without a header.

> [!CAUTION]
> The samples don't cover the whole disk. If a disk could have data like that, don't connect it
> for the first boot, or use `create = "never"`.

To see what it decided, run this on the board:

```sh
journalctl -u boot2deb-firstboot | grep data-volume
```

If the power fails while the image is creating a volume, the next boot finishes the job. It
only does that if the new partition is still blank. Otherwise it leaves the disk alone, and the
log has the command to finish by hand.

A missing or broken data disk never stops the board from booting. The mount point is just
empty.

### Adding the disk later

The image only creates a volume on its first boot. If you connect the disk after that, prepare
it yourself.

> [!CAUTION]
> These commands erase the disk. Check its name with `lsblk` first.

```sh
echo 'type=linux' | sudo sfdisk --label gpt /dev/nvme0n1
sudo mkfs.ext4 -L b2d-data /dev/nvme0n1p1
sudo mount /srv
```

Use the label and mount point from your recipe. The board mounts the volume by itself from
then on.

## Renaming a volume

A new image looks for the label in its recipe. If you change the label there, change it on the
disk too, before you flash the new image:

```sh
sudo umount /srv
sudo e2label /dev/nvme0n1p1 new-label
```

If you forget, the new image won't find the volume and leaves the disk alone. Your data is
safe. Change the label, and then mount it.
