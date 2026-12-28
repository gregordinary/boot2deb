# Overlays

An **overlay** is a directory of your own config layers that boot2deb merges over the
shipped ones. Use it to keep your own boards, recipes and settings in a separate
repository, without changing the shipped tree. Pass it with the global `--overlay <dir>`
flag:

```sh
boot2deb --overlay ~/my-boards build my-tablet/forky
```

The flag works with every command, and you can pass it more than once. All commands then
see the merged tree, so `list-devices` also lists the devices in your overlay.

Each `--overlay` must be an existing directory. A missing or empty path is an error.

## The layout of an overlay

An overlay has the same layout as the shipped tree. Include only the files you add or
change. All of these are read from an overlay:

| Path | Contents |
|---|---|
| `arches/`, `socs/`, `boot-methods/`, `loaders/`, `devices/` | The hardware layers |
| `distros/`, `base.toml` | The distribution layers and the base package set |
| `kernels/`, `kmods/` | Kernel definitions and out-of-tree modules |
| `features/`, `recipes/` | Features and recipes |
| `fragments/`, `blobs/`, `debs/` | Kernel config fragments, keyrings and vendored packages |
| `overlay/`, `overlay-pre/` and `overlay-nonfree/` inside a layer's directory | [Files copied into the image](#the-three-rootfs-trees) |

With an overlay you can:

- **Change one value.** A `devices/turing-rk1.toml` with only `image_size = "8G"` changes
  that field. Every other field comes from the shipped file.
- **Add to a list.** Repeat the whole list with your entry added, because a list replaces
  the shipped one.
- **Add a new board, kernel, feature or recipe.** Add its file, and it builds in the same
  way as a shipped one.

## How overlays merge

boot2deb reads the shipped tree first, then each overlay in the order you pass them. A
later one wins. When the same layer file is in more than one place, the copies are merged:

- **Tables** merge key by key, at every level. Setting one field leaves the others as they
  are.
- **Single values and lists** are replaced. A list in an overlay is the whole new list.

Other files do not merge. A fragment or a keyring in an overlay replaces the shipped file
of the same name. The files in rootfs trees are the exception. Both trees are copied, the
shipped one first, so your file wins when both have the same path.

## The three rootfs trees

A layer can have up to three trees of files for the image. They differ in when they are
copied, and in whether they are:

| Tree | Copied | Layers |
|---|---|---|
| `overlay-pre/` | Before any package is installed, so a package's install scripts can read the files | Any layer |
| `overlay/` | After every package, so its files replace the packages' own | Any layer |
| `overlay-nonfree/` | With `overlay/`, but not in a [libre](config-model.md#a-deblobbed-kernel-decides-the-whole-image) build | A SoC or device layer |

Put non-free firmware that Debian does not package in `overlay-nonfree/`. The RK3288 layer
has two Broadcom files in its tree. This keeps a layer's non-free files in one directory,
where they are easy to review.

Each layer's `overlay-nonfree/` is copied straight after its own `overlay/`. A device's
files are copied after its SoC's, so the device's files win.

## File modes and links

boot2deb sets the mode of every file it copies from these trees:

| Item | Mode in the image |
|---|---|
| Directory | `0755` |
| File with the executable bit set | `0755` |
| Any other file | `0644` |
| File under `/etc/netplan` | `0600`, because netplan warns about a file that others can read |

Git records only the executable bit, so other modes would depend on the umask of whoever
checked the files out. Set the executable bit on a script to keep it executable.

For any other mode, such as `0440` for a sudoers file, set it from a first-boot hook. The
hook runs as root on the board.

A symbolic link is copied as it is, and its target is a path on the board. The build never
follows one on the build host.

The build writes some files itself, such as `/etc/fstab` and `/etc/hostname`. They replace
any file or link of yours at the same path. The build fails if a directory it needs for
one of them is a file or a link in your tree.

## Lock files in an overlay

boot2deb writes a recipe's lock beside the recipe. The lock of an overlay recipe is
therefore in the overlay. The same is true of the package manifest from
`build --save-manifest` and the outputs record from `build --save-outputs`. Commit them
with the recipe.

## Archive keyrings

An overlay cannot replace a distribution's archive keyring, such as
`blobs/keyrings/debian-archive-keyring.gpg`. The build uses that keyring to verify every
package it downloads, so a different one would change whom the build trusts. A build stops
with an error if an overlay has its own copy.

To use the overlay's copy on purpose, pass `build --unsafe-overlay-keyring`.

An overlay can add the keyring of a repository that its own feature uses. It goes in the
overlay's `blobs/keyrings/`.

## Overlay or shipped tree

Use an overlay for your own board, or for settings that only you need. Edit the shipped
tree to contribute a board to boot2deb. [Adding a board](../contributing/adding-a-board.md)
describes the files to write, and they are the same for both.
