# The account, sudo, and SSH keys

Every image has one login account. It's called `debian`, or `ubuntu` on an Ubuntu image, and
this page writes `debian` for both. The account can use `sudo`, and root itself is locked.

Before you build, you can choose how people log in, what `sudo` asks for, and which hardware
the account can use. The defaults are safe for an image that goes to someone else.

## The settings

| Field | Where it's set | Default | What it controls |
|---|---|---|---|
| `sudo` | `base.toml` | `password` | Whether `sudo` asks for a password |
| `first_boot_password` | `base.toml` | `generated` | Whether boot2deb makes the first password (`generated`) or you do (`supplied`) |
| `first_boot_password_length` | `base.toml` | `12` | The length of a generated password |
| `first_boot_password_hash` | your overlay's `base.toml` | none | The hash of a supplied password |
| `first_boot_password_expire` | `base.toml` | `true` | Whether the first login has to change the password, on an image without an SSH key |
| `ssh_authorized_keys` | `base.toml` | none | The SSH keys that can log in |
| `groups` | `base.toml` and the hardware layers | `video`, `render`, `adm` | The groups the account belongs to |

A recipe can override any of them. To see what a choice resolves to before you write it
down, pass `--sudo` or `--password-length` to `resolve` or `doctor`:

```sh
boot2deb resolve turing-rk1/forky --sudo password --password-length 16
```

`resolve` then prints the recipe lines to write. `build` doesn't take these flags, because an
image's access rules come only from the config that its lock was resolved against. The other
settings have no flag.

## The password

Unless you [supply your own](#supplying-your-own-password), every build generates a random
password for `debian`. It's saved in a file beside the image, `<stem>.credentials.toml`, and
nobody else on the machine can read it. The end of the build shows where the file is:

```
first-boot pw : .../artifacts/turing-rk1-forky.credentials.toml (user debian, readable by you only; ...)
```

The file contains the password:

```toml
image = "turing-rk1-forky.img"
user = "debian"
password = "7kQmR3xLpAvB"
note = "expired at first login (passwd -e); unique per assembled image"
```

The first login has to change it. There are two exceptions: an image built with
[an SSH key](#authorizing-an-ssh-key), and one where you [turned that off](#turning-expiry-off).

Keep the credentials file to yourself. If you share the image, only send the file to someone
who should be able to log in. The password isn't written anywhere else. The build's output, the
provenance manifest and the bills of materials don't contain it, so they're safe to share.

A pressed image sometimes gets a password of its own, in a credentials file beside the
pressed file. [Producing images](press.md#passwords-on-pressed-images) says when.

If a script runs the build with `--json`, it can read the file's location from the `path`
field of the `credential` event.

### What the password protects

A new board joins the network and starts its SSH server before anyone logs in. The same
password opens SSH and works for `sudo`. Anyone who can reach the board and knows the
password has root on it.

Expiry doesn't change that. It makes sure the password gets replaced, but whoever logs in
first is the one who replaces it. The length of the password is what keeps a stranger out
until you get there.

### Choosing a length

A generated password can be 8 to 64 characters long, and the default is 12. It uses mixed
case and digits, without the characters that are easy to confuse, such as `0` and `O`. Each
character adds about 5.8 bits.

There are two ways to attack it:

- **Guessing at the login.** The board can only check tens of guesses a second. Even 8
  characters (about 46 bits) are far too many to guess that way.
- **Attacking the hash.** The image file contains the password's hash. Anyone with a copy of
  the image can test guesses against it as fast as their hardware allows. Cracking 8
  characters is expensive but possible. Cracking 12 (about 70 bits) is out of reach.

Keep 12 or more for an image that you'll copy, publish or give away. If you flash the image
yourself and don't share it, 8 is enough.

If you want a shorter password because typing it is a nuisance, add
[an SSH key](#authorizing-an-ssh-key) to the config instead. You then log in without it, and
only `sudo` and the console ask for it.

### Supplying your own password

You can also choose the password yourself. You give boot2deb its hash, never the password, and
the build writes no credentials file. This helps if:

- **Another account builds your images**, such as a CI job. Otherwise you'd have to get the
  generated password out of that account after every build.
- **You want the same password every time**, not a new one after each build.

1. Make the hash. `mkpasswd` is in the `whois` package, and it asks for the password:

   ```sh
   mkpasswd -m yescrypt
   ```

   `openssl passwd -6` works too. boot2deb accepts yescrypt (`$y$`) and sha512crypt (`$6$`)
   hashes.

2. Put it in the `base.toml` of a private [overlay](reference/overlays.md), so that every
   image you build uses it:

   ```toml
   # ~/b2d-private/base.toml
   first_boot_password = "supplied"
   first_boot_password_hash = "$y$j9T$...the whole line mkpasswd printed..."
   ```

3. Build with the overlay:

   ```sh
   boot2deb --overlay ~/b2d-private build turing-rk1/forky
   ```

> [!CAUTION]
> Keep the overlay out of any public repository. Anyone who has the hash can try to crack it,
> and a password that a person chose is easier to crack than a random one. boot2deb can't tell
> how strong yours is.

A few rules apply to a supplied password:

- Setting `first_boot_password_length` with it is an error, because nothing is generated.
- A value that isn't one of those two kinds of hash is refused. The error doesn't repeat it,
  in case you pasted the password by mistake.
- To go back to a generated password for one recipe, set `first_boot_password = "generated"`
  in it. boot2deb then ignores the overlay's hash.

`resolve` and the build show a short fingerprint of the hash, so you can tell which one an
image has:

```
access       : sudo password, supplied first-boot password (yescrypt, sha256:b1efe1c9419b28f5), expires at first login, no ssh keys
```

The fingerprint is the first 16 hex digits of the hash's SHA-256.

`boot2deb try` has to log in, so it needs the password itself. Put it on the first line of a
file, which keeps it off the command line:

```sh
boot2deb --overlay ~/b2d-private try turing-rk1/forky --password-file ~/b2d-private/pw
```

If you change the hash or the expiry, rebuild before you use `try` or `press`. Both refuse an
image that was built with the old setting.

### Turning expiry off

To keep the first password, set:

```toml
first_boot_password_expire = false
```

The first login then doesn't have to change it, and it never expires. Use this for a password
that you supplied and mean to keep, on a board that only you can reach. With a generated
password, the one in the credentials file stays valid until somebody changes it.

An image built with [an SSH key](#authorizing-an-ssh-key) has a password that doesn't expire,
whatever this setting says.

`boot2deb try` checks that the image does what its config says.

### Handing the password to a group

If one account builds the image and another person flashes it, that person needs the
credentials file. Put both accounts in a group, and name the group when you build or press:

```sh
boot2deb build turing-rk1/forky --credentials-group flashers
```

The file is then readable by you and by the group, and by nobody else. The end of the build
shows the group:

```
first-boot pw : .../turing-rk1-forky.credentials.toml (user debian, readable by you and group flashers; ...)
```

- The group can be a name or a numeric ID. Groups from LDAP or `sssd` work too.
- The account that builds has to be in the group, but it doesn't need root.
- If the group doesn't exist or the account isn't in it, the build stops before it starts any
  work.
- The flag is an error if the command doesn't write a credentials file. That includes a
  supplied password, a build that makes no image, and a press that copies the build's image
  unchanged.

With `--json`, the `credential` event has the group in its `group` field.

## Authorizing an SSH key

Add your public key, the contents of the `.pub` file, to `ssh_authorized_keys`:

```toml
ssh_authorized_keys = [
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9... operator@workstation",
]
```

`ssh debian@<board>` then works on the first boot, and so does a command such as
`ssh debian@<board> uptime`. The password still works at the console, in case the key is on a
laptop that you don't have with you. `sudo` asks for it too, unless you
[change that](#choosing-a-sudo-policy).

### Keys and password expiry

SSH asks for a new password if the account's password has expired, even when you log in with a
key. For that reason, the password doesn't expire on an image built with a key. The one in the
credentials file then stays valid until somebody changes it. To replace it, run `passwd` on the
board.

This only applies to a key in the config. The password still expires if you add the key later,
with `press --ssh-key` or in `seed.txt`. Boards pressed from one image can share its password,
and a published image's password can be public. On such a board:

- The first login asks for the current password and then for a new one, even with the key.
- `ssh debian@<board> <command>` fails until someone has changed the password.

Write out the key itself. A path to it could mean a different key on another machine,
or no key at all. Public keys aren't secret, so they're fine in config.

Choose where to put the key by which images need it:

| Where | Which images get the key |
| --- | --- |
| A recipe | Images built from that recipe |
| The `base.toml` of an [overlay](reference/overlays.md) | Every image you build with the overlay |
| The shipped `base.toml` | Every image, if you keep your own fork of the config |
| `boot2deb press --ssh-key` | One pressed image, with no rebuild. The [password still expires](#keys-and-password-expiry). See [Producing images](press.md#personalizing-each-unit) |

A recipe's list replaces the one in `base.toml`. To make an image that has none of your keys,
set `ssh_authorized_keys = []` in its recipe.

### Accepted keys

boot2deb checks each key when it resolves the recipe. Without that, a bad key would only show
up as a login that fails on a board with no screen.

An entry is one line: the key type, the key and an optional comment. These are refused:

- **A damaged key**, such as one that was cut short, wrapped over two lines, or labeled with
  the wrong type.
- **A private key.** It would end up in every copy of the image. Use the contents of
  `id_ed25519.pub`, not `id_ed25519`.
- **A key with options**, such as `restrict` or `from="..."`. boot2deb doesn't parse them, and
  getting one wrong could give more access than you meant. Add options on the running board.
- **An `ssh-dss` key.** OpenSSH doesn't support DSA.

## Choosing a sudo policy

| Setting | What `sudo` does |
| --- | --- |
| `sudo = "password"` | Asks for the account's own password. This is the default |
| `sudo = "nopasswd"` | Gives `debian` root without asking |

With `password`, getting into the account isn't enough to become root. That covers a session
left open at the console, a stolen SSH key, and a program that runs as `debian`.

`nopasswd` is convenient on a board that only you use, on a network you trust. It also lets an
unattended setup script use `sudo`. The cost is that anything that can log in is root.

You can also change it on a running board. This turns the prompt off:

```sh
echo 'debian ALL=(ALL) NOPASSWD: ALL' | sudo tee /etc/sudoers.d/debian
```

`passwd root` has no effect on any of this, because the rule is about `debian`. Debian's
convention is to leave root locked and use `sudo`.

## Groups

Groups give the account access to hardware and logs without `sudo`:

| Group | What it gives access to | Where it's set |
| --- | --- | --- |
| `video`, `render` | The GPU and the video hardware | `base.toml` |
| `adm` | The system's logs, through `journalctl` | `base.toml` |
| `audio` | The sound devices | The RK3576 and RK3288 SoC layers |

The account gets the groups from `base.toml` and from each hardware layer: the SoC, the boot
method and the device. `resolve` lists the result.

A recipe's list replaces all of them, so write out the whole list:

```toml
groups = ["video", "render", "adm", "audio"]   # leave it out to use the layers' groups
```

`groups = []` puts the account in no extra groups. Every group has to exist on the image. The
build fails on one that doesn't, because it's nearly always a typo.

A desktop login gets access to sound and graphics even without these groups, but an SSH login
doesn't. Without `audio`, `aplay -l` finds no sound cards over SSH unless you use `sudo`.

## What gets recorded

The `.provenance.toml` file beside each image records its access settings in `[credentials]`:

```toml
[credentials]
user = "debian"
note = "the generated password is in the image's private credentials file, not here; does not expire; unique per assembled image"
password_source = "generated"
expires = false
sudo = "password"
authorized_keys = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9... operator@workstation"]
```

A supplied password is recorded as `password_source = "supplied"`, with its fingerprint in
`hash_fingerprint`. The manifest never contains a password or a hash, so you can share it with
the image.

The image's own `/etc/boot2deb/image.toml` records none of this. Anyone who has the disk can
read that file, and it would show them how to get in.

Keys and the `sudo` policy are part of what `boot2deb reproduce` rebuilds and compares. A
generated password is new in every build, so `/etc/shadow` is left out of that comparison. With
a supplied hash it's the same every time, and it's compared like any other file.
