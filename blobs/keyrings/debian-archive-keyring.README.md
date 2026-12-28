# Debian archive keyring

`debian-archive-keyring.gpg` verifies the signatures of the Debian archive. Debian images
and their build roots use it, and so do the build roots of Raspbian recipes.

| | |
|---|---|
| Package | `debian-archive-keyring_2025.1_all.deb` |
| sha256 of the package | `9ea7778e443144ca490668737a8ab22dd3e748bb99e805e22ec055abeb3c7fac`, as in the signed `forky` `Packages` index |
| Downloaded from | `http://deb.debian.org/debian/pool/main/d/debian-archive-keyring/` |
| File in the package | `usr/share/keyrings/debian-archive-keyring.gpg` (extracted with `dpkg-deb -x`) |
| sha256 of the keyring | `506b815cbb32d9b6066b4a2aa524071e071761e7e7f68c3ac74f3061ba852017` |
| Keys | The bullseye, bookworm and trixie primary keys |

It verifies the `InRelease` file of `forky`, which the bookworm and trixie automatic
signing keys sign.

`debian-archive-keyring.fingerprints` lists the keys the file is allowed to contain, and
every build checks it. When Debian changes its keys, follow
[Replacing a keyring](README.md#replacing-a-keyring).
