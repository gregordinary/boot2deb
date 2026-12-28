# The account, sudo, and SSH keys

Every image contains one login account: `debian`, or `ubuntu` on an Ubuntu image. This page
writes `debian` for either. The settings below decide who can use it,
what it costs them to become root, and what hardware they can reach. All of them are
config, resolved before the build.

## The settings

| field | layer | default | what it sets |
|---|---|---|---|
| `sudo` | `base.toml` | `password` | `/etc/sudoers.d/debian` — whether `sudo` prompts |
| `first_boot_password` | `base.toml` | `generated` | where the first-boot password comes from: `generated` or `supplied` |
| `first_boot_password_length` | `base.toml` | `12` | length of the generated per-image password |
| `first_boot_password_hash` | your overlay's `base.toml` | none | the crypt hash of a supplied password |
| `first_boot_password_expire` | `base.toml` | `true` | whether the first login must replace the password |
| `ssh_authorized_keys` | `base.toml` | none | `~debian/.ssh/authorized_keys` |
| `groups` | `base.toml` + the hardware layers | `video`, `render` | the account's supplementary groups |

Each is overridable in a recipe. `resolve` and `doctor` additionally take `--sudo` and
`--password-length`, so you can see what a choice resolves to before writing it down:

```sh
boot2deb resolve turing-rk1/forky --sudo password --password-length 16
```

`build` takes none of them. An image's access rules come from the config its lock was
resolved against, so changing them means changing `base.toml` or the recipe. `resolve`
prints the recipe to write, with the keys already filled in.

`ssh_authorized_keys`, `groups`, and the three other first-boot password keys have no
flag at all, deliberately — see below.

## Groups

`groups` is what the account can reach in hardware. The SoC layers' udev rules set
`GROUP=` on the V4L2 codecs, the DRM render nodes, the DMA-BUF heaps and the sound
cards. A group absent from this list is a device the operator opens as root or not at
all. `resolve` prints the resolved set:

```
groups       : video, render, audio
```

It is the one part of the account axis the **hardware layers contribute to**. A group is
a capability the silicon has, rather than a policy about its operator. The
resolved set is the union of `base.toml`, the SoC, the boot method and the device, in
that order and de-duplicated. So `audio` sits on `socs/rk3576.toml` and
`socs/rk3288.toml`, next to the `alsa-utils` that is the reason it is wanted. Every
board on those SoCs inherits it without restating it.

Why the group and not logind's `uaccess` ACL? That ACL reaches only a *seated* session,
so it covers someone at the board's own keyboard and not one reached over SSH. On a
headless board the group is the whole story. Without it `aplay -l` reports no
soundcards to `debian`, and works only under `sudo`.

A recipe **replaces** the resolved set rather than adding to it, so name the whole list:

```toml
groups = ["video", "render", "audio"]   # omit -> the layers' union
```

Replacing is what lets a recipe withhold access the layers would grant. `groups = []`
leaves the account in its login group and nothing else. Every name must already exist
on the target. One no installed package creates fails the build rather than being
created, since that is always a typo.

## The password

Unless you [supply your own](#supplying-your-own-password), each built image gets its own
randomly generated password for `debian`. The build writes it to one file beside the
image, `<stem>.credentials.toml`, created readable by you only (or [by a group as
well](#handing-the-password-to-a-group)), and names that file on its last lines. The password itself is printed nowhere else. It is not in the build's output
or its `--json` stream. Nor is it in the provenance manifest, the bills of materials, or
the artifact inventory, which are records made to be kept and shared. It is **expired**,
so the first login has to replace it ([unless you turn that off](#turning-expiry-off)).

Under `--json` the same line is a `credential` event. Its `path` field names the
credentials file, so a pipeline that hands the file on reads the path from the stream.

```
first-boot pw : .../artifacts/turing-rk1-forky.credentials.toml (user debian, readable by you only; ...)
```

```toml
image = "turing-rk1-forky.img"
user = "debian"
password = "7kQmR3xLpAvB"
note = "expired at first login (passwd -e); unique per assembled image"
```

A pressed image that is re-assembled gets a password of its own, in
`<output stem>.credentials.toml` beside the pressed file. Keep the credentials file with
you, not with the image. A copy of the image never needs it, and whoever holds it holds
the board's first login.

Three facts about the base image decide how much that password is guarding.
`openssh-server` is installed and enabled, and a DHCP client brings the board onto the
network before anyone has logged in. The account reaches root through `sudo`, whose
prompt asks for that same password. That password is therefore root, on whatever
network the board is plugged into, from the moment it powers on.

**Expiry does not change that.** A login against an expired account is permitted and is
then required to *set* the new password. That protects against a credential nobody ever
rotates. It does nothing against someone reaching the board before its owner does, since
whoever logs in first chooses the new password and keeps the account. Length is what
covers that window, which is why it is a validated range rather than a preference.

### Choosing a length

The alphabet is 56 symbols: mixed case and digits, with `0`/`O`/`o` and `1`/`l`/`I`
removed so the value transcribes cleanly at a console. Each character is therefore about
5.8 bits. The accepted range is **8 to 64**, and the default is 12.

There are two different attacks, and they have very different reach:

- **Guessing at the login.** Bounded by what an `sshd` on one of these boards will
  service — tens of attempts per second, not thousands. Even 8 characters (~46 bits) is
  far out of reach here. This is why 8 is the minimum rather than a recommendation.
- **Attacking the hash offline.** `/etc/shadow` travels *inside the image file*. Anyone
  holding a copy of the image can attack the hash with no rate limit and no board
  involved. Against that, 8 characters is merely expensive, and 12 (~70 bits) is out of
  reach.

The length that matters is the one for an image you might copy, publish, or hand to
someone else. That case is what 12 is chosen for. Shortening to 8 suits an image one
operator flashes and boots directly, where the hash never leaves the build host.

**Before shortening it:** the friction here is typing a password at a console, and an
authorized key removes that friction entirely without giving anything up. Reach for a key
first.

### Supplying your own password

Set `first_boot_password = "supplied"` and give the password's crypt hash in
`first_boot_password_hash`. The build puts that hash into the image's `/etc/shadow` as
given. It never sees the password, and it writes no credentials file.

Two cases call for it:

- **Another account builds your images**, such as a service account or CI. Only that account
  can read the generated password's file, so handing it to whoever flashes the board
  means moving a secret out of the build. A supplied password leaves nothing to hand
  over.
- **You want to choose the password**, rather than read a new one from a file after each
  build.

Make the hash with `mkpasswd -m yescrypt` (package `whois`, which prompts for the
password) or `openssl passwd -6`. boot2deb accepts yescrypt (`$y$`) and sha512crypt
(`$6$`), which every suite it builds reads. Any other value is refused without being
repeated, because a refused value is sometimes a password pasted into the wrong key.

Put the two keys in a `base.toml` in a private overlay of your own, so every image you
build has the password:

```toml
# ~/b2d-private/base.toml
first_boot_password = "supplied"
first_boot_password_hash = "$y$j9T$...the whole line mkpasswd printed..."
```

```sh
boot2deb --overlay ~/b2d-private build turing-rk1/forky
```

Keep that overlay out of any public repository. The hash of a password a person chose is
the one thing in such an image worth attacking offline. A published config tree hands it
out without the image. boot2deb cannot see how strong the password behind a hash is,
so the length rules above do not apply: the strength is yours to choose. Setting
`first_boot_password_length` or `--password-length` for a supplied password is an error,
since nothing is generated.

A recipe can set `first_boot_password = "generated"` to return to a generated password
under an overlay that supplies one. A hash the config names for a generated point is
ignored.

`resolve`, the build's last lines and the provenance manifest name a supplied hash by a
short fingerprint, never by the hash. The fingerprint is `sha256:` and the first 16 hex
digits of the hash's sha256. It tells you which hash an image has after you change it:

```
access       : sudo password, supplied first-boot password (yescrypt, sha256:b1efe1c9419b28f5), expires at first login, no ssh keys
```

`press` splices the same hash into an image it re-assembles. `try` needs the password
itself to log in. It reads it from the first line of a file you name, so the password
never appears on a command line:

```sh
boot2deb --overlay ~/b2d-private try turing-rk1/forky --password-file ~/b2d-private/pw
```

`try` and `press` check the password the build recorded for its image against the one the
recipe resolves to now. An image built before you changed the hash or the expiry is
refused with the instruction to rebuild. It does not fail later as a login that does not
work.

### Turning expiry off

`first_boot_password_expire = false` ships the password as it is. The first login does
not have to replace it, and password aging is off for the account. The setting applies to
a generated and a supplied password alike. It suits a supplied password you mean to keep,
on a board only you can reach. With a generated password it leaves the value in the
credentials file as the account's standing password.

`try` holds the image to the setting in both directions. An image that should force a
change at the first login and does not fails. So does one that forces a change it is
configured not to.

### Handing the password to a group

When a service account or a CI job builds the image and someone else flashes it, the
credentials file has to reach that person. `--credentials-group <group>` on `build` or
`press` makes the file readable by that group as well as by its owner, mode `0640`. Put
whoever flashes in the group, and they read the file directly. The service account
needs no root for this, since a file's owner can give it any group the owner is in.

```sh
boot2deb build turing-rk1/forky --credentials-group flashers
```

The group is a name or a numeric id, looked up through the host's name service. A group
from LDAP or `sssd` works as well as one in `/etc/group`. An unknown group, or one the
builder is not in, fails before any stage runs. The file is given the group and its mode
before the password is written into it. Any ACL the directory would pass on is removed,
so nobody outside the owner and the group can read it at any moment.

The flag is refused where no credentials file is written. That covers a supplied
password, a build with no image, and a `--stage` that skips the image stage. It also
covers a press whose outputs all stream the build's image. The last line of the build names the group, and
under `--json` the `credential` event has it as `group`:

```
first-boot pw : .../turing-rk1-forky.credentials.toml (user debian, readable by you and group flashers; ...)
```

## Authorizing an SSH key

List the public key — the `.pub` file's contents — in `ssh_authorized_keys`:

```toml
ssh_authorized_keys = [
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9... operator@workstation",
]
```

With a key in place you never type the generated password. `ssh debian@<board>` works on
the first boot. The password stays as the console fallback for the day the key is on a
laptop you do not have.

The entries are **key material, not paths**. A path would resolve differently on another
machine, and the point of writing a key down is that every build of that recipe contains
it. Public keys are not secret, so they belong in config alongside everything else that
describes the image.

Three places to put them, depending on scope:

- **A recipe** — this build point authorizes these keys.
- **A `base.toml` overlay** — your keys on every image you build, without editing the
  shipped tree. See [Overlays](reference/overlays.md).
- **The shipped `base.toml`** — only if the config root is your own fork.

A fourth is per *unit* rather than per image. `boot2deb press --ssh-key` writes the
key into the pressed file's seed partition, and the device appends it to
`authorized_keys` at first boot. That is how six boards from one image get six different
keys, or the same key without rebuilding. See [Producing images](press.md).

A recipe's list **replaces** the base list rather than adding to it. A recipe for an
image you intend to hand to someone else can therefore authorize nobody, with
`ssh_authorized_keys = []`.

### What is checked, and what is not

Each entry is validated at `resolve`. `sshd` reports a line it cannot parse only in its
own log, on a board that need not have a console. The failure to avoid is an image whose
key silently does not work.

An entry must be one line holding a key type, a base64 blob, and an optional comment. The
blob is decoded far enough to confirm its *own* embedded type name agrees with the
declared one. That catches the common paste accidents: a key wrapped by a mail client, a
truncated copy, or a blob under the wrong type name.

Two rejections are worth knowing about:

- **Private key material is refused by name.** A `-----BEGIN OPENSSH PRIVATE KEY-----`
  block here means `id_ed25519` was reached for instead of `id_ed25519.pub`. The
  consequence would be a private key baked into every copy of the image. Authorize the
  `.pub`.
- **Options prefixes** (`restrict`, `command="…"`, `from="…"`) are refused. `sshd`
  accepts them, but their syntax is quoted and comma-separated. A builder that half
  understood it would write a weaker restriction than the author wrote. Write a bare
  key, and add options on the running board if you need them.

`ssh-dss` is not an accepted type: OpenSSH removed DSA support, so such a line could
never authenticate anything.

The file is written with mode `0600` inside a `0700` `~/.ssh`, both owned by `debian`.
That is what `sshd`'s default `StrictModes` requires before it will read a key at all.

## Choosing a sudo policy

`sudo = "password"` prompts for the account's own password. `sudo = "nopasswd"` gives
`debian` root with no prompt.

`password` is the default, and root then costs one more proof than a login. An open
session left at the console is not root on its own. Neither is a login with an
authorized key, or a process running as `debian`.

`nopasswd` suits a single-operator board that runs nothing reachable from beyond a
trusted network. It also suits an unattended first-boot setup script, which has to
reach root without a password embedded in it. The tradeoff is narrow but real. Under `nopasswd`,
anything that can log in is root, so the password and the keys above are the *whole*
boundary.

It is also one line to change on a running board, so this is a default rather than a
commitment:

```sh
sudo sh -c 'echo "debian ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/debian'
```

Note that `passwd root` does **not** change it. The rule belongs to `debian`, not to
root. Root ships locked, and Debian's convention is to leave it that way and reach root
through `sudo`.

## What the provenance records

The `.provenance.toml` beside each image contains the access picture in
`[credentials]`. That is the account, the first-boot password's source and expiry, the
sudo policy, and every authorized key. It names where a generated password
is, and a supplied hash by its fingerprint. It contains neither the password nor the hash,
so the manifest can be shared with the image:

```toml
[credentials]
user = "debian"
note = "the generated password is in the image's private credentials file, not here; expired at first login (passwd -e); unique per assembled image"
password_source = "generated"
expires = true
sudo = "password"
authorized_keys = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9... operator@workstation"]
```

A supplied password records `password_source = "supplied"` and a `hash_fingerprint`.

The image's own `/etc/boot2deb/image.toml` deliberately contains none of this. It is readable by anyone
holding the disk. An image that inventoried its own access rules would hand a reader the
list of what to go after.

A generated password is fresh per build, so it is the one thing that puts a built image's
`/etc/shadow` outside the byte-reproducibility claim. A supplied hash is the same in every
image, and `reproduce` then compares `/etc/shadow` like any other file. The keys and the
sudo policy are ordinary resolved config, so they are part of what a rebuild reproduces. They
are part of the rootfs cache key too. Adding a key or tightening `sudo` therefore
rebuilds the rootfs, rather than reusing the tree that had the old rules.
