# Apt signing keyrings

Each `.gpg` file here is a keyring that verifies the signatures of one apt repository:

| Keyring | Repository | Used by |
|---|---|---|
| `debian-archive-keyring.gpg` | Debian | Recipes for the `debian` distro layer, and the build roots of Raspbian recipes |
| `ubuntu-archive-keyring.gpg` | Ubuntu | Recipes for the `ubuntu` distro layer |
| `raspbian-archive-keyring.gpg` | Raspbian | The images of the `raspbian` distro layer |
| `jellyfin.gpg` | Jellyfin | The `jellyfin` feature |

A build host has the keys of its own distribution only, and those are often not the ones a
build needs. With the keyrings in this repository, a build gives the same result on any
host.

## How a build finds a keyring

A distro layer gives the file name of its archive keyring (`keyring`). A feature that adds
an apt repository gives the file name of that repository's keyring (`signed_by`). boot2deb
then looks only in this directory:

- The value must be a file name, with letters, digits, `.`, `_` and `-`. It cannot be a
  path.
- A link that points outside a keyring directory is rejected.
- `resolve`, `update` and `build` check that the file exists. A repository with no valid
  signature is never used.

An overlay can add the keyring of its own repository, in its own `blobs/keyrings/`. It
cannot replace the archive keyring of a distro layer. A build stops with an error if an
overlay has a copy of one, unless you pass `--unsafe-overlay-keyring`.

## Fingerprint files

A keyring is a binary file, so a reviewer cannot see from a diff which keys changed. Each
`<name>.gpg` therefore has a `<name>.fingerprints` file beside it, which lists the keys it
is allowed to contain. Each line is a fingerprint and then the key's user ID. A
fingerprint has 40 hex digits for a version 4 key, or 64 for a version 6 key.

The build and `boot2deb doctor` stop with an error unless the keyring has exactly the
listed keys. Anyone can compare the list with the fingerprints that the repository's owner
publishes.

The list has primary keys only. A subkey must be signed by its primary key, and the
signature check verifies that.

Each key in the list must be one that the signature check can use: RSA with at least 2048
bits, or Ed25519. A certificate with only DSA, ECDSA, Ed448 or smaller RSA keys is
rejected.

`boot2deb doctor <recipe>` lists every keyring a build uses, with its keys. `cargo test`
also checks the keyrings here.

## Adding a keyring

1. Download the repository's signing key from the location its owner documents. Prefer an
   HTTPS address.
2. If the key is ASCII-armored, convert it: `gpg --dearmor < key.asc > <name>.gpg`.
3. Record the address, the date and the file's sha256 in `<name>.README.md`. Use the notes
   here as a model.
4. List the keys, and compare them with the fingerprints the owner publishes:

   ```sh
   gpg --show-keys --with-colons --with-fingerprint <name>.gpg
   ```

5. Write them to `<name>.fingerprints`.

## Replacing a keyring

When a repository changes its keys, repeat those steps for the new keyring. Update the
fingerprint file and the note at the same time. A build fails if you change only the
keyring.
