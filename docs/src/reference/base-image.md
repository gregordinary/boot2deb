# What the base image contains

This page lists what every boot2deb image contains before any SoC, device or feature
package is added, and why.

## Sources of packages

An image's packages come from these places:

- The distribution's `required` and `important` packages. They are the base system, with
  `apt`, `systemd`, `bash` and other basic tools.
- The `packages` list in `base.toml`.
- The distro layer, for packages such as the DHCP client.
- The hardware layers: the SoC, the boot method and the device.
- The loader, and each feature the recipe selects.

Packages for hardware come from the hardware layers. Wi-Fi tools and Bluetooth come from
there, and the media stack comes from a feature.

An image contains less than an ordinary Debian install, for two reasons:

- boot2deb installs `Depends` only. It never installs `Recommends`.
- Packages of priority `standard` are not part of the base system.

A package that a normal install gets in one of those ways must be listed in `base.toml`.
`ca-certificates` is an example. It is priority `standard`, and libcurl only recommends
it. Without its own entry, `curl` and `wget` could not fetch an `https` address.

## What `base.toml` adds

Each size is the installed size on Debian forky for arm64, with the package's
dependencies. The sizes were added up from the archive's `Installed-Size` figures. To
measure a build of your own, use [`boot2deb size`](cli.md#where-the-size-went).

| Packages | Purpose |
|---|---|
| `dbus`, `libpam-systemd`, `sudo` | Login sessions and root access. |
| `fdisk` | Its `sfdisk` grows the root partition on first boot. |
| `openssh-server`, `openssh-client` | SSH in both directions. The server is on by default. See [The account, sudo, and SSH keys](../access.md). |
| `ca-certificates`, `curl`, `wget`, `rsync` | Downloading and copying files. |
| `bind9-dnsutils` (~6 MiB) | `dig` and `host`, for finding network faults. |
| `unzip`, `zip`, `xz-utils`, `zstd` | Archives. |
| `pciutils`, `usbutils` | `lspci` and `lsusb`, for listing hardware. |
| `htop`, `lsof`, `psmisc`, `xxd` | Looking at a running system and at file contents. |
| `file` (~10.6 MiB) | Identifying files. Most of the size is its database, `libmagic-mgc`. |
| `bash-completion`, `man-db` (~9.2 MiB for `man-db`) | Shell completion, and a reader for the manual pages that other packages install. |
| `locales`, `keyboard-configuration`, `console-setup` (~44 MiB) | Changing the language and keyboard with no network. See [Locale, timezone, and keyboard](../localization.md). |

## What the distribution adds

Three parts differ between distributions, so the layers under `distros/` set them:

| Part | Debian | Raspbian | Ubuntu |
|---|---|---|---|
| initramfs generator | `initramfs-tools` | `initramfs-tools` | `dracut` |
| Time client | `systemd-timesyncd` | `systemd-timesyncd` | `chrony` |
| Wired network | `dhcpcd` | `dhcpcd` | netplan, with `systemd-networkd` |

A recipe can select the other initramfs generator. For the time client, see
[The clock and time sync](../clock.md).

RK3288 and RK3576 boards and the Raspberry Pi boards have the `wifi` feature. It uses
NetworkManager, which also manages Wi-Fi, in place of `dhcpcd`. The Debian and Raspbian layers also leave
out `isc-dhcp-client`, so that an image has one DHCP client.

On Ubuntu, `ubuntu-minimal` brings in netplan. The Ubuntu layer adds the netplan file that
brings up every wired interface with DHCP.

## Packages left out

| Not included | Reason |
|---|---|
| `locales-all` | It takes 231 MiB. The 17 generated locales take 19.2 MiB. |
| A desktop, display manager or browser | Images have no graphical interface by default. Install one with `apt`. |
| `avahi-daemon` (mDNS) | It would open a network service that you did not ask for. |
| `unattended-upgrades` | Packages would change without you, and the image's provenance record would no longer match. |
| `smartmontools`, `nvme-cli`, `mtd-utils` | They are for hardware many boards lack. A tool for one board belongs in that board's layer, as `ir-keytable` does for the H96 MAX M9. |
| Compilers and build tools | An image does not build software. |
| `uidmap` | boot2deb needs it to build images, and a board does not do that as shipped. |

To build boot2deb images on a board, install `uidmap` and `build-essential`. `uidmap`
takes 759 KiB. `build-essential` adds 47 packages and just over 1 GiB. `boot2deb doctor`
lists anything else that is missing, with the command for your distribution.

## Adding packages

On a running board, use `apt` as usual: `sudo apt install tmux`.

To add a package to the images you build, add it to a layer in your own
[overlay](overlays.md):

| Layer | For |
|---|---|
| `base.toml` | Every image |
| A SoC or device layer | A package the hardware needs |
| A feature | A package that only some recipes need |

A list in an overlay replaces the shipped list, so for `base.toml` and the hardware
layers, repeat the shipped entries. A feature of your own has only your packages in it.

There is no command-line flag for adding a package. The lock records the config an image
was built from, so every package has to be in that config. See the
[config model](config-model.md).
