# Vendored binary files

This directory contains the apt signing keyrings that a build uses to verify package
archives. They are in [`keyrings/`](keyrings/README.md). Each keyring has a text list of
the keys it is allowed to contain, so a reviewer can check it.

The Rockchip bootloader files, BL31 and the DDR init code, are not stored here. A build
downloads them:

- The SoC layer gives each file's name (`[rkbin]`) and the repository it comes from
  (`[rkbin.upstream]`).
- The recipe's lock records a commit of that repository and the sha256 of each file.
- The u-boot stage downloads those files into `cache/blobs/<commit>/`. It stops if a
  file's hash is different.

To build offline, pass `boot2deb build --blobs-dir <dir>` with your own copies of the
files. They are checked against the same hashes.

`THIRD-PARTY-NOTICES.md` in the repository root gives their source and license.
