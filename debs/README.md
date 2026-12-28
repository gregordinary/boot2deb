# Vendored Debian packages

This directory contains Debian packages that a build needs and that Debian does not
provide. A feature lists each one in an `[[extra_debs]]` entry, with its `path` and
sha256. `boot2deb update` checks the file against the hash and copies it into the cache,
and a build uses that copy.

The entry's `targets` field sets where the package is used:

| Target | Use |
|---|---|
| `image` | The package can be installed in the image. |
| `ffmpeg` | The package is installed where FFmpeg is compiled, so FFmpeg can link to it. |

## The AVS2 and AVS3 decoders

FFmpeg can decode AVS2 video with `libdavs2` and AVS3 video with `libuavs3d`. Debian
packages neither library, so the `avs-decode` feature uses these files. They are built for
arm64 and Debian forky.

| | `libdavs2-16`, `libdavs2-dev` | `libuavs3d1`, `libuavs3d-dev` |
|---|---|---|
| Decodes | AVS2 | AVS3 |
| Source | <https://github.com/pkuvcl/davs2> at `b41cf11` | <https://github.com/uavs3/uavs3d> at `0e20d2c` |
| Packaging | <https://github.com/deepin-community/davs2> at `843424c7` | Four packaging patches |
| License | GPL-2.0-or-later | BSD-3-Clause |
| arm64 assembly | None. It is built with `--disable-asm`, because davs2 has no arm64 assembly. | Yes |

An FFmpeg built with `--enable-version3` can use `libdavs2`, because its license allows a
later GPL version.

The packages are the output of the `avs-debian` src2deb recipe, which has the packaging
and the patches. `libdavs2` is under the GPL and is not Debian's build, so its source must
be available on request. The commits in the table are that source.

Only the runtime libraries are installed in an image. The `-dev` packages are used only to
compile FFmpeg.
