# Raspbian archive keyring

`raspbian-archive-keyring.gpg` verifies the signatures of the Raspbian archive. Raspbian
images use it. Their build roots come from Debian's archive (`host_distro` in the distro
layer) and use the Debian keyring.

| | |
|---|---|
| Package | `raspbian-archive-keyring_20120528.4_all.deb` |
| sha256 of the package | `eb2bc175ecfad128ece8222b42eefabd0a2846afd14f3af04364f4a047cbc88f`, as in the signed `forky` `Packages` index |
| Downloaded from | `http://archive.raspbian.org/raspbian/pool/main/r/raspbian-archive-keyring/`, on 2026-12-07 |
| File in the package | `usr/share/keyrings/raspbian-archive-keyring.gpg` (extracted with `dpkg-deb -x`) |
| sha256 of the keyring | `28830bdb4ccfc475ea764d731cfa31e06fe01cdc2448d4cf401f45a5709425c4` |

It verifies the `InRelease` files of `forky` and `trixie`. The RSA-2048 archive key
`A0DA38D0D76E8B5D638872819165938D90FDDD2E` signs each of them with SHA-256. It also signs
its own user ID and subkeys with SHA-256.

`raspbian-archive-keyring.fingerprints` lists the keys the file is allowed to contain, and
every build checks it. When Raspbian changes its key, follow
[Replacing a keyring](README.md#replacing-a-keyring).
