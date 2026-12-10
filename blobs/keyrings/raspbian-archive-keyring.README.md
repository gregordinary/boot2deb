# Vendored Raspbian archive keyring

`raspbian-archive-keyring.gpg` verifies the `Release`/`InRelease` signatures of the
Raspbian suites the `raspbian` distro layer serves: the image rootfs of a Raspbian
recipe bootstraps against it. The build's host-architecture roots come from Debian's
archive (the layer's `host_distro`) and verify against the Debian keyring.

- Provenance: extracted from `raspbian-archive-keyring_20120528.4_all.deb`, fetched on
  2026-12-07 from
  `http://archive.raspbian.org/raspbian/pool/main/r/raspbian-archive-keyring/`
  (`dpkg-deb -x`, path `usr/share/keyrings/raspbian-archive-keyring.gpg`). The package's
  sha256 is `eb2bc175ecfad128ece8222b42eefabd0a2846afd14f3af04364f4a047cbc88f`, as the
  signed `forky` `Packages` index records it.
- sha256: `28830bdb4ccfc475ea764d731cfa31e06fe01cdc2448d4cf401f45a5709425c4`
- Verifies the `forky` and `trixie` `InRelease` files, each signed with SHA-256 by the
  RSA-2048 archive key `A0DA38D0D76E8B5D638872819165938D90FDDD2E`, which also signs its
  own user ID and subkey bindings with SHA-256.

The keys it is allowed to contain are vetted in `raspbian-archive-keyring.fingerprints`
and enforced on every build; see `README.md` in this directory.

Refreshing: when Raspbian rotates its archive key, re-fetch the current
`raspbian-archive-keyring`, replace this file, and re-vet the new key's fingerprint into
the manifest. That is a deliberate re-validation event, like a kernel bump.
