//! Produce image files from a build's artifacts: the streaming write behind
//! `boot2deb press`, the verification of what was written, and the per-unit seed
//! partition.
//!
//! boot2deb does not write devices. Flashing is a flasher's job, and any dd-like
//! tool can take the file `press` emits. What lives here is everything up to that
//! file:
//!
//! - [`mod@write`] streams a (compressed) artifact into a destination with a digest
//!   tap.
//! - [`verify`] re-reads what was written and checks it against the digest.
//! - [`output`] is the file a press writes, which has no name until it is finished.
//! - [`seed`] regenerates the per-unit personalization partition inside the file.
//!
//! Re-assembly with tree additions is the other way `press` produces a file. It is
//! the image node's [`press_image`](crate::image::press_image), fed by the
//! [`additions`] model defined here. That model's `.tmpl` entries are expanded
//! against the image's own identity by [`mod@template`]. A re-assembly can also give the
//! image identifiers of its own, drawn for that one medium ([`identity`]).
//!
//! Everything runs against ordinary files, so the whole path is unit-tested on
//! any host with no root and no device.

pub mod additions;
pub mod identity;
pub mod output;
pub mod seed;
pub mod template;
pub mod verify;
pub mod write;

/// A path in the rootfs tree, for a message.
pub(crate) fn printable(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

#[cfg(test)]
mod tests {
    //! The whole press path end to end: a compressed artifact with a seed
    //! partition streams into an output file, verifies, personalizes, and reads
    //! back.

    use crate::event::{Event, Step};
    use crate::test_support::seeded_disk;
    use std::io::Write as _;
    use std::path::Path;

    /// A miniature but structurally real image: GPT with `b2d-seed` + `rootfs`,
    /// the build's empty seed in place, xz-compressed like a build artifact.
    fn artifact(dir: &Path) -> std::path::PathBuf {
        let raw = dir.join("mini.img");
        std::fs::write(&raw, seeded_disk(8 << 20)).unwrap();
        super::seed::rewrite_seed(&raw, &super::seed::SeedKeys::default(), 1_700_000_000).unwrap();
        let xz = dir.join("mini.img.xz");
        let mut w = lzma_rust2::XzWriter::new(
            std::fs::File::create(&xz).unwrap(),
            lzma_rust2::XzOptions::with_preset(1),
        )
        .unwrap();
        w.write_all(&std::fs::read(&raw).unwrap()).unwrap();
        w.finish().unwrap();
        std::fs::remove_file(&raw).unwrap();
        xz
    }

    #[test]
    fn the_press_round_trip_streams_verifies_and_personalizes() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = artifact(tmp.path());
        let dest = tmp.path().join("card.img");

        let sink = |_: Event| {};
        let step = Step::start(&sink, "press");

        // Write, exactly as a plain press does.
        let f = std::fs::File::create_new(&dest).unwrap();
        let written = super::write::stream_image(&artifact, &f, &dest, &step).unwrap();
        f.sync_all().unwrap();
        assert_eq!(written.bytes, 8 << 20);

        // Verify: digest re-read. The table is then the artifact's own.
        let read = std::fs::File::open(&dest).unwrap();
        super::verify::verify_digest(&read, &dest, &written, &step).unwrap();
        let planned = super::verify::planned_table(&artifact).unwrap();
        let read_back = super::verify::read_back_table(&dest).unwrap();
        super::verify::compare_tables("t", &planned, &read_back).unwrap();
        assert_eq!(planned.len(), 2, "seed + rootfs");

        // Personalize, exactly as `boot2deb seed` (and `press --hostname`) does
        // after the write.
        let keys = super::seed::SeedKeys {
            hostname: Some("rk1-07".into()),
            authorized_keys: vec!["ssh-ed25519 KEY op@x".into()],
            ..super::seed::SeedKeys::default()
        };
        super::seed::rewrite_seed(&dest, &keys, 1_700_000_000).unwrap();

        // Read back through ferrosys's FAT reader: the operator-visible file says what was
        // asked.
        let bytes = std::fs::read(&dest).unwrap();
        let (start, len) = super::verify::read_back_table(&dest)
            .unwrap()
            .iter()
            .find(|e| e.is_seed())
            .unwrap()
            .extent(bytes.len() as u64)
            .unwrap();
        let volume = &bytes[start as usize..(start + len) as usize];
        let mut reader = ferrosys::fat::Reader::open(std::io::Cursor::new(volume)).unwrap();
        let node = reader.lookup(super::seed::SEED_FILE.as_bytes()).unwrap();
        let text = String::from_utf8(reader.read_data(&node).unwrap()).unwrap();
        assert_eq!(text, super::seed::render(&keys));
        step.finish();
    }
}
