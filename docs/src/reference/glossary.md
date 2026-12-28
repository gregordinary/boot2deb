# Glossary

This page defines the terms boot2deb coins, and the standard terms it uses in its own
sense. Terms that the Debian, Linux kernel or U-Boot documentation already defines, such
as rootfs, initramfs, suite and pocket, are not listed.

| Term | Definition | Source | Nearest standard term |
|---|---|---|---|
| axis | One independent choice in a build point: the device, kernel, u-boot series, BL31, suite, layout, loader or feature list. A recipe sets the ones it needs. The device and its boot method supply the defaults. | Coined | Build parameter |
| board profile | A `depthcharge-tools` codename for a set of firmware behavior, such as the largest kernel the firmware can load. It describes the firmware on a unit, not the board model. | depthcharge-tools | |
| boot method | The hardware layer for how a board's firmware loads the kernel (`boot-methods/<name>.toml`), such as `depthcharge`. It is not U-Boot's bootmeth, which finds an operating system from inside U-Boot. | Coined | Boot flow |
| build point | One value on every axis, which a build turns into an image. A recipe defines one. A recipe with added features (`turing-rk1/forky+jellyfin`) defines another without a new file. | Coined | Build configuration |
| capability | A label that one feature provides (`provides`) and another requires (`requires_capability`). A build is rejected when no selected feature provides a required one. | Coined | Virtual package (Debian Policy) |
| device | The hardware layer for one board model (`devices/<board>.toml`). It sets the board's SoC and boot method, and lists the kernels and suites the board supports. | Coined | Machine (Yocto) |
| feature | A named addition to the base image (`features/<name>.toml`): packages, files, and sometimes kernel configuration. A build can select any number of them. | Coined | Image feature (Yocto) |
| kmod | The config layer for one out-of-tree kernel module (`kmods/<name>.toml`). The module is built as a `.deb` for the build's kernel. The word does not mean Debian's package of module tools. | Coined | Out-of-tree module (Linux kernel documentation) |
| layer | One of the config files that describe a board's hardware. They merge in order, from architecture to SoC to boot method to device. A later file's value wins, so each file contains only what differs. | Coined | Yocto layer |
| loader | The axis that selects what starts the kernel (`loaders/<loader>.toml`). `extlinux` is a menu that u-boot reads from the rootfs, and `efi` is GRUB on an EFI system partition. | Coined | Bootloader |
| lock | The file that `update` writes beside a recipe (`<leaf>.lock`). It records the pin of every source the build uses. | Coined | Cargo's `Cargo.lock` |
| overlay | A directory of your own config layers, merged over the shipped ones (`--overlay <dir>`). It is not the `overlay/` directory inside a layer, whose files are copied into the image. | Coined | Buildroot's `BR2_EXTERNAL` tree |
| patch series | An ordered set of patches applied to a source tree before it compiles. A manifest in the separate `patches` repository lists them. | Linux kernel documentation | |
| pin | The exact version of a source that a lock records: a commit for a git source, or a content hash for a firmware file. It is not apt pinning, which sets a package's priority. | Coined | Locked revision |
| press | The step that writes a built image to a file for flashing (`boot2deb press`), with optional settings for one unit. It uses the finished build and does not rebuild it. | Coined | Image customization |
| recipe | A file that defines one build point (`recipes/<device>/<leaf>.toml`). An axis it leaves out takes its default, and its lock records the exact pins. | Coined | Yocto image recipe |
| seed | The small FAT partition on every image (`b2d-seed`), with settings for one unit in `seed.txt`. First boot applies them to the system. | Coined | cloud-init NoCloud seed |
| support claim | A recipe's `[support]` statement of how far its build point has been tested: `validated`, `expected` or `experimental`, with a date. It applies to the recipe's current pins only. | Coined | Support tier |
