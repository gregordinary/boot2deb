# Trying an image before flashing

`boot2deb try` boots a built image under QEMU and checks that its userland works. It needs
no board, no card and no serial console.

A build can succeed and still produce an image that fails later. `try` finds faults such
as these:

- A service that fails or crashes at boot.
- A first-boot password that does not log in, or does not expire when it should.
- An image that boots once and then fails on its second boot.

```sh
# Boot the built image twice under QEMU and check the userland.
boot2deb try turing-rk1/forky

# Keep the booted disk for inspection, and allow a slower first boot.
boot2deb try turing-rk1/forky --keep-disk --timeout 1800
```

```
try turing-rk1/forky: PASS
  first boot   running, first-boot completed, selftest: 9 ok, 7 not applicable.
  second boot  running, first-boot did not re-run, selftest: 9 ok, 7 not applicable.
```

## Requirements

- Build the image first with `boot2deb build`. `try` uses the build's artifacts and its
  record of the image's password.
- Install QEMU's system emulator for the image: `qemu-system-aarch64` for arm64, or
  `qemu-system-arm` for armhf. `boot2deb doctor <recipe>` checks for it and gives the
  package name for your distribution.
- A run takes several minutes on an x86 host, which has to emulate the ARM CPU. An arm64
  host runs an arm64 image much faster if you can open `/dev/kvm`. If you cannot, `try` says
  so and emulates the CPU.

`try` also needs `newuidmap`, `newgidmap` and a range of subordinate user ids, as a build
does. `doctor` checks those too.

`try` cannot boot a Raspbian image. QEMU's `virt` machine does not support ARMv6, and the
Raspbian layer has no kernel for a virtual machine.

## What a run checks

A run boots the same disk twice. Each boot must pass all of these checks:

1. **The system starts.** systemd gets to the `running` state, with no failed unit.
2. **The account logs in.** `try` logs in on the serial console with the first-boot
   password. A password that is set to expire must force a change at the first login, and
   one that is not must not. See
   [Keys and password expiry](../access.md#keys-and-password-expiry).
3. **First boot runs once.** The `first-boot` service completes on the first boot. It
   must not run again on the second.
4. **The self-test passes.** The [on-image self-test](self-test.md) runs in userland mode.
   It checks the files on disk, such as the kernel, the firmware and the initramfs
   modules. It reports the hardware checks as not applicable.

A generated password comes from the image's credentials file. For a
[password you supplied](../access.md#supplying-your-own-password), pass
`--password-file <path>`, or `--password-file -` to read it from standard input.

`try` stops at the first check that fails. It exits with a non-zero status, and the error
quotes the end of the guest's console output. A guest that exits early, for example on a
kernel panic, ends the run at once.

## The UEFI boot of an `efi` image

An image whose [loader](config-model.md#the-loader) is `efi` gets one more
boot, before the two above. The guest has only the disk and a UEFI firmware. The firmware
is edk2's ArmVirtQemu, from the distribution's `qemu-efi-aarch64` package. The boot passes
when:

1. The firmware finds GRUB at the removable-media path on the image's EFI system
   partition.
2. GRUB finds `/boot/grub` on the root filesystem and shows its menu.
3. The menu's default entry loads the image's own kernel and initramfs, with no `error:`
   from GRUB.
4. The kernel starts to run. `try` reads the CPU's program counter from the QEMU monitor
   to confirm this.

```
try nanopi-r6s/efi-forky: PASS
  UEFI boot    firmware -> GRUB (removable path) -> Linux 7.4.0-1-arm64 running (PC=ffffc0e62f2b88c4 EL1h)
  first boot   running, first-boot completed, selftest: 9 ok, 9 not applicable.
  second boot  running, first-boot did not re-run, selftest: 9 ok, 9 not applicable.
```

`try` stops the guest as soon as the kernel runs, before it mounts anything. The two
userland boots therefore start from an unchanged disk. The firmware saves no variables
between boots, so the image has to boot from the removable-media path, as it does on a
board.

The two userland boots do not mount the EFI system partition, because the guest's kernel
has no driver for its filesystem. The self-test reports that partition's files as not
applicable. The UEFI boot is the test that reads them.

## Outside the scope of `try`

- **The board's hardware.** The guest is QEMU's generic `virt` machine. Run the
  [self-test](self-test.md) on the board to check its hardware.
- **The board's firmware.** `try` does not run the board's u-boot, read its extlinux menu
  or check depthcharge signing.
- **The board's kernel**, in the two userland boots. That kernel is configured for the
  board's own hardware, so it is not certain to boot on the `virt` machine. The UEFI
  boot runs it only until it starts.

## The guest kernel

The two userland boots use the distribution's own generic kernel. The distro layer sets
the package for each architecture in its `virt_kernels` table:

| Distribution | Architecture | Package |
|---|---|---|
| Debian | arm64 | `linux-image-arm64` |
| Debian | armhf | `linux-image-armmp` |
| Ubuntu | arm64 | `linux-image-virtual` |

`try` installs that kernel in a temporary root for the image's architecture and builds an
initramfs there with `initramfs-tools`. It adds the virtio and ext4 drivers the guest
needs, and `cfg80211`, which `wpa_supplicant` needs in order to start. The run fails if
the initramfs lacks one of them.

`try` keeps the kernel, the initramfs and any UEFI firmware in the recipe's work
directory, and later runs use them again. To get the distribution's current versions, pass
`--refresh-fixture`.

An image with a `distro-package` kernel uses its suite's kernel already, so the guest
runs the kernel the image ships. `try` prints a note about this.

## The booted disk

`try` never boots the image artifact itself. It decompresses a copy under
`<work-dir>/try/` and deletes that copy after the run. Pass `--keep-disk` to keep it.

The first login changes the password on that disk when the image's password is set to
expire. The new password is random. With `--keep-disk`, the run prints it, because no other
copy exists. `try` never prints the image's own password.

## Guest settings

These settings are part of the guest, not of the image:

- `systemd-modules-load.service` is masked. The image loads modules for the board's
  kernel, and the guest's kernel does not have them.
- A 32-bit guest runs on `-M virt,highmem=off`. Without it, QEMU places the PCIe
  configuration space above 4 GiB, where Debian's `armmp` kernel cannot address it.
