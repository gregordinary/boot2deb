# vboot test files

The tests of `image::vboot` use these files. The two signed partitions are the output of
the real `futility` tool, so the tests compare boot2deb's signer with it byte for byte.

| File | Contents |
| --- | --- |
| `kernel_data_key.vbprivk` | The vboot developer kernel data key (algorithm 4, RSA-2048 with SHA-256), from `/usr/share/vboot/devkeys`. boot2deb signs the kernel of every depthcharge image with it. |
| `kernel_subkey.vbprivk` | The vboot developer kernel subkey (algorithm 7, RSA-4096 with SHA-256), from the same directory. It is a valid key that signed neither partition. |
| `signed.kpart` | A 6000-byte stand-in kernel, packed for `arm` with the data key. It has the default 64 KiB header padding, which `depthchargectl` also uses. |
| `resigned.kpart` | `signed.kpart`, repacked with a different command line. |

The command lines are:

```
signed.kpart    kern_guid=%U console=tty1 rootwait ro loglevel=4 root=PARTUUID=0a6f3e5c-2b1d-4c8e-9f70-1a2b3c4d5e6f
resigned.kpart  kern_guid=%U console=tty1 rootwait ro loglevel=4 root=PARTUUID=7d2c9b4e-5f61-4a83-b0c2-d3e4f5a6b7c8
```

## Making the partitions

1. Write the stand-in kernel to `vmlinuz.bin`. Its bytes are `(i * 7 + 3) mod 256` for `i`
   in `0..6000`.
2. Write 512 zero bytes to `bootloader.bin`.
3. Write each command line to a file, with no newline at the end.
4. Set `$K` to the directory with the developer keys, then run:

   ```sh
   futility vbutil_kernel --pack signed.kpart --keyblock $K/kernel.keyblock \
       --signprivate $K/kernel_data_key.vbprivk --version 1 --vmlinuz vmlinuz.bin \
       --config cmdline.txt --bootloader bootloader.bin --arch arm
   futility vbutil_kernel --repack resigned.kpart --oldblob signed.kpart \
       --config cmdline-resigned.txt --signprivate $K/kernel_data_key.vbprivk \
       --keyblock $K/kernel.keyblock
   ```

## License

The keys are test material from vboot_reference, copyright The Chromium OS Authors, under
the BSD-3-Clause license. Debian ships them in `vboot-kernel-utils`.
