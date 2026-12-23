# Trying an image before flashing

`boot2deb try` boots the built image under QEMU and asserts that the userland
works. It runs before a card is written, a board is opened, or a serial console
is wired.

It is the answer to the failure class that survives a clean build and a clean
flash:

- The journald that SIGILLs on its first message.
- The first-boot hook that shipped without its executable bit, and bricks the
  *second* boot.
- The account whose first-boot password does not actually log in, or does not
  expire when it is meant to.

```sh
# Boot the built image twice under QEMU and assert the userland works.
boot2deb try turing-rk1/forky

# Keep the booted disk for a post-mortem, and allow a slower first boot.
boot2deb try turing-rk1/forky --keep-disk --timeout 1800
```

```
try turing-rk1/forky: PASS
  first boot   running, first-boot completed, selftest: 11 ok, 4 not applicable.
  second boot  running, first-boot did not re-run, selftest: 11 ok, 4 not applicable.
```

## What it asserts

One run is two boots of the same disk, and each boot must pass all of:

1. systemd reaches the `running` state — no unit in `systemctl --failed`.
2. The image's account logs in on the serial console with its first-boot
   password. A generated one comes from the image's credentials file, and a
   [supplied](../access.md#supplying-your-own-password) one from the file named by
   `--password-file`. The first login walks the forced password change an expired
   password requires. That change must happen exactly when the image is configured
   to expire the password (`first_boot_password_expire`). A login that skips it, or
   demands it of a standing password, fails. That the whole conversation works *is* the
   account assertion, not a side effect of it.
3. `first-boot` ran to completion and wrote its stamp — and, on the second
   boot, **did not run again**. The second boot is the whole reason `try`
   exists as more than a smoke test: a brick-on-second-boot image passes every
   single-boot check ever written.
4. The [on-image self-test](self-test.md) passes in userland mode. That is the
   disk-content half of the board's expectations (kernel on `/boot`, firmware
   files, initramfs modules), checked inside the guest, with the hardware
   checks reported not-applicable rather than failed.

`try` exits non-zero on the first assertion that fails, with the guest's
console tail in the error.

## An `efi` image boots through firmware first

An image whose [loader](config-model.md#the-loader-is-its-own-axis) is `efi` gets one
more boot, before the two above. The guest gets the disk and the distribution's UEFI
firmware for `-M virt`: edk2's ArmVirtQemu, from the `qemu-efi-aarch64` package of the
image's own archive. It gets nothing else. There is no kernel on QEMU's command line, no
boot entry in the firmware's variables, and no network to try first. It passes when:

1. The firmware finds GRUB at the removable-media path on the image's EFI system
   partition, and GRUB reaches its menu. GRUB draws the menu only once its core image
   has found `/boot/grub` on the rootfs partition beside it and read `grub.cfg` there.
2. The menu's default entry loads the image's own kernel and initramfs, with no
   `error:` from GRUB.
3. The kernel GRUB handed off to is running. The QEMU monitor reads the CPU's program
   counter, which arm64 Linux moves to the upper half of the address space. A CPU
   already in user mode passes too. The firmware, GRUB and the kernel's EFI stub all run
   from the lower half.

```
try nanopi-r6s/efi-forky: PASS
  UEFI boot    firmware -> GRUB (removable path) -> Linux 7.3.4-1-arm64 running (PC=ffffa71a7d2644b8 EL1h)
  first boot   running, first-boot completed, selftest: 8 ok, 9 not applicable.
  second boot  running, first-boot did not re-run, selftest: 8 ok, 9 not applicable.
```

The guest is stopped as soon as the kernel is seen running, before it could mount
anything. The userland boots that follow therefore start from the disk exactly as built.
The firmware keeps no variable between boots, as a board's firmware keeps none. The image
has to boot from the removable-media path alone, as it does on the board.

The two userland boots then mask the EFI system partition's mount. Its filesystem
driver is a module of the fixture kernel's (see below), which the image's
`/lib/modules`, the board kernel's, cannot provide. The selftest reports the
partition's files not applicable in userland mode, since this phase reads them through
the firmware instead.

## What it deliberately does not test

The **board**. The guest machine is `-M virt`: no RK3588, no panel, no codec.
The hardware half of the selftest runs on the device, not here.

The board's **firmware**. u-boot, the extlinux menu it reads, and the depthcharge
signing are exercised on hardware only. Under the `efi` loader the firmware is
ArmVirtQemu rather than the board's u-boot. The test covers the image's half of the
UEFI contract: the partition, the loader at the removable path, the menu, and the
kernel. `try` replaces a flash-plus-serial-console cycle for those faults
and for userland ones, and replaces nothing else.

The shipped kernel does not run the userland boots. It is configured from the board's
fragments, for the board's console and devices, and nothing guarantees it reaches a
login under `-M virt`. Changing it to serve the test would change what ships, which is
backwards. The UEFI phase runs it only as far as the hand-off.

The guest boots the **suite's own generic kernel**, named per architecture by the
distro layer's `virt_kernels` table. That is `linux-image-arm64` or
`linux-image-armmp` on Debian, and `linux-image-virtual` on Ubuntu. An architecture
the table leaves out has no `try`. The kernel is fetched and installed through the
same provisioner every root here is built with.

Its initramfs is built by `initramfs-tools` inside a target-arch root `try`
provisions for the harvest and discards afterwards. The harvest names the virtio and
ext4 drivers the guest boots with, and fails when the built initramfs lacks one. It also
names `cfg80211`, because `wpa_supplicant` exits on a kernel without `nl80211`.

The kernel is a fixture, and the userland is what is under test. For a `distro-package`
kernel build the two coincide, and `try` says so. The UEFI firmware an `efi` image needs
is harvested from the same root. The fixture is cached under the recipe's work dir. A run
harvests it again when the cached initramfs was built with a different module list.
`--refresh-fixture` harvests it again when the suite's kernel or firmware moves.

## Mechanics worth knowing

- The image artifact is never booted directly. The run decompresses a copy
  under `<work-dir>/try/` and boots that. `--keep-disk` keeps it afterwards.
  The forced first-login change means the kept disk's password is no longer the
  generated one, and the run's report prints the one now set.
- The run needs the build's artifacts *and* its provenance manifest (for the
  password), so it follows `boot2deb build` — the build's closing hint says so.
- `systemd-modules-load.service` is masked on the guest's kernel command line.
  The image force-loads board-kernel modules the fixture kernel cannot have,
  and that is a fact about this boot, not about the image.
- A 32-bit ARM guest runs on `-M virt,highmem=off`. The machine otherwise puts its PCIe
  configuration window above 4 GiB, which Debian's `armmp` kernel cannot address.
- A guest that exits early, on a kernel panic for example, ends the run at once. The
  error quotes the end of its console output.
- Runtime is minutes under TCG emulation on an x86 host — this replaces a
  flash-and-serial cycle, not a unit test. On a matching host with `/dev/kvm`
  (an arm64 box building arm64 images), KVM makes it fast.
- The fixture root is `try`'s own rather than one of the build's compile roots.
  It is provisioned with a real range of ids. The `systemd` in it chowns to
  `systemd-network` as it configures, and sets a POSIX ACL naming `adm`. A
  compile root maps one id, so it could not configure that package at all. The
  practical consequence is that `try` needs the same `newuidmap`/`newgidmap`
  helpers and subuid range a build does, which `doctor` already checks.
- `qemu-system-aarch64` / `qemu-system-arm` is the one host tool involved, and
  it is optional. `boot2deb doctor <recipe>` lists it as such, with the package
  name for the host distro.
