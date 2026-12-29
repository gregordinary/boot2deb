//! The boot volume: a FAT32 volume the image node builds whole from the rootfs tree's
//! subtree under the volume's mount point ([`BootVolume::mount_point`]). It is the EFI
//! system partition under the `efi` loader, and the GPU firmware's volume under the
//! `rpi-firmware` boot method.
//!
//! The rootfs node writes the volume's files into a plain directory, as they would be
//! on the board with the partition mounted there. That is GRUB and the DTB under
//! `/boot/efi`. Under `/boot/firmware` it is the GPU firmware and each kernel's files,
//! with `config.txt` and `cmdline.txt`. This module moves that subtree out of the tree
//! the ext4 is formatted from and into a volume of its own. The directory stays behind,
//! empty, as the mount point. The rootfs therefore contains one source of truth for the
//! partition, written by the steps an on-device `grub-install` and kernel hook repeat.
//!
//! The pure-Rust `ferrosys` formatter writes the volume in-process, as it writes the
//! seed partition. The volume is a function of the tree. Its serial comes off the
//! partition's PARTUUID ([`PartUuid::volume_id`](super::PartUuid::volume_id)), and every
//! timestamp is the tree's own, already clamped to the lock's `SOURCE_DATE_EPOCH`.
//!
//! The split also checks for what the firmware will look for. On an EFI system
//! partition that is the loader at the removable-media path, and the board DTB under
//! `\dtb\`. The DTB is there because u-boot's UEFI boot reads it from the partition it
//! started the loader from. On a firmware volume it is every GPU firmware file, `config.txt`,
//! `cmdline.txt`, and each file `config.txt` refers to. A tree missing one fails the
//! build here rather than a board at power-on.

use crate::error::EngineError;
use crate::event::Step;
use crate::image::geometry::VolumeRegion;
use crate::image::region::Region;
use crate::image::ImageFile;
use boot2deb_core::model::{BootVolume, ImageBuild};
use ferrosys::fat::{self, FatType, FatTypeRequest, FormatOptions, PlanRequest, VolumeLabel};
use ferrosys::{EntryKind, Metadata, SourceEntry, Timestamp};

/// The GPT entry name of the EFI system partition.
pub(crate) const ESP_PARTLABEL: &str = "esp";

/// FAT's earliest representable instant (1980-01-01T00:00:00Z).
const FAT_EPOCH_MIN: i64 = 315_532_800;

/// The directory under the ESP's root that contains the board DTB, where u-boot's UEFI
/// boot looks first (`/dtb/<fdtfile>`). The DTB's own path below it is the device's
/// `kernel_dtb`, which is what u-boot's `fdtfile` is for every board this builds.
pub(crate) const ESP_DTB_DIR: &str = "dtb";

/// The firmware volume's configuration file, which the GPU firmware reads first.
pub(crate) const CONFIG_TXT: &str = "config.txt";

/// The firmware volume's kernel command line, which the GPU firmware hands the kernel.
pub(crate) const CMDLINE_TXT: &str = "cmdline.txt";

/// The FAT volume label, so the partition reads as what it is in any tool that lists
/// volumes.
fn label(kind: BootVolume) -> &'static str {
    match kind {
        BootVolume::Esp => "EFI",
        BootVolume::Firmware => "BOOT",
    }
}

/// The image's boot volume and its size in bytes, or `None` when the image has none
/// ([`ImageBuild::boot_volume`]).
///
/// # Errors
///
/// [`EngineError::ImageGeometry`] when the resolved size does not parse, which
/// resolution has already ruled out.
pub(crate) fn volume(ib: ImageBuild) -> Result<Option<(BootVolume, u64)>, EngineError> {
    ib.boot_volume()
        .map(|(kind, size)| {
            boot2deb_core::size::parse_size(size)
                .map(|bytes| (kind, bytes))
                .map_err(|e| EngineError::ImageGeometry {
                    detail: format!("the {} size '{size}': {e}", kind.describe()),
                })
        })
        .transpose()
}

/// Check that `bytes` is a conformant FAT32 volume, without writing anything.
///
/// FAT32 rather than whatever suits the size: the UEFI specification requires it of a
/// system partition on fixed media, edk2's FAT driver and u-boot's both read it, and the
/// Raspberry Pi boot ROM and GPU firmware read it. A size below FAT32's cluster minimum
/// (about 33 MiB at one sector per cluster) is refused here, at resolution, rather than
/// formatted as FAT16.
///
/// # Errors
///
/// [`EngineError::ImageGeometry`] naming the size and what the planner refused.
pub(crate) fn check_size(kind: BootVolume, bytes: u64) -> Result<(), EngineError> {
    fat::plan_layout(&plan_request(bytes))
        .map(|_| ())
        .map_err(|e| EngineError::ImageGeometry {
            detail: format!(
                "a {} of {bytes} bytes cannot hold a FAT32 volume: {e}",
                kind.describe()
            ),
        })
}

/// The geometry request every boot volume is planned from: the size, and FAT32 exactly.
fn plan_request(bytes: u64) -> PlanRequest {
    PlanRequest::new(bytes).fat_type(FatTypeRequest::Exactly(FatType::Fat32))
}

/// Move the boot volume's subtree out of `entries` and return it re-rooted at `/`.
///
/// Every entry strictly below the volume's mount point moves. The mount point itself
/// stays in `entries`, emptied, because the board mounts the partition there. Each moved
/// entry's times are brought to what FAT records (two-second precision, nothing before
/// 1980), so the format loses nothing the tree states; any other property FAT cannot
/// hold, such as a symbolic link or a mode other than root's `0644`/`0755`, fails the
/// format by name.
///
/// The returned tree is then checked for what the firmware reads ([`required`]).
///
/// # Errors
///
/// [`EngineError::ArtifactMissing`] when the tree has no subtree under the mount point,
/// or lacks a file the firmware reads.
pub(crate) fn split_tree(
    entries: &mut Vec<SourceEntry>,
    ib: ImageBuild,
    kind: BootVolume,
    step: &Step,
) -> Result<Vec<SourceEntry>, EngineError> {
    let mount_point = kind.mount_point();
    let mount = components(mount_point.as_bytes());
    let mut volume = Vec::new();
    let mut kept = Vec::with_capacity(entries.len());
    for mut entry in std::mem::take(entries) {
        let parts = components(&entry.path);
        if parts.len() > mount.len() && parts[..mount.len()] == mount[..] {
            entry.path = join(&parts[mount.len()..]);
            entry.meta = fat_meta(&entry.meta);
            volume.push(entry);
        } else {
            kept.push(entry);
        }
    }
    *entries = kept;
    if volume.is_empty() {
        return Err(EngineError::ArtifactMissing {
            what: format!("the {}'s tree ({mount_point}/)", kind.describe()),
            location: "rootfs tar".into(),
        });
    }
    let required = required(&volume, ib, kind)?;
    for path in &required {
        if file_content(&volume, path).is_none() {
            return Err(EngineError::ArtifactMissing {
                what: format!("{path} on the {}", kind.describe()),
                location: format!("rootfs tar ({mount_point}{path})"),
            });
        }
    }
    step.log(format!(
        "split {} entries out of {mount_point}/ for the {}, holding {}",
        volume.len(),
        kind.describe(),
        required.join(", ")
    ));
    Ok(volume)
}

/// The files the firmware reads from `volume`, as paths from its root
/// ([`required_files`]), reading the firmware volume's `config.txt` from the tree.
///
/// # Errors
///
/// [`EngineError::ArtifactMissing`] when a firmware volume's `config.txt` is absent or
/// not UTF-8, so its directives cannot be read.
fn required(
    volume: &[SourceEntry],
    ib: ImageBuild,
    kind: BootVolume,
) -> Result<Vec<String>, EngineError> {
    let config = match kind {
        BootVolume::Esp => None,
        BootVolume::Firmware => Some(
            file_content(volume, &format!("/{CONFIG_TXT}"))
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| EngineError::ArtifactMissing {
                    what: format!("/{CONFIG_TXT} on the boot volume, as UTF-8 text"),
                    location: format!(
                        "rootfs tar ({}/{CONFIG_TXT})",
                        BootVolume::Firmware.mount_point()
                    ),
                })?,
        ),
    };
    Ok(required_files(ib, kind, config.as_deref()))
}

/// The files the firmware reads from the volume, as paths from its root.
///
/// On an EFI system partition: the architecture's loader at the removable-media path,
/// and the board DTB under [`ESP_DTB_DIR`], at the name the board's u-boot loads by
/// ([`ResolvedEfi::dtb`](boot2deb_core::model::ResolvedEfi::dtb)).
///
/// On a firmware volume: each GPU firmware file the SoC lists, [`CONFIG_TXT`],
/// [`CMDLINE_TXT`], and every file `config`, the volume's `config.txt`, loads: its
/// `kernel=`, `device_tree=` and `initramfs` directives. Those are the kernel hook's
/// lines, so this checks the hook's output against what it says it wrote.
pub(crate) fn required_files(
    ib: ImageBuild,
    kind: BootVolume,
    config: Option<&str>,
) -> Vec<String> {
    match kind {
        BootVolume::Esp => {
            let efi = ib
                .image
                .loader
                .as_ref()
                .and_then(|l| l.efi())
                .expect("an EFI system partition exists only under the efi loader");
            vec![
                format!("/EFI/BOOT/{}", efi.arch.removable_file),
                format!("/{ESP_DTB_DIR}/{}", efi.dtb),
            ]
        }
        BootVolume::Firmware => {
            let rpi = ib
                .build
                .boot
                .rpi_firmware()
                .expect("a firmware volume exists only under rpi-firmware");
            let mut required: Vec<String> = rpi
                .gpu_firmware
                .files
                .iter()
                .map(|f| format!("/{f}"))
                .collect();
            required.push(format!("/{CONFIG_TXT}"));
            required.push(format!("/{CMDLINE_TXT}"));
            for file in config.map(config_txt_files).unwrap_or_default() {
                let path = format!("/{file}");
                if !required.contains(&path) {
                    required.push(path);
                }
            }
            required
        }
    }
}

/// The files `config.txt` tells the GPU firmware to load: the value of each `kernel=`
/// and `device_tree=` line, and the file of each `initramfs <file> <address>` line.
/// Comments, blank lines and every other directive name no file.
fn config_txt_files(config: &str) -> Vec<&str> {
    config
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            if let Some(file) = line
                .strip_prefix("kernel=")
                .or_else(|| line.strip_prefix("device_tree="))
            {
                return Some(file.trim());
            }
            let mut words = line.split_whitespace();
            (words.next() == Some("initramfs"))
                .then(|| words.next())
                .flatten()
        })
        .filter(|file| !file.is_empty())
        .collect()
}

/// The content of the regular file at `path` in `volume`, or `None` when there is none.
fn file_content(volume: &[SourceEntry], path: &str) -> Option<Vec<u8>> {
    volume
        .iter()
        .find(|e| {
            matches!(e.kind, EntryKind::File(_))
                && components(&e.path) == components(path.as_bytes())
        })
        .and_then(|e| match &e.kind {
            EntryKind::File(content) => content.read().ok().map(|c| c.into_owned()),
            _ => None,
        })
}

/// Format the volume's `tree` as a FAT32 volume that fills `partition` of `image`, and
/// scan it there.
///
/// `volume_id` is the serial the boot sector records, from the partition's PARTUUID;
/// `time_secs` stamps the volume label entry, and is the rootfs's own format time so
/// every timestamp on the image follows one clock. The partition's first sector is
/// recorded as the volume's hidden sectors. The image must read as zeros over the
/// partition.
///
/// # Errors
///
/// [`EngineError::ImageGeometry`] when the volume cannot be planned or written, or the
/// tree contains something FAT would lose.
pub(crate) fn format(
    image: ImageFile<'_>,
    partition: &VolumeRegion,
    tree: Vec<SourceEntry>,
    volume_id: u32,
    time_secs: i64,
    step: &Step,
) -> Result<(), EngineError> {
    let (kind, bytes) = (partition.kind, partition.bytes);
    let fail = |detail: String| EngineError::ImageGeometry { detail };
    let mut options = FormatOptions::new(volume_id, fat_time(time_secs))
        .label(VolumeLabel::new(label(kind)).expect("a constant label the format accepts"))
        .plan(plan_request(bytes));
    options.hidden_sectors = u32::try_from(partition.first_lba()).map_err(|_| {
        fail(format!(
            "the {}'s first sector ({}) exceeds 32 bits",
            kind.describe(),
            partition.first_lba()
        ))
    })?;
    let region = || Region::new(image.file, partition.offset, bytes);
    let plan = fat::format_to(tree, bytes, options, region())
        .map_err(|e| fail(format!("the {} failed to format: {e}", kind.describe())))?;
    verify_clean(region(), kind)?;
    let layout = plan.layout();
    step.log(format!(
        "formatted the {bytes}-byte {}: FAT32, {} clusters of {} bytes, serial \
         {volume_id:08X}, scanned clean",
        kind.describe(),
        layout.clusters,
        layout.bytes_per_cluster()
    ));
    Ok(())
}

/// Re-read the `volume` just written with the crate's own reader and scan it whole. Any
/// finding fails, as it does for the rootfs: the volume was written seconds ago by the
/// formatter whose reader is judging it, so a disagreement is a formatter defect.
fn verify_clean(volume: Region<'_>, kind: BootVolume) -> Result<(), EngineError> {
    let mut reader = fat::Reader::open(volume).map_err(|e| EngineError::ImageGeometry {
        detail: format!("re-reading the formatted {}: {e}", kind.describe()),
    })?;
    let report = reader.scan();
    if report.is_clean() {
        return Ok(());
    }
    Err(EngineError::ImageGeometry {
        detail: format!(
            "the formatted {} does not scan clean: {}",
            kind.describe(),
            report.to_report().to_table()
        ),
    })
}

/// `meta` as FAT records it: the same mode and owner, every time the modification time
/// floored to FAT's two-second precision and raised to its epoch, and no birth time.
fn fat_meta(meta: &Metadata) -> Metadata {
    let mut fat = Metadata::new(meta.mode, fat_time(meta.mtime.secs));
    fat.uid = meta.uid;
    fat.gid = meta.gid;
    fat
}

/// `secs` as FAT records it: raised to 1980, its earliest instant, and floored to an even
/// second, its precision. Every FAT volume in an image takes its times through this, so a
/// format loses nothing it was given.
pub(crate) fn fat_time(secs: i64) -> Timestamp {
    Timestamp::from_secs(secs.max(FAT_EPOCH_MIN) & !1)
}

/// The non-empty, non-`.` components of `path`.
fn components(path: &[u8]) -> Vec<&[u8]> {
    path.split(|&b| b == b'/')
        .filter(|c| !c.is_empty() && *c != b".")
        .collect()
}

/// `parts` as an absolute path.
fn join(parts: &[&[u8]]) -> Vec<u8> {
    let mut path = Vec::new();
    for part in parts {
        path.push(b'/');
        path.extend_from_slice(part);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::model::{Loader, ResolvedBuild};
    use boot2deb_core::{resolve_recipe, ConfigRoot, Overrides};
    use ferrosys::{Source, TreeBuilder};
    use std::io::Read;
    use std::path::Path;

    fn resolved(recipe: &str, loader: Option<Loader>) -> ResolvedBuild {
        let root = ConfigRoot::new(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
        );
        resolve_recipe(
            &root,
            recipe,
            &Overrides {
                loader,
                ..Overrides::default()
            },
        )
        .unwrap()
    }

    /// The RK1 under the efi loader, whose ESP contains GRUB and the board DTB.
    fn efi_build() -> ResolvedBuild {
        resolved("turing-rk1/forky", Some(Loader::Efi))
    }

    /// The Raspberry Pi Zero W, whose firmware volume contains the GPU firmware and the
    /// kernel hook's output.
    fn rpi_build() -> ResolvedBuild {
        resolved("raspberrypi-zero-w/forky", None)
    }

    fn step_sink() -> impl Fn(crate::event::Event) {
        |_| {}
    }

    /// A rootfs tree with GRUB installed under `/boot/efi`, as the customize step
    /// leaves it, at an odd-second time FAT cannot record.
    fn esp_tree(dtb: &str) -> Vec<SourceEntry> {
        let t = Timestamp::from_secs(1_794_847_897);
        let dir = Metadata::new(0o755, t);
        let file = Metadata::new(0o644, t);
        let mut tree = TreeBuilder::new()
            .directory(b"/boot".to_vec(), dir)
            .directory(b"/boot/efi".to_vec(), dir)
            .directory(b"/boot/efi/EFI".to_vec(), dir)
            .directory(b"/boot/efi/EFI/BOOT".to_vec(), dir)
            .file(b"/boot/efi/EFI/BOOT/BOOTAA64.EFI".to_vec(), b"MZ", file)
            .directory(b"/boot/efi/EFI/debian".to_vec(), dir)
            .file(b"/boot/efi/EFI/debian/grubaa64.efi".to_vec(), b"MZ", file)
            .directory(b"/boot/efi/dtb".to_vec(), dir);
        let (vendor, _) = dtb.split_once('/').unwrap();
        tree = tree
            .directory(format!("/boot/efi/dtb/{vendor}").into_bytes(), dir)
            .file(
                format!("/boot/efi/dtb/{dtb}").into_bytes(),
                b"\xd0\x0d\xfe\xed",
                file,
            )
            .directory(b"/boot/grub".to_vec(), dir)
            .file(b"/boot/grub/grub.cfg".to_vec(), b"menuentry", file);
        tree.into_entries()
    }

    fn efi_dtb(build: &ResolvedBuild) -> String {
        build
            .image
            .as_ref()
            .unwrap()
            .loader
            .as_ref()
            .and_then(|l| l.efi())
            .unwrap()
            .dtb
            .clone()
    }

    /// A rootfs tree with the firmware volume's files under `/boot/firmware`, as the
    /// kernel hook and the staged GPU firmware leave it, with `config` as `config.txt`.
    fn firmware_tree(config: &str) -> Vec<SourceEntry> {
        let t = Timestamp::from_secs(1_794_847_897);
        let dir = Metadata::new(0o755, t);
        let file = Metadata::new(0o644, t);
        let mut tree = TreeBuilder::new()
            .directory(b"/boot".to_vec(), dir)
            .directory(b"/boot/firmware".to_vec(), dir);
        for name in [
            "bootcode.bin",
            "start.elf",
            "fixup.dat",
            "LICENCE.broadcom",
            "cmdline.txt",
            "vmlinuz",
            "initrd.img",
            "bcm2835-rpi-zero-w.dtb",
        ] {
            tree = tree.file(
                format!("/boot/firmware/{name}").into_bytes(),
                name.as_bytes(),
                file,
            );
        }
        tree.file(
            b"/boot/firmware/config.txt".to_vec(),
            config.as_bytes(),
            file,
        )
        .into_entries()
    }

    const CONFIG: &str = "# Generated\nenable_uart=1\nkernel=vmlinuz\n\
                          initramfs initrd.img followkernel\n\
                          device_tree=bcm2835-rpi-zero-w.dtb\n";

    #[test]
    fn the_subtree_moves_and_the_mount_point_stays() {
        let sink = step_sink();
        let step = Step::start(&sink, "image");
        let build = efi_build();
        let ib = build.as_image().unwrap();
        let dtb = efi_dtb(&build);
        let mut entries = esp_tree(&dtb);
        let esp = split_tree(&mut entries, ib, BootVolume::Esp, &step).unwrap();
        let rootfs: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(
            rootfs.contains(&b"/boot/efi".to_vec()),
            "the mount point stays"
        );
        assert!(rootfs.contains(&b"/boot/grub/grub.cfg".to_vec()));
        assert!(!rootfs.iter().any(|p| p.starts_with(b"/boot/efi/")));
        let moved: Vec<_> = esp.iter().map(|e| e.path.clone()).collect();
        assert!(moved.contains(&b"/EFI/BOOT/BOOTAA64.EFI".to_vec()));
        assert!(moved.contains(&format!("/dtb/{dtb}").into_bytes()));
        // Times are FAT's: even seconds.
        assert!(esp.iter().all(|e| e.meta.mtime.secs % 2 == 0));
    }

    #[test]
    fn a_tree_without_the_loader_or_the_dtb_is_refused() {
        let sink = step_sink();
        let step = Step::start(&sink, "image");
        let build = efi_build();
        let ib = build.as_image().unwrap();
        let dtb = efi_dtb(&build);
        let mut entries = esp_tree("rockchip/other.dtb");
        let err = split_tree(&mut entries, ib, BootVolume::Esp, &step).unwrap_err();
        assert!(err.to_string().contains(&format!("/dtb/{dtb}")), "{err}");

        let mut no_loader: Vec<_> = esp_tree(&dtb)
            .into_iter()
            .filter(|e| !e.path.ends_with(b"BOOTAA64.EFI"))
            .collect();
        let err = split_tree(&mut no_loader, ib, BootVolume::Esp, &step).unwrap_err();
        assert!(err.to_string().contains("/EFI/BOOT/BOOTAA64.EFI"), "{err}");

        let mut none: Vec<_> = esp_tree(&dtb)
            .into_iter()
            .filter(|e| !e.path.starts_with(b"/boot/efi/"))
            .collect();
        assert!(split_tree(&mut none, ib, BootVolume::Esp, &step).is_err());
    }

    /// The firmware volume moves out from under `/boot/firmware`, and every file the GPU
    /// firmware and `config.txt` refer to has to be there.
    #[test]
    fn a_firmware_volume_holds_what_config_txt_loads() {
        let sink = step_sink();
        let step = Step::start(&sink, "image");
        let build = rpi_build();
        let ib = build.as_image().unwrap();
        let mut entries = firmware_tree(CONFIG);
        let volume = split_tree(&mut entries, ib, BootVolume::Firmware, &step).unwrap();
        assert!(entries.iter().any(|e| e.path == b"/boot/firmware"));
        assert!(!entries
            .iter()
            .any(|e| e.path.starts_with(b"/boot/firmware/")));
        assert!(volume.iter().any(|e| e.path == b"/start.elf"));

        // A kernel config.txt names but the tree lacks is refused by name.
        let missing = CONFIG.replace("kernel=vmlinuz", "kernel=zImage");
        let err = split_tree(
            &mut firmware_tree(&missing),
            ib,
            BootVolume::Firmware,
            &step,
        )
        .unwrap_err();
        assert!(err.to_string().contains("/zImage"), "{err}");

        // So is a GPU firmware file the SoC names.
        let mut no_firmware: Vec<_> = firmware_tree(CONFIG)
            .into_iter()
            .filter(|e| !e.path.ends_with(b"/start.elf"))
            .collect();
        let err = split_tree(&mut no_firmware, ib, BootVolume::Firmware, &step).unwrap_err();
        assert!(err.to_string().contains("/start.elf"), "{err}");
    }

    #[test]
    fn config_txt_names_its_kernel_initramfs_and_device_tree() {
        assert_eq!(
            config_txt_files(CONFIG),
            ["vmlinuz", "initrd.img", "bcm2835-rpi-zero-w.dtb"]
        );
        assert!(config_txt_files("# kernel=x\n\ninitramfs\narm_64bit=0\n").is_empty());
    }

    #[test]
    fn the_volume_is_fat32_reproducible_and_reads_back() {
        let sink = step_sink();
        let step = Step::start(&sink, "image");
        let build = efi_build();
        let dtb = efi_dtb(&build);
        let mut entries = esp_tree(&dtb);
        let esp = split_tree(
            &mut entries,
            build.as_image().unwrap(),
            BootVolume::Esp,
            &step,
        )
        .unwrap();
        let partition = VolumeRegion {
            kind: BootVolume::Esp,
            offset: 16 << 20,
            bytes: 64 << 20,
        };
        let write = |tree| {
            let file = tempfile::tempfile().unwrap();
            let image = ImageFile {
                file: &file,
                name: Path::new("disk.img"),
            };
            format(image, &partition, tree, 0x1234_abcd, 1_794_847_897, &step).unwrap();
            let mut volume = Vec::new();
            Region::new(&file, partition.offset, partition.bytes)
                .read_to_end(&mut volume)
                .unwrap();
            volume
        };
        let (a, b) = (write(esp.clone()), write(esp));
        assert_eq!(a.len() as u64, partition.bytes);
        assert_eq!(a, b, "two formats of one tree are the same bytes");
        let mut reader = fat::Reader::open(std::io::Cursor::new(a)).unwrap();
        assert_eq!(reader.layout().fat_type, FatType::Fat32);
        let node = reader.lookup(b"/EFI/BOOT/BOOTAA64.EFI").unwrap();
        assert_eq!(reader.read_data(&node).unwrap(), b"MZ");
        let node = reader.lookup(format!("/dtb/{dtb}").as_bytes()).unwrap();
        assert_eq!(reader.read_data(&node).unwrap(), b"\xd0\x0d\xfe\xed");
    }

    #[test]
    fn a_partition_too_small_for_fat32_is_refused() {
        assert!(check_size(BootVolume::Esp, 16 << 20).is_err());
        assert!(check_size(BootVolume::Firmware, 256 << 20).is_ok());
    }

    /// The image's volume comes from the loader or the boot method, never both.
    #[test]
    fn the_volume_follows_the_loader_or_the_boot_method() {
        let efi = efi_build();
        assert_eq!(
            volume(efi.as_image().unwrap()).unwrap().map(|(k, _)| k),
            Some(BootVolume::Esp)
        );
        let rpi = rpi_build();
        assert_eq!(
            volume(rpi.as_image().unwrap()).unwrap(),
            Some((BootVolume::Firmware, 256 << 20))
        );
        let extlinux = resolved("turing-rk1/forky", Some(Loader::Extlinux));
        assert_eq!(volume(extlinux.as_image().unwrap()).unwrap(), None);
    }
}
