# The `jellyfin` feature

This feature installs the Jellyfin media server and its web client. It works on `arm64`
only, because of the [ICU package](#the-icu-package) it includes.

It installs no FFmpeg, and Jellyfin does not start without one. Combine it with two more
features: one that provides FFmpeg for the board's video hardware, and one that configures
Jellyfin to use it.

```toml
# recipes/turing-rk1/jellyfin-forky.toml
device   = "turing-rk1"
features = ["jellyfin", "media-accel-rockchip", "jellyfin-rockchip"]
```

| Feature | Provides |
|---|---|
| `jellyfin` | The server and the web client |
| `media-accel-rockchip` | FFmpeg with the RK3588's hardware video support |
| `jellyfin-rockchip` | The Jellyfin settings that select that FFmpeg |

boot2deb never adds a feature for you. A recipe without an FFmpeg feature is rejected,
because `jellyfin` requires the `ffmpeg` capability:

```sh
boot2deb resolve turing-rk1/forky+jellyfin
```

```
error: feature 'jellyfin' requires capability 'ffmpeg', which no selected feature provides — add one of 'media-accel-rockchip', 'media-accel-v4l2'
```

## Packages

The feature installs `jellyfin-server` and `jellyfin-web`. It does not install the
`jellyfin` metapackage, which also depends on Jellyfin's own FFmpeg package,
`jellyfin-ffmpeg8`. The image has an FFmpeg already, and Jellyfin's would bring in
library versions from another Debian release.

## The FFmpeg path

> [!CAUTION]
> Jellyfin checks its FFmpeg path at startup. If the path is wrong, the server exits with
> `Failed to find valid ffmpeg`. It does not fall back to another FFmpeg.

Jellyfin looks for the path in these places, and uses the first one that is set:

1. The `--ffmpeg` argument on its command line.
2. `<EncoderAppPath>` in `/etc/jellyfin/encoding.xml`.
3. `ffmpeg` on `$PATH`.

Debian's `/etc/default/jellyfin` sets the first one, to a path that belongs to
`jellyfin-ffmpeg8`. It does not exist on this image. The feature clears the argument, so
Jellyfin uses `encoding.xml`:

| File | Purpose |
| --- | --- |
| `etc/systemd/system/jellyfin.service.d/no-bundled-ffmpeg.conf` | Adds a second `EnvironmentFile=` to the service |
| `etc/default/jellyfin-encoder` | Sets `JELLYFIN_FFMPEG_OPT=""` |

Keep these details if you change those files:

- Use `EnvironmentFile=`, not `Environment=`. systemd applies environment files last, so
  an `Environment=` line would lose to `/etc/default/jellyfin`.
- Do not edit `/etc/default/jellyfin` or the package's `jellyfin.service.conf`. They are
  dpkg conffiles, and a changed one causes a prompt at every `jellyfin-server` upgrade.
- The drop-in's name must sort after `jellyfin.service.conf`.

The path in `encoding.xml` comes from the settings feature. `jellyfin-rockchip` sets
`/opt/ffmpeg-rk/bin/ffmpeg`.

To change it on a running system, stop the service and edit `<EncoderAppPath>` in
`/etc/jellyfin/encoding.xml`. The dashboard shows the path but cannot change it.

## The package repository

Debian does not package Jellyfin, so the feature adds Jellyfin's own apt repository
(`[[apt_sources]]`). The build verifies it with the keyring
[`blobs/keyrings/jellyfin.gpg`](../../blobs/keyrings/README.md).

The repository stays configured on the device, so `apt upgrade` installs new Jellyfin
releases.

The feature uses the repository's `trixie` suite on every image, because Jellyfin
publishes none for `forky`. It uses the `main` component only. `unstable` has Jellyfin's
pre-release versions.

## The ICU package

`jellyfin-server` depends on `libicu76`, which trixie has. Forky has only `libicu78`. The
feature therefore includes trixie's `libicu76` as an `[[extra_debs]]` entry, pinned by
sha256. apt then installs it as a normal dependency, and the two versions can be installed
together.

Without it, the failure affects the whole system. `jellyfin-server` would be installed
with a missing dependency and would exit at startup. Every later `apt install` on the
device would also fail.

The `libicu76` file is for `arm64`, which is why the feature is too. To support another
architecture, make a second feature with that architecture's package.

When Jellyfin publishes a `forky` suite, change the suite and the ICU package together.
