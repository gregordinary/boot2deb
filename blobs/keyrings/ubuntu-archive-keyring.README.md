# Ubuntu archive keyring

`ubuntu-archive-keyring.gpg` verifies the signatures of the Ubuntu archive. Ubuntu images
and their build roots use it.

| | |
|---|---|
| Package | `ubuntu-keyring_2023.11.28.1build1_all.deb` |
| sha256 of the package | `c377ccf26964f4c206c05c0bc7adb708e031beb919bb9a0ff63af983d064cd66`, as in the signed `resolute` `Packages` index |
| Downloaded from | `http://archive.ubuntu.com/ubuntu/pool/main/u/ubuntu-keyring/`, on 2026-11-02 |
| File in the package | `usr/share/keyrings/ubuntu-archive-keyring.gpg` (extracted with `dpkg-deb -x`) |
| sha256 of the keyring | `80a36b0a6de2f69f49d2df75ef473ccde121e9e190b9ea01d20a4f63778d5c31` |

It verifies the `InRelease` files of `resolute`, `resolute-updates`,
`resolute-backports` and `resolute-security`. The 2018 archive key signs each of them,
`F6ECB3762474EDA9D21B7022871920D1991BC93C`. `resolute-security` verifies from both
`security.ubuntu.com` and `snapshot.ubuntu.com`.

`ubuntu-archive-keyring.fingerprints` lists the keys the file is allowed to contain, and
every build checks it. When Ubuntu changes its keys, follow
[Replacing a keyring](README.md#replacing-a-keyring).
