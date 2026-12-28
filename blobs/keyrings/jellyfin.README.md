# Jellyfin repository keyring

`jellyfin.gpg` verifies the signatures of Jellyfin's apt repository,
`https://repo.jellyfin.org/debian`. The `jellyfin` feature installs Jellyfin from there.

| | |
|---|---|
| Downloaded from | `https://repo.jellyfin.org/jellyfin_team.gpg.key`, on 2026-07-08 |
| sha256 of the download | `a0cde241ae297fa6f0265c0bf15ce9eb9ee97c008904a59ab367a67d59532839` |
| Conversion | `gpg --dearmor` |
| sha256 of the keyring | `0bf79bc82f784381bdac9a3cf3731862db074967e77587a3bc0055576381c486` |
| Key | `Jellyfin Team <team@jellyfin.org>`, RSA-3072 |
| Fingerprint | `4918 AABC 486C A052 358D 778D 4902 3CD0 1DE2 1A7B` |

`jellyfin.fingerprints` lists the key the file is allowed to contain, and every build that
uses it checks it. When Jellyfin changes its key, follow
[Replacing a keyring](README.md#replacing-a-keyring).
