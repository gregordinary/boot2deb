# Locale, timezone, and keyboard

You can set the language, timezone and keyboard layout in config before you build, or change
them later on the running board. Changing them on the board needs no network, because every
image already contains the packages and language data. You can give someone an image, and they
can set it up for their own language without rebuilding it.

## Changing them on a running board

These are the ordinary Debian commands, and they work the same on every image.

**Language.** Pick the locales you want, then choose the default from the ones you picked:

```sh
sudo dpkg-reconfigure locales
```

If you already know the name of the locale, this is quicker:

```sh
sudo localectl set-locale LANG=de_DE.UTF-8
```

Log out and back in to see the change.

**Timezone.** Use either of these. The second one gives you a menu:

```sh
sudo timedatectl set-timezone America/New_York
sudo dpkg-reconfigure tzdata
```

**Keyboard layout on the console.** `setupcon` applies the new layout without a reboot:

```sh
sudo dpkg-reconfigure keyboard-configuration
sudo setupcon
```

The timezone only changes how the time is shown. If the time itself is wrong, see
[The clock and time sync](clock.md).

## Setting them for an image

| Field | Where it's set | Default | What it controls |
|---|---|---|---|
| `locale` | `base.toml` | `C.UTF-8` | The default language |
| `locales_generate` | `base.toml` | 17 widely spoken languages | Which other languages the image contains |
| `timezone` | `base.toml` | `UTC` | The timezone |
| `keymap` | `devices/<board>.toml` | none | The keyboard layout |

A recipe can override any of them. To check a choice before you write it down, use `resolve`
or `doctor` with `--locale`, `--locale-gen` (which you can repeat), `--timezone` or
`--keymap`:

```sh
boot2deb resolve asus-c201/forky \
    --locale de_DE.UTF-8 --timezone Europe/Berlin --keymap de
```

The output shows what the image would get:

```
locale       : de_DE.UTF-8 (generated: de_DE.UTF-8, en_US.UTF-8, en_GB.UTF-8, fr_FR.UTF-8, ...)
timezone     : Europe/Berlin
keymap       : de [pc105]
```

`build` doesn't take these flags. It uses the config that the recipe's lock was resolved
against, so to change an image you change `base.toml` or a recipe. `resolve` prints the recipe
to write:

```
note: --locale, --timezone, --keymap are resolve-only — `build` reads those axes from
the config its lock was resolved against, not from a flag. To build this point, write it
down: recipes/asus-c201/<leaf>.toml with
    device   = "asus-c201"
    locale   = "de_DE.UTF-8"
    timezone = "Europe/Berlin"
    keymap   = "de"
then `boot2deb update asus-c201/<leaf>` to pin it.
```

## Languages

The default is `C.UTF-8`, which supports every character but belongs to no country. Every image
also contains these, all with `.UTF-8`:

`en_US` `en_GB` `de_DE` `fr_FR` `es_ES` `it_IT` `nl_NL` `pt_BR` `pl_PL` `uk_UA` `ru_RU`
`vi_VN` `ja_JP` `ko_KR` `zh_CN` `zh_HK` `zh_TW`

A desktop's language menu only offers the languages that have been generated. If yours is
missing from it, add it.

### Adding a language

**On a running board**, tick the language in this menu. Keep the default as it is if you only
want the language to be available:

```sh
sudo dpkg-reconfigure locales
```

**In an image**, add it to `locales_generate`, in `base.toml` for every image or in a recipe
for just that one. A recipe's list replaces the one in `base.toml`.

Write the full name with its encoding, such as `sv_SE.UTF-8` and not `sv_SE`. To find the name
on any Debian system, search by the two-letter language code:

```sh
grep '^sv_.*UTF-8' /usr/share/i18n/SUPPORTED    # sv_FI.UTF-8, sv_SE.UTF-8
```

Then check the result before you build:

```sh
boot2deb resolve h96-max-m9/forky | grep locale
```

You don't need to list the default `locale`, because it's always generated.

### How much space languages take

Each language adds about 1 MiB. On an arm64 forky image, the 17 languages take 19.2 MiB and
the packages behind this page take another 44 MiB. Debian's `locales-all` package, which has
every language, takes 231 MiB, so the image doesn't include it.

### The "Setting locale failed" warning

You might see this after you connect over SSH:

```
perl: warning: Setting locale failed.
perl: warning: Please check that your locale settings:
	LANGUAGE = (unset),
	LC_ALL = (unset),
	LANG = "sv_SE.UTF-8"
    are supported and installed on your system.
```

It's harmless. Your computer sends its own language setting when it connects, and the board
doesn't have that language. To fix it, [add the language](#adding-a-language) to the board. Or
skip it for one connection:

```sh
LANG=C.UTF-8 ssh board
```

You can also stop this by removing `AcceptEnv LANG LC_*` from the board's `sshd_config`, but
then nobody's language setting gets through.

## Keyboard layouts

The keyboard layout is set for each device, not in `base.toml`, because it depends on the
hardware. The ASUS C201 and C100P are laptops with a US keyboard, so they set `keymap = "us"`.
The Chromebit CS10 sets it too. It has no keyboard of its own, but you use it with a screen
and a USB keyboard.

The other boards don't set one. Their images use Debian's default, which is a US layout on a
105-key keyboard (`us`, `pc105`). You can still set `keymap` in a recipe for any of them.

## Files behind these settings

| Setting | File |
|---|---|
| Default language | `/etc/locale.conf` |
| Languages to generate | `/etc/locale.gen` |
| Timezone | `/etc/localtime`, a symlink |
| Keyboard layout | `/etc/default/keyboard` |

- boot2deb writes these files before it installs the packages that use them. The packages read
  them, so the `dpkg-reconfigure` menus open with your image's settings already selected.
- `/etc/default/locale` is a symlink to `/etc/locale.conf`. Don't replace it with a file,
  because the next boot puts the symlink back.
- `localectl set-locale` only generates a language if the `locales` package is installed, so
  keep that package.
