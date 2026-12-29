//! The per-unit seed partition: a 1 MiB FAT12 volume holding `seed.txt`, built
//! whole and written whole.
//!
//! The seed is how one image presses six cards that do not collide. `press
//! --hostname --ssh-key --wifi-ssid` regenerates the partition per unit, and the
//! device's first-boot hook applies what it finds.
//!
//! FAT, because an operator can edit the file from any laptop: plug the card in, open
//! `seed.txt`, change the hostname, eject. None of that needs `dd`, root, or boot2deb
//! installed.
//!
//! **Regenerated, never mutated.** Whether at build time (the empty template),
//! at press time, or under `boot2deb seed`, the whole partition image is built
//! in memory ([`partition_image`]) and written as one unit. A partition small
//! enough to regenerate needs no in-place FAT writer and no extent bookkeeping. It
//! also makes re-personalizing an already-pressed image the same code path as a fresh
//! press.
//!
//! The text format is `key=value` lines, with `#` comments. An unknown key applies
//! nothing, and the device hook logs it. [`render`] writes the text, and the hook's shell
//! parser is what reads it. An absent or empty seed means "personalize
//! nothing", so an unpersonalized image behaves exactly like one pressed with
//! no keys at all.

use crate::error::EngineError;
use boot2deb_core::press::{SEED_PARTITION_BYTES, SEED_PARTLABEL};
use ferrosys::fat::{self, FormatOptions, VolumeLabel};
use ferrosys::{Metadata, TreeBuilder};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// The name the seed file has inside the FAT volume — what an operator opens.
pub const SEED_FILE: &str = "seed.txt";

/// The FAT volume label, so a desktop OS mounts the card as something
/// recognizable rather than `NO NAME`.
pub(crate) const SEED_LABEL: &str = "B2D-SEED";

/// The keys a seed can contain. Every field is optional, and the default is the empty
/// seed the built image ships. Unknown keys in the file are ignored on both
/// sides, so an old image meets a newer seed (and the reverse) safely.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeedKeys {
    /// `hostname=` — applied via `hostnamectl` plus `/etc/hosts` at first boot.
    pub hostname: Option<String>,
    /// `authorized_key=` lines — appended to the default account's
    /// `authorized_keys`, one entry each.
    pub authorized_keys: Vec<String>,
    /// `wifi_ssid=` — the network the hook writes a NetworkManager connection
    /// profile for, on images that contain NetworkManager (every Wi-Fi-capable
    /// board's do). Elsewhere the hook logs and skips. The canonical per-site
    /// value that must never sit in a committed recipe.
    pub wifi_ssid: Option<String>,
    /// `wifi_psk=` — the WPA passphrase for [`wifi_ssid`](Self::wifi_ssid).
    /// Absent means an open network. Plaintext on the FAT volume by design,
    /// like the rest of the seed: the card personalizes the unit, it is not a
    /// secret store.
    pub wifi_psk: Option<String>,
    /// `static_ip=` — static IPv4 (`address/prefix[,gateway[,dns...]]`, validated by
    /// `boot2deb_core::staticip`) for the connection the seed sets up. That is the
    /// Wi-Fi profile when [`wifi_ssid`](Self::wifi_ssid) is present, and the wired
    /// port that [`static_ip_interface`](Self::static_ip_interface) describes otherwise.
    /// An image with NetworkManager gets a connection profile, and one whose wired
    /// network netplan configures gets a netplan file. An image that runs dhcpcd gets a
    /// `dhcpcd.conf` stanza, and any other a logged skip. Absent means DHCP.
    pub static_ip: Option<String>,
    /// `static_ip_interface=`, the wired port [`static_ip`](Self::static_ip) is for, by
    /// its interface name, validated by `boot2deb_core::staticip::check_interface`.
    /// Absent means the board's only wired port, or, of several, the one with a cable
    /// connected at first boot. When that is not exactly one, the hook logs it and
    /// leaves every port on DHCP. It has no meaning with
    /// [`wifi_ssid`](Self::wifi_ssid).
    pub static_ip_interface: Option<String>,
}

impl SeedKeys {
    /// Whether this seed personalizes anything at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hostname.is_none()
            && self.authorized_keys.is_empty()
            && self.wifi_ssid.is_none()
            && self.wifi_psk.is_none()
            && self.static_ip.is_none()
            && self.static_ip_interface.is_none()
    }
}

/// Render the seed file's text: a self-describing header, then one `key=value`
/// line per entry. The header is what someone who finds the card reads, so it
/// says what the file is and that editing it is expected.
#[must_use]
pub fn render(keys: &SeedKeys) -> String {
    let mut out = String::from(
        "# boot2deb per-unit seed. Applied once at first boot; edit freely.\n\
         # Keys: hostname=<name>   authorized_key=<ssh public key line>\n\
         #       wifi_ssid=<network name>   wifi_psk=<passphrase; omit for an open network>\n\
         #       static_ip=<address/prefix[,gateway[,dns...]]; omit for DHCP>\n\
         #       static_ip_interface=<port name; needed only with several cables connected>\n\
         # A missing or empty file personalizes nothing.\n",
    );
    if let Some(hostname) = &keys.hostname {
        out.push_str("hostname=");
        out.push_str(hostname);
        out.push('\n');
    }
    for key in &keys.authorized_keys {
        out.push_str("authorized_key=");
        out.push_str(key);
        out.push('\n');
    }
    if let Some(ssid) = &keys.wifi_ssid {
        out.push_str("wifi_ssid=");
        out.push_str(ssid);
        out.push('\n');
    }
    if let Some(psk) = &keys.wifi_psk {
        out.push_str("wifi_psk=");
        out.push_str(psk);
        out.push('\n');
    }
    if let Some(ip) = &keys.static_ip {
        out.push_str("static_ip=");
        out.push_str(ip);
        out.push('\n');
    }
    if let Some(interface) = &keys.static_ip_interface {
        out.push_str("static_ip_interface=");
        out.push_str(interface);
        out.push('\n');
    }
    out
}

/// Build the whole 1 MiB partition image: a FAT12 volume containing
/// [`SEED_FILE`] with `keys` rendered into it.
///
/// `volume_id` and `time_secs` are the two values a FAT format would otherwise
/// invent. Both are supplied, so the built-in seed is a function of the lock (the
/// identity derivation and the rootfs timestamp), and a press-time seed is a function
/// of its inputs. `offset_sectors` is where the partition sits on the medium,
/// recorded as the volume's hidden-sector count.
///
/// # Errors
///
/// [`EngineError::ImageGeometry`] when the format refuses — which, with a fixed
/// size and a one-file root-owned tree, means a bug rather than an input.
pub fn partition_image(
    keys: &SeedKeys,
    volume_id: u32,
    time_secs: i64,
    offset_sectors: u32,
) -> Result<Vec<u8>, EngineError> {
    // ferrosys counts a time FAT cannot record as a fidelity loss, so it is given one
    // FAT can.
    let time = crate::image::fat_time(time_secs);
    let source = TreeBuilder::new().file(
        format!("/{SEED_FILE}").into_bytes(),
        render(keys).into_bytes(),
        Metadata::new(0o644, time),
    );
    let mut options = FormatOptions::new(volume_id, time)
        .label(VolumeLabel::new(SEED_LABEL).expect("a constant label the format accepts"));
    options.hidden_sectors = offset_sectors;
    let image = fat::format(source, SEED_PARTITION_BYTES, options).map_err(|e| {
        EngineError::ImageGeometry {
            detail: format!("the seed partition failed to format: {e}"),
        }
    })?;
    debug_assert!(
        image.fidelity().is_faithful(),
        "a 0644 root file loses nothing"
    );
    Ok(image.into_bytes())
}

/// Regenerate the seed partition of an already-pressed image file (`boot2deb seed`,
/// and the personalization half of `press`).
///
/// This finds the seed's entry in the target's partition table
/// ([`TableEntry::is_seed`](crate::image::TableEntry::is_seed)). It rebuilds the partition
/// image and writes it over the old one.
///
/// The volume id is derived from the entry's own PARTUUID
/// ([`PartUuid::volume_id`](crate::image::PartUuid::volume_id)), as the build derives
/// it, so re-seeding does not change the volume's identity. `time_secs` is the
/// caller's, since a wall-clock re-personalization is per-unit data rather than a
/// reproducible artifact.
///
/// # Errors
///
/// [`EngineError::ImageVerifyTable`] when the target contains no readable partition
/// table, no seed partition, or one that runs past its end. I/O errors name the target.
pub fn rewrite_seed(target: &Path, keys: &SeedKeys, time_secs: i64) -> Result<(), EngineError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .map_err(|e| EngineError::io(target, e))?;
    rewrite_seed_of(&file, target, keys, time_secs)
}

/// [`rewrite_seed`] of an image that is already open, which an error calls `target`.
///
/// # Errors
///
/// As [`rewrite_seed`].
pub fn rewrite_seed_of(
    file: &std::fs::File,
    target: &Path,
    keys: &SeedKeys,
    time_secs: i64,
) -> Result<(), EngineError> {
    let table = crate::press::verify::read_table_of(file, target)?;
    let len = file
        .metadata()
        .map_err(|e| EngineError::io(target, e))?
        .len();
    let bad = |detail: String| EngineError::ImageVerifyTable {
        target: target.display().to_string(),
        detail,
    };
    let entry = table.iter().find(|e| e.is_seed()).ok_or_else(|| {
        bad(format!(
            "no `{SEED_PARTLABEL}` partition — this image predates the seed \
             partition; press a fresh one from current artifacts"
        ))
    })?;
    let (offset, bytes) = entry.extent(len).map_err(bad)?;
    if bytes != SEED_PARTITION_BYTES {
        return Err(bad(format!(
            "the `{SEED_PARTLABEL}` partition is {bytes} bytes, expected \
             {SEED_PARTITION_BYTES} — not a seed this build writes"
        )));
    }
    let image = partition_image(
        keys,
        entry.partuuid.volume_id(),
        time_secs,
        u32::try_from(entry.first_lba).unwrap_or(0),
    )?;
    file.write_all_at(&image, offset)
        .and_then(|()| file.sync_all())
        .map_err(|e| EngineError::io(target, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{gpt_disk, seeded_disk, SEED_FIRST_LBA};

    /// The text of the seed file in `partition`, as an operator's machine reads it.
    fn seed_text(partition: &[u8]) -> String {
        let mut reader = fat::Reader::open(std::io::Cursor::new(partition)).unwrap();
        let node = reader.lookup(SEED_FILE.as_bytes()).unwrap();
        String::from_utf8(reader.read_data(&node).unwrap()).unwrap()
    }

    /// Every key gets a line of its own, one per authorized key, and the empty seed is
    /// comments alone.
    #[test]
    fn a_seed_renders_one_line_per_key() {
        let keys = SeedKeys {
            hostname: Some("rk1-03".into()),
            authorized_keys: vec!["ssh-ed25519 A opr@x".into(), "ssh-rsa B b@x".into()],
            wifi_ssid: Some("lab net".into()),
            wifi_psk: Some("hunter22hunter22".into()),
            static_ip: Some("192.168.1.50/24,192.168.1.1,1.1.1.1".into()),
            static_ip_interface: Some("eth1".into()),
        };
        let lines = |keys: &SeedKeys| -> Vec<String> {
            render(keys)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .map(str::to_string)
                .collect()
        };
        assert_eq!(
            lines(&keys),
            [
                "hostname=rk1-03",
                "authorized_key=ssh-ed25519 A opr@x",
                "authorized_key=ssh-rsa B b@x",
                "wifi_ssid=lab net",
                "wifi_psk=hunter22hunter22",
                "static_ip=192.168.1.50/24,192.168.1.1,1.1.1.1",
                "static_ip_interface=eth1",
            ]
        );
        assert!(SeedKeys::default().is_empty());
        assert!(lines(&SeedKeys::default()).is_empty());
    }

    /// The partition image is exactly the partition's size, deterministic in its
    /// inputs, and reads back through ferrosys's own FAT reader with the seed
    /// file intact — the operator-edits-it promise, checked from the read side.
    #[test]
    fn the_partition_image_is_deterministic_and_reads_back() {
        let keys = SeedKeys {
            hostname: Some("h96-01".into()),
            authorized_keys: vec!["ssh-ed25519 KEY op@x".into()],
            ..SeedKeys::default()
        };
        let a = partition_image(&keys, 0xb2d5_eed1, 1_700_000_000, 2048).unwrap();
        let b = partition_image(&keys, 0xb2d5_eed1, 1_700_000_000, 2048).unwrap();
        assert_eq!(a.len() as u64, SEED_PARTITION_BYTES);
        assert_eq!(a, b, "two builds of one seed are the same bytes");
        let c = partition_image(&keys, 0xb2d5_eed2, 1_700_000_000, 2048).unwrap();
        assert_ne!(a, c, "the volume id reaches the bytes");

        assert_eq!(seed_text(&a), render(&keys));
    }

    /// A pre-1980 build epoch clamps to FAT's minimum rather than refusing the
    /// whole image over a timestamp the format cannot spell — and an odd second
    /// rounds down to the format's two-second grid rather than counting as a
    /// fidelity loss.
    #[test]
    fn out_of_grid_timestamps_clamp() {
        let img = partition_image(&SeedKeys::default(), 1, 0, 0).unwrap();
        assert_eq!(img.len() as u64, SEED_PARTITION_BYTES);
        let odd = partition_image(&SeedKeys::default(), 1, 1_700_000_001, 0).unwrap();
        assert_eq!(
            odd,
            partition_image(&SeedKeys::default(), 1, 1_700_000_000, 0).unwrap()
        );
    }

    /// `rewrite_seed` finds the partition by label, replaces exactly its range,
    /// and refuses a medium without one.
    #[test]
    fn rewrite_replaces_the_partition_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let disk_path = tmp.path().join("card.img");
        let mut disk = seeded_disk(8 << 20);
        let start = usize::try_from(SEED_FIRST_LBA * 512).unwrap();
        let end = start + usize::try_from(SEED_PARTITION_BYTES).unwrap();
        // Sentinels on both sides of the seed range, to prove the write stays inside it.
        disk[start - 1] = 0x5a;
        disk[end] = 0x5a;
        std::fs::write(&disk_path, &disk).unwrap();

        let keys = SeedKeys {
            hostname: Some("c201-02".into()),
            ..SeedKeys::default()
        };
        rewrite_seed(&disk_path, &keys, 1_700_000_000).unwrap();

        // The seed range now reads as the FAT volume asked for, and nothing else changed.
        let bytes = std::fs::read(&disk_path).unwrap();
        assert_eq!(seed_text(&bytes[start..end]), render(&keys));
        assert!(bytes[..start] == disk[..start]);
        assert!(bytes[end..] == disk[end..]);

        // A disk without the partition refuses with directions.
        let bare = tmp.path().join("bare.img");
        std::fs::write(&bare, gpt_disk(4 << 20, &[("rootfs", 2048, 2048)])).unwrap();
        let err = rewrite_seed(&bare, &keys, 1_700_000_000).unwrap_err();
        let EngineError::ImageVerifyTable { detail, .. } = err else {
            panic!("expected ImageVerifyTable, got {err}");
        };
        assert!(detail.contains("press a fresh one"), "{detail}");

        // An image cut short inside its seed is refused rather than grown by the write.
        let cut = tmp.path().join("cut.img");
        std::fs::write(&cut, &disk[..end - 4096]).unwrap();
        assert!(rewrite_seed(&cut, &keys, 1_700_000_000).is_err());
        assert_eq!(std::fs::metadata(&cut).unwrap().len(), (end - 4096) as u64);
    }
}
