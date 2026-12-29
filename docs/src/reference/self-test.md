# The on-image self-test

`boot2deb-selftest` is a small shell program on every image. It compares what the image
is supposed to have with what is running on the board, and it reports every difference.

It finds faults on a board that boots and logs in, but has something missing. For example:

- A GPU driver that cannot find its firmware file
- A `/boot` with no initramfs
- A sound card that never appeared
- A PREEMPT_RT kernel in place of the usual one

Run it on the board, as root. It needs root to read the kernel log and the initramfs.

```sh
sudo boot2deb-selftest
```

```
turing-rk1 / forky / rk3588-mainline

boot-method-rockchip-rkbin
  ok      file              /boot/vmlinuz-*
  ok      file              /boot/initrd.img-*
identity
  ok      kernel-release    7.4.0
  ok      kernel-flavor     arm64
  ok      dtb               rockchip/rk3588-turing-rk1.dtb
  ok      single-kernel     7.4.0-1-arm64
  ...
soc-rk3588
  ok      firmware          arm/mali/arch10.8/mali_csffw.bin
  FAILED  driver-bound      fb000000.gpu panthor  (no /sys/bus/*/drivers/panthor/fb000000.gpu)
  ...

15 ok, 1 failed. Failures are what this image was expected to have and does not.
```

Each line has one of four results:

| Result | Meaning |
|---|---|
| `ok` | The check passed. |
| `FAILED` | The check failed. The reason follows in parentheses. |
| `n/a` | The check does not apply in this mode. |
| `skipped` | The check could not run. The reason follows in parentheses. |

The exit status is for scripts:

| Status | Meaning |
|---|---|
| 0 | Nothing failed. |
| 1 | At least one check failed. |
| 2 | The image has no checks, or the command line is wrong. |

## The check files

The checks come from the config layers. A layer lists its checks in an `[[expect]]` array.
The build writes each layer's checks to a file of their own in
`/etc/boot2deb/selftest.d/`. The `h96-max-m9/media-accel` image has these files:

| File | Source |
|---|---|
| `arch-arm64.checks` | `arches/arm64.toml` |
| `boot-method-rockchip-rkbin.checks` | `boot-methods/rockchip-rkbin.toml` |
| `device-h96-max-m9.checks` | `devices/h96-max-m9.toml` |
| `feature-media-accel-v4l2.checks` | `features/media-accel-v4l2.toml` |
| `identity.checks` | The build itself. See [The generated checks](#the-generated-checks). |
| `kmod-aic8800.checks` | `kmods/aic8800.toml` |
| `loader-extlinux.checks` | `loaders/extlinux.toml` |
| `soc-rk3576.checks` | `socs/rk3576.toml` |

The output groups its lines by file. A failed check therefore shows which layer to look
at, for a fault or for a check that is out of date. Two layers can list the same check,
and it then runs twice.

Each line of a file is one check: its kind, then its argument. A blank line, or a line
that starts with `#`, is ignored. There is no quoting.

## The check kinds

A layer can use these kinds:

| Kind | Passes when | Example |
| --- | --- | --- |
| `file` | The absolute path exists. `*` matches any name. | `file /boot/initrd.img-*` |
| `esp-file` | The path exists on the EFI system partition, mounted at `/boot/efi`. `*` matches any name. | `esp-file /EFI/BOOT/BOOTAA64.EFI` |
| `dtb` | The device tree file is installed where one of the supported kernels puts it. | `dtb rockchip/rk3588-turing-rk1.dtb` |
| `firmware` | The file exists where the kernel looks for it, plain or compressed. That is `/lib/firmware`, its `updates` directory, and the directory of the running release in either. | `firmware arm/mali/arch10.8/mali_csffw.bin` |
| `driver-bound` | `/sys/bus/*/drivers/<driver>/<device>` exists. | `driver-bound fb000000.gpu panthor` |
| `devnode` | The device node exists under `/dev`. `*` matches any name. | `devnode /dev/dri/renderD128` |
| `sound-card` | The name appears in `/proc/asound/cards`. | `sound-card H96 Analog` |
| `no-dmesg-match` | The extended regular expression does not match the kernel log. | `no-dmesg-match SError\|Synchronous External Abort` |

A kind the program does not know is reported as `skipped`, never as failed.

## The generated checks

The build writes `identity.checks` from the lock and the resolved device, so these checks
cannot disagree with the pinned versions. The file can also contain `dtb` and `esp-file`
lines. An image with the `extlinux` loader checks for the board's DTB on `/boot`. An
image with the `efi` loader checks for GRUB and the DTB on the EFI system partition.

A layer cannot use the kinds below:

| Kind | Passes when | Example |
| --- | --- | --- |
| `initramfs-module` | The module is built into the kernel or is in its initramfs. | `initramfs-module dw_mmc-rockchip` |
| `kernel-flavor` | `uname -r` ends in the flavor and is not its `-rt-` variant. | `kernel-flavor arm64` |
| `kernel-release` | `uname -r` starts with the pinned release. A `v7.4` tag gives `7.4.0`. | `kernel-release 7.4.0` |
| `single-kernel` | `/boot` has exactly one kernel, and the only module tree is that kernel's. | `single-kernel` |
| `unique-partuuid` | Each PARTUUID the system mounts by belongs to one attached partition. | `unique-partuuid` |

A Debian kernel has no `kernel-release` check, because its version comes from the suite.
A kernel pinned to a branch or a bare commit has none either.

### `initramfs-module`

There is one line for each module in the board's
[`[initramfs] modules`](config-model.md#initramfs-modules) lists. The
build checks its own initramfs for them. This check repeats that test on the board, where
a kernel upgrade builds a new initramfs. To add a module, add it to that list.

### `single-kernel`

A build installs exactly one kernel. A second one on a new image means that a feature or a
`--deb` addition brought it in. The check also fails when the module tree is for a
different version from the kernel. It reports the versions it found and removes nothing.

The check describes the image as it was built, so it can fail later on a healthy board:

- An `apt upgrade` installed a new Debian kernel. apt keeps the old one too.
- You installed a compiled kernel at a new
  [revision](reproducibility.md#the-kernels-revision-and-configuration), beside the old one.

To keep two kernels, delete the `single-kernel` line from
`/etc/boot2deb/selftest.d/identity.checks`.

### `unique-partuuid`

Disks written from one image have the same partition identifiers. With two of them
attached, a boot mounts whichever it finds first, which can be the wrong one. The check
reads the PARTUUIDs in the kernel command line and `/etc/fstab`. It fails for each one
that more than one attached partition has:

```
  FAILED  unique-partuuid   PARTUUID 2222bbbb-02 is on 2 partitions: /dev/mmcblk0p2 /dev/sda2, mounted from /dev/mmcblk0p2  (detach one, or press it with --fresh-identity)
```

`boot2deb-partuuid-check.service` runs the same test at every boot. When it finds a
duplicate, it writes a warning to the kernel log and the service fails. The boot
continues. The service does not see a disk that is attached later, but the self-test does.

To give a second medium its own identifiers, [press](../press.md) it with
`--fresh-identity`.

## Writing a check

Add an `[[expect]]` entry to the layer that the fact belongs to. This one checks that the
RK3588's GPU driver is bound:

```toml
[[expect]]
check  = "driver-bound"
device = "fb000000.gpu"
driver = "panthor"
```

Choose the layer by what the fact is about:

| Layer | For |
|---|---|
| `boot-methods/` and `loaders/` | Files the board needs in order to boot |
| `devices/` | What one board has wired up |
| `features/` | What the feature installs or enables |
| `kernels/` | What the kernel's patches and fragments add, and firmware its drivers load |
| `kmods/` | What the module needs in order to run |
| `socs/` | What every board with the SoC has |

Put a check for non-free firmware on the kernels that can load it. A `libre` kernel cannot
load it, so the same check on the SoC layer would fail on a correct libre image.

Any command that reads the config, such as `boot2deb resolve`, rejects an unknown kind, a
missing argument or an argument of another kind.

Keep a `no-dmesg-match` pattern narrow. A pattern that matches a harmless line makes every
run fail.

If a limitation can be checked by a program, write a check for it. If it cannot, write it
as a caveat in the layer. See the [config model](config-model.md).

## Running it every boot

Set this in the recipe. The self-test then runs once per boot, after
`multi-user.target`, and logs to the journal. It is off by default.

```toml
selftest_on_boot = true
```

To see the result of the last boot, run:

```sh
journalctl -u boot2deb-selftest -b
```

A failed check also makes the service fail, so it appears in `systemctl --failed`. The
service does not run in a virtual machine, because the hardware checks describe the board.

## Running it over SSH

The exit status passes through SSH, so a script can check several boards:

```sh
ssh debian@<board> 'sudo boot2deb-selftest'
```

`sudo` asks for a password unless the recipe sets `sudo = "nopasswd"`. Add `-t` to the
`ssh` command to type it.

For a board with no network, use its serial console, or set `selftest_on_boot`.

## Checking a mounted image

`--root` checks a mounted or extracted root filesystem on another machine. `--mode
userland` limits the run to files on the disk:

```sh
boot2deb-selftest --root /mnt/image --mode userland
```

In userland mode:

- The kernel checks read `/boot` instead of `uname -r`.
- The hardware checks and `esp-file` report `n/a`.

With `--root`, `unique-partuuid` also reports `n/a`, because the attached disks are the
host's.

[`boot2deb try`](try.md) uses userland mode to run the self-test in a virtual machine.
