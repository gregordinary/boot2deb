//! The signed kernel inside a slot: parsed, verified, and signed again under a new kernel
//! command line.
//!
//! A partition is three regions laid end to end:
//!
//! - The **keyblock** contains the *data key*, the public half of the key that signs
//!   everything after it. The firmware checks the keyblock against its own kernel subkey.
//!   A SHA-512 checksum covers the header and the data key, so damage shows without that
//!   subkey. Signing again keeps the keyblock unchanged.
//! - The **preamble** records where the body loads and where its bootloader stub sits,
//!   and contains the body's signature. Its own signature covers its header and that body
//!   signature.
//! - The **body** is the kernel blob, a 4 KiB area holding the NUL-terminated command
//!   line, a 4 KiB parameters area, and the bootloader stub.
//!
//! The command line lives in the signed body. Changing it means signing the body again,
//! then the preamble whose signature covers the body's. Nothing else moves: every size,
//! every offset, the keyblock, and every other byte of the body stay as they were.
//!
//! Signatures are RSASSA-PKCS1-v1_5 over SHA-256, which is deterministic. The same bytes
//! signed with the same key give the same signature. The tests therefore hold this module
//! to partitions `futility` packed and repacked, byte for byte.

use crate::error::{malformed, Error, Region};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::{BoxedUint, Pkcs1v15Sign, PrivateKey, PublicKey};
use sha2::{Digest, Sha256, Sha512};
use std::fmt;
use std::ops::Range;

/// The first eight bytes of every signed kernel partition.
pub const KEYBLOCK_MAGIC: &[u8; 8] = b"CHROMEOS";

/// The command-line area's size, `CROS_CONFIG_SIZE` in `futility`. The line is
/// NUL-terminated inside it, so it has room for one byte less than this.
const CONFIG_BYTES: usize = 4096;

/// The longest command line a signed kernel has room for, in bytes.
pub const MAX_CMDLINE: usize = CONFIG_BYTES - 1;

/// The parameters area between the command line and the bootloader stub,
/// `CROS_PARAMS_SIZE` in `futility`. It contains x86 boot parameters and is zero on ARM.
const PARAMS_BYTES: usize = 4096;

/// The public exponent of every vboot key. A packed key stores only the modulus and two
/// Montgomery constants, because the firmware's verifier fixes the exponent at F4.
const PUBLIC_EXPONENT: u32 = 65_537;

/// The smallest modulus a vboot algorithm uses, in bits.
const MIN_MODULUS_BITS: usize = 1024;

/// The largest modulus a vboot algorithm uses, in bits.
const MAX_MODULUS_BITS: usize = 8192;

/// RSASSA-PKCS1-v1_5 padding for a SHA-256 digest, every vboot signature's.
///
/// The `DigestInfo` header it places before the digest is derived from the hash type.
/// The partitions `futility` packed, which the tests hold this module to byte for byte,
/// pin that header.
fn pkcs1v15_sha256() -> Pkcs1v15Sign {
    Pkcs1v15Sign::new::<Sha256>()
}

/// The vboot structure version this module reads, for both the keyblock and the
/// preamble. Every depthcharge firmware boots version 2.
const STRUCT_VERSION_MAJOR: u32 = 2;

// Field offsets, from vboot's own structure definitions. Every field is little-endian.
// Each size, offset, and address is a 32-bit value followed by 32 reserved bits, or a
// 64-bit value, so each is read here as a u64. The two version fields are plain u32s.

/// Keyblock: the header version's major number.
const KB_VERSION_MAJOR: usize = 8;
/// Keyblock: its total size, padding included.
const KB_SIZE: usize = 16;
/// Keyblock: the header of its checksum, a SHA-512 digest in the form of a signature.
const KB_HASH: usize = 48;
/// Keyblock: the packed data key's header.
const KB_DATA_KEY: usize = 80;
/// Packed key header: the key data's offset from the header.
const KEY_OFFSET: usize = 0;
/// Packed key header: the key data's size.
const KEY_SIZE: usize = 8;
/// Packed key header: the vboot algorithm id.
const KEY_ALGORITHM: usize = 16;
/// Packed key header: its size.
const KEY_HEADER: usize = 32;
/// The keyblock's fixed header, which ends with the packed data key's.
const KB_HEADER: usize = KB_DATA_KEY + KEY_HEADER;
/// Preamble: its total size, padding included.
const PRE_SIZE: usize = 0;
/// Preamble: the signature over the preamble.
const PRE_SIGNATURE: usize = 8;
/// Preamble: the header version's major number.
const PRE_VERSION_MAJOR: usize = 32;
/// Preamble: the address the body is loaded at.
const PRE_BODY_LOAD: usize = 48;
/// Preamble: the bootloader stub's address, in the same address space as the body's.
const PRE_BOOTLOADER: usize = 56;
/// Preamble: the signature over the body.
const PRE_BODY_SIGNATURE: usize = 72;
/// A signature header's size: the signature's offset from the header, its size, and the
/// length of the data it signs.
const SIG_HEADER: usize = 24;
/// The preamble header bytes this module reads, which end with the body signature's
/// header.
const PRE_HEADER: usize = PRE_BODY_SIGNATURE + SIG_HEADER;

/// The modulus size, in bits, that a vboot algorithm id names, for the ids that hash with
/// SHA-256. vboot numbers its algorithms by modulus and then by hash: SHA-1, SHA-256,
/// SHA-512. SHA-256 is the hash every depthcharge kernel key uses, so it is the one this
/// module signs with, and the others are refused by id.
fn sha256_modulus_bits(algorithm: u64) -> Option<usize> {
    match algorithm {
        1 => Some(1024),
        4 => Some(2048),
        7 => Some(4096),
        10 => Some(8192),
        _ => None,
    }
}

/// A signed kernel partition, parsed and with its checksum and both signatures verified.
///
/// The signatures are checked against the data key inside the partition, and that key
/// against the keyblock's checksum. That proves the contents are intact and were signed
/// with that key. It does not prove that a given board's firmware trusts the key. The
/// keyblock's own signature is not checked, because the key that made it is not in the
/// partition.
pub struct KernelPartition {
    // Every range is an absolute byte range of the partition, checked to lie inside it, so
    // nothing after `parse` indexes out of bounds.
    /// The whole partition image, as written to a kernel slot.
    bytes: Vec<u8>,
    /// The vboot algorithm the keyblock's data key declares.
    algorithm: u64,
    /// The keyblock's data key, which verifies both signatures.
    data_key: PublicKey,
    /// The body: the kernel blob, the command line, the parameters, the stub.
    body: Range<usize>,
    /// The command-line area inside the body.
    config: Range<usize>,
    /// Where the body's signature is stored, inside the preamble.
    body_signature: Range<usize>,
    /// The part of the preamble its own signature covers, the body signature included.
    preamble_signed: Range<usize>,
    /// Where the preamble's signature is stored, outside the part it covers.
    preamble_signature: Range<usize>,
}

impl KernelPartition {
    /// Parse a signed kernel partition. Verify its keyblock's checksum, then both of its
    /// signatures against the data key the keyblock contains.
    ///
    /// The checksum and the preamble's signature must cover every field read from the
    /// structure they protect, as the firmware requires. A field outside them can change
    /// without either one showing it.
    ///
    /// Verification comes first because it proves the layout was read correctly. A
    /// partition whose fields were misread fails here instead of being signed again into
    /// something the firmware rejects.
    ///
    /// `bytes` can be a whole kernel slot. Whatever follows the signed kernel is kept as it
    /// is and not checked.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSigned`] when the bytes do not start with [`KEYBLOCK_MAGIC`].
    /// - [`Error::Version`] or [`Error::Algorithm`] when the partition is of a kind this
    ///   crate does not read.
    /// - [`Error::Malformed`] when it is truncated, or its fields contradict each other.
    /// - [`Error::KeyblockChecksum`] when the keyblock does not match its checksum.
    /// - [`Error::BadSignature`] when a signature does not verify.
    pub fn parse(bytes: Vec<u8>) -> Result<Self, Error> {
        if !bytes.starts_with(KEYBLOCK_MAGIC) {
            return Err(Error::NotSigned);
        }
        let keyblock_version = u32_at(&bytes, KB_VERSION_MAJOR)?;
        if keyblock_version != STRUCT_VERSION_MAJOR {
            return Err(Error::Version {
                structure: "keyblock",
                version: keyblock_version,
            });
        }
        let keyblock_len = usize_at(&bytes, KB_SIZE)?;
        let keyblock = within(&bytes, 0..keyblock_len, "the keyblock")?;

        let algorithm = u64_at(keyblock, KB_DATA_KEY + KEY_ALGORITHM)?;
        let bits = sha256_modulus_bits(algorithm).ok_or(Error::Algorithm { algorithm })?;
        let key_start = KB_DATA_KEY
            .checked_add(usize_at(keyblock, KB_DATA_KEY + KEY_OFFSET)?)
            .ok_or_else(|| malformed("its data key's offset overflows"))?;
        let key_len = usize_at(keyblock, KB_DATA_KEY + KEY_SIZE)?;
        let key_data = within(keyblock, span(key_start, key_len)?, "the data key")?;
        if key_start < KB_HEADER {
            return Err(malformed("its data key overlaps the key header"));
        }
        verify_keyblock_checksum(keyblock, key_start + key_len)?;
        let data_key = packed_public_key(key_data, bits)?;
        let signature_len = bits / 8;

        let preamble_start = keyblock_len;
        let preamble_len = usize_at(&bytes, preamble_start + PRE_SIZE)?;
        let preamble = span(preamble_start, preamble_len)?;
        within(&bytes, preamble.clone(), "the preamble")?;
        if preamble_len < PRE_HEADER {
            return Err(malformed(format!(
                "its preamble is {preamble_len} bytes, shorter than the {PRE_HEADER}-byte \
                 header"
            )));
        }
        let preamble_version = u32_at(&bytes, preamble_start + PRE_VERSION_MAJOR)?;
        if preamble_version != STRUCT_VERSION_MAJOR {
            return Err(Error::Version {
                structure: "preamble",
                version: preamble_version,
            });
        }
        let (preamble_signature, preamble_signed_len) = signature_at(
            &bytes,
            preamble_start + PRE_SIGNATURE,
            &preamble,
            signature_len,
        )?;
        if preamble_signed_len < PRE_HEADER {
            return Err(malformed(format!(
                "its preamble signature covers {preamble_signed_len} bytes, fewer than the \
                 {PRE_HEADER}-byte header"
            )));
        }
        let preamble_signed = span(preamble_start, preamble_signed_len)?;
        if preamble_signed.end > preamble.end {
            return Err(malformed(
                "its preamble signature covers more than the preamble",
            ));
        }
        if overlaps(&preamble_signature, &preamble_signed) {
            return Err(malformed(
                "its preamble signature lies inside the bytes it signs",
            ));
        }
        let (body_signature, body_len) = signature_at(
            &bytes,
            preamble_start + PRE_BODY_SIGNATURE,
            &preamble,
            signature_len,
        )?;
        if body_signature.end > preamble_signed.end {
            return Err(malformed(
                "its preamble signature does not cover the body signature",
            ));
        }
        let body = span(preamble.end, body_len)?;
        within(&bytes, body.clone(), "the body")?;

        // The command line sits just below the parameters area, which sits just below
        // the stub. The preamble states the stub's address and the body's, so the
        // distance between the two places the command line within the body.
        let load = u64_at(&bytes, preamble_start + PRE_BODY_LOAD)?;
        let stub = u64_at(&bytes, preamble_start + PRE_BOOTLOADER)?;
        let config = stub
            .checked_sub(load)
            .and_then(|stub| usize::try_from(stub).ok())
            .and_then(|stub| stub.checked_sub(PARAMS_BYTES + CONFIG_BYTES))
            .and_then(|start| body.start.checked_add(start))
            .and_then(|start| Some(start..start.checked_add(CONFIG_BYTES)?))
            .filter(|config| config.end <= body.end)
            .ok_or_else(|| {
                malformed(format!(
                    "its bootloader stub at {stub:#x} leaves no command-line area in a body \
                     of {body_len} bytes loaded at {load:#x}"
                ))
            })?;

        let partition = KernelPartition {
            bytes,
            algorithm,
            data_key,
            body,
            config,
            body_signature,
            preamble_signed,
            preamble_signature,
        };
        partition.verify()?;
        Ok(partition)
    }

    /// The kernel command line, read up to its terminating NUL.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`] when the command-line area has no terminator or is not UTF-8.
    pub fn cmdline(&self) -> Result<&str, Error> {
        let area = &self.bytes[self.config.clone()];
        let end = area
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| malformed("its command line is not NUL-terminated"))?;
        std::str::from_utf8(&area[..end]).map_err(|_| malformed("its command line is not UTF-8"))
    }

    /// The signed body: the kernel, then the command line, the parameters and the
    /// bootloader stub.
    ///
    /// On an ARM board the kernel is a flattened image tree, so the body starts with one.
    /// The image tree's descriptions often state the kernel's version.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        &self.bytes[self.body.clone()]
    }

    /// Replace the command line with `cmdline`, then sign the body and the preamble again
    /// with `key` and verify both.
    ///
    /// The verification uses the keyblock's data key, not `key`, so it proves the
    /// firmware's own check passes. The keyblock and every byte outside the command-line
    /// area and the two signatures are left as they were. On an error the partition is
    /// unchanged.
    ///
    /// # Errors
    ///
    /// - [`Error::WrongKey`] when `key` is not the key the partition was signed with.
    /// - [`Error::Cmdline`] when `cmdline` contains a NUL, or is longer than
    ///   [`MAX_CMDLINE`].
    /// - [`Error::Key`] when the key cannot sign.
    pub fn resign(&mut self, cmdline: &str, key: &SigningKey) -> Result<(), Error> {
        if key.algorithm != self.algorithm || key.key.to_public_key() != self.data_key {
            return Err(Error::WrongKey);
        }
        if cmdline.contains('\0') {
            return Err(Error::Cmdline {
                detail: "the new command line contains a NUL byte".into(),
            });
        }
        if cmdline.len() > MAX_CMDLINE {
            return Err(Error::Cmdline {
                detail: format!(
                    "the new command line is {} bytes, and the command-line area has room \
                     for {MAX_CMDLINE}",
                    cmdline.len()
                ),
            });
        }

        self.replace_cmdline(cmdline, key)
    }

    /// Write `cmdline` and both signatures in place, or put back every byte they replace.
    ///
    /// Those are the only bytes written. A partition is several megabytes, nearly all of
    /// it the kernel, so what is kept to undo the change is these three regions.
    fn replace_cmdline(&mut self, cmdline: &str, key: &SigningKey) -> Result<(), Error> {
        let kept = [
            self.config.clone(),
            self.body_signature.clone(),
            self.preamble_signature.clone(),
        ]
        .map(|region| (region.clone(), self.bytes[region].to_vec()));
        let done = self.write_cmdline(cmdline, key);
        if done.is_err() {
            for (region, bytes) in kept {
                self.bytes[region].copy_from_slice(&bytes);
            }
        }
        done
    }

    /// Write `cmdline`, then sign the body and the preamble, checking each signature
    /// against the data key before it is stored.
    fn write_cmdline(&mut self, cmdline: &str, key: &SigningKey) -> Result<(), Error> {
        let area = &mut self.bytes[self.config.clone()];
        area.fill(0);
        area[..cmdline.len()].copy_from_slice(cmdline.as_bytes());
        // The preamble second, because the bytes it covers include the body signature.
        for (signed, stored, region) in self.signatures() {
            let digest = Sha256::digest(&self.bytes[signed]);
            let signature = key.sign(&digest)?;
            self.check(&digest, &signature, region)?;
            self.bytes[stored].copy_from_slice(&signature);
        }
        Ok(())
    }

    /// The partition's bytes, as many as were [parsed](Self::parse).
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// The two signatures in the order they are made: the bytes each covers, where it is
    /// stored, and what it signs.
    fn signatures(&self) -> [(Range<usize>, Range<usize>, Region); 2] {
        [
            (self.body.clone(), self.body_signature.clone(), Region::Body),
            (
                self.preamble_signed.clone(),
                self.preamble_signature.clone(),
                Region::Preamble,
            ),
        ]
    }

    /// Verify the body signature, then the preamble signature, against the data key.
    fn verify(&self) -> Result<(), Error> {
        for (signed, stored, region) in self.signatures() {
            let digest = Sha256::digest(&self.bytes[signed]);
            self.check(&digest, &self.bytes[stored], region)?;
        }
        Ok(())
    }

    /// Check one signature over a SHA-256 `digest` against the data key.
    fn check(&self, digest: &[u8], signature: &[u8], region: Region) -> Result<(), Error> {
        self.data_key
            .verify(pkcs1v15_sha256(), digest, signature)
            .map_err(|_| Error::BadSignature(region))
    }
}

impl fmt::Debug for KernelPartition {
    /// The layout and the command line, without the kernel's own bytes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelPartition")
            .field("len", &self.bytes.len())
            .field("algorithm", &self.algorithm)
            .field("body", &self.body)
            .field("cmdline", &self.cmdline())
            .finish_non_exhaustive()
    }
}

/// A kernel data key's private half, read from a `.vbprivk` file.
pub struct SigningKey {
    /// The vboot algorithm id the file declares.
    algorithm: u64,
    /// The RSA key itself.
    key: PrivateKey,
}

impl SigningKey {
    /// Read a `.vbprivk` file: the vboot algorithm id as a little-endian u64, then the
    /// RSA private key in PKCS#1 DER.
    ///
    /// # Errors
    ///
    /// [`Error::Key`] when the file is shorter than its header or its key does not decode.
    pub fn from_vbprivk(bytes: &[u8]) -> Result<Self, Error> {
        let (algorithm, der) = bytes.split_first_chunk().ok_or_else(|| Error::Key {
            detail: "the signing key is shorter than its header".into(),
        })?;
        let algorithm = u64::from_le_bytes(*algorithm);
        let key = PrivateKey::from_pkcs1_der(der).map_err(|e| Error::Key {
            detail: format!("the signing key does not decode as an RSA key: {e}"),
        })?;
        Ok(SigningKey { algorithm, key })
    }

    /// Sign a SHA-256 `digest` with RSASSA-PKCS1-v1_5. The signature is as long as the
    /// modulus.
    fn sign(&self, digest: &[u8]) -> Result<Vec<u8>, Error> {
        self.key
            .sign(pkcs1v15_sha256(), digest)
            .map_err(|e| Error::Key {
                detail: format!("signing failed: {e}"),
            })
    }
}

impl fmt::Debug for SigningKey {
    /// The algorithm alone, so that a log never contains the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey")
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

/// Decode a vboot packed RSA public key, `bits` long.
///
/// The key data is a word count, the Montgomery constant `-1/n[0] mod 2^32`, the modulus
/// as that many little-endian 32-bit words, then `R^2 mod n` in the same form. Only the
/// modulus is needed here, because the exponent is fixed.
fn packed_public_key(data: &[u8], bits: usize) -> Result<PublicKey, Error> {
    let words = usize::try_from(u32_at(data, 0)?).unwrap_or(usize::MAX);
    if words.checked_mul(32) != Some(bits) {
        return Err(malformed(format!(
            "its data key holds {words} modulus words, and its algorithm names a {bits}-bit \
             modulus"
        )));
    }
    let modulus = within(data, span(8, words * 4)?, "the data key's modulus")?;
    // A public key's modulus is public, so the variable-time decoding is the right one.
    PublicKey::new_with_size_limits(
        BoxedUint::from_le_slice_vartime(modulus),
        BoxedUint::from(PUBLIC_EXPONENT),
        MIN_MODULUS_BITS..=MAX_MODULUS_BITS,
    )
    .map_err(|e| malformed(format!("its data key is not a usable RSA key: {e}")))
}

/// Check the keyblock against the SHA-512 checksum it contains.
///
/// `read` is the end of the last byte read from the keyblock, which is the data key's end.
/// The checksum must cover the header and everything up to there.
fn verify_keyblock_checksum(keyblock: &[u8], read: usize) -> Result<(), Error> {
    let start = KB_HASH
        .checked_add(usize_at(keyblock, KB_HASH)?)
        .ok_or_else(|| malformed("its keyblock checksum's offset overflows"))?;
    let size = usize_at(keyblock, KB_HASH + 8)?;
    let covered = usize_at(keyblock, KB_HASH + 16)?;
    if size != Sha512::output_size() {
        return Err(malformed(format!(
            "its keyblock checksum is {size} bytes, and a SHA-512 digest is {}",
            Sha512::output_size()
        )));
    }
    let stored = within(keyblock, span(start, size)?, "the keyblock checksum")?;
    let needed = read.max(KB_HEADER);
    if covered < needed {
        return Err(malformed(format!(
            "its keyblock checksum covers {covered} bytes, and the header and data key are \
             {needed}"
        )));
    }
    let data = within(keyblock, 0..covered, "the checksummed part of the keyblock")?;
    if Sha512::digest(data)[..] != *stored {
        return Err(Error::KeyblockChecksum);
    }
    Ok(())
}

/// Read a signature header at `at`: the signature's own range and the length of the data
/// it signs. The signature must lie inside `container` and be `len` bytes, the modulus
/// size.
fn signature_at(
    bytes: &[u8],
    at: usize,
    container: &Range<usize>,
    len: usize,
) -> Result<(Range<usize>, usize), Error> {
    let start = at
        .checked_add(usize_at(bytes, at)?)
        .ok_or_else(|| malformed("a signature offset overflows"))?;
    let size = usize_at(bytes, at + 8)?;
    let signed = usize_at(bytes, at + 16)?;
    if size != len {
        return Err(malformed(format!(
            "a signature is {size} bytes, and its key's signatures are {len}"
        )));
    }
    let range = span(start, size)?;
    if range.start < container.start || range.end > container.end {
        return Err(malformed("a signature lies outside the preamble"));
    }
    Ok((range, signed))
}

/// `start..start + len`, refusing an overflow.
fn span(start: usize, len: usize) -> Result<Range<usize>, Error> {
    start
        .checked_add(len)
        .map(|end| start..end)
        .ok_or_else(|| malformed("a field's length overflows"))
}

/// `bytes[range]`, or an error naming `what` when the range runs past the end.
fn within<'a>(bytes: &'a [u8], range: Range<usize>, what: &str) -> Result<&'a [u8], Error> {
    bytes.get(range).ok_or_else(|| {
        malformed(format!(
            "{what} runs past the end of the {}-byte partition",
            bytes.len()
        ))
    })
}

/// Whether two ranges share a byte.
fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// The little-endian u64 at `at`.
fn u64_at(bytes: &[u8], at: usize) -> Result<u64, Error> {
    let field = within(bytes, span(at, 8)?, "a header field")?;
    Ok(u64::from_le_bytes(field.try_into().expect("eight bytes")))
}

/// The little-endian u32 at `at`.
fn u32_at(bytes: &[u8], at: usize) -> Result<u32, Error> {
    let field = within(bytes, span(at, 4)?, "a header field")?;
    Ok(u32::from_le_bytes(field.try_into().expect("four bytes")))
}

/// The little-endian u64 at `at`, as a size or an offset in this address space.
fn usize_at(bytes: &[u8], at: usize) -> Result<usize, Error> {
    usize::try_from(u64_at(bytes, at)?).map_err(|_| malformed("a size field overflows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in kernel packed and signed by `futility` with the developer data key.
    const SIGNED: &[u8] = include_bytes!("../testdata/signed.kpart");
    /// [`SIGNED`] repacked by `futility` with only its command line changed.
    const RESIGNED: &[u8] = include_bytes!("../testdata/resigned.kpart");
    /// The vboot developer kernel data key, which signed both partitions.
    const DATA_KEY: &[u8] = include_bytes!("../testdata/kernel_data_key.vbprivk");
    /// A different published developer key, which signed neither.
    const OTHER_KEY: &[u8] = include_bytes!("../testdata/kernel_subkey.vbprivk");

    const SIGNED_CMDLINE: &str = "kern_guid=%U console=tty1 rootwait ro loglevel=4 \
                                  root=PARTUUID=0a6f3e5c-2b1d-4c8e-9f70-1a2b3c4d5e6f";
    const RESIGNED_CMDLINE: &str = "kern_guid=%U console=tty1 rootwait ro loglevel=4 \
                                    root=PARTUUID=7d2c9b4e-5f61-4a83-b0c2-d3e4f5a6b7c8";

    fn key() -> SigningKey {
        SigningKey::from_vbprivk(DATA_KEY).unwrap()
    }

    #[test]
    fn a_partition_futility_signed_parses_and_verifies() {
        let part = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        assert_eq!(part.cmdline().unwrap(), SIGNED_CMDLINE);
        // The layout futility writes at its default padding: 64 KiB of header, then a
        // body whose command line sits 8 KiB below the end of the stub's page.
        assert_eq!(part.body.start, 0x10000);
        assert_eq!(part.config.start - part.body.start, 0x2000);
    }

    #[test]
    fn the_body_starts_with_the_kernel_that_was_packed() {
        let part = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        // The stand-in kernel's bytes, as `testdata/README.md` defines them.
        let kernel: Vec<u8> = (0..6000u32).map(|i| (i * 7 + 3) as u8).collect();
        assert!(part.body().starts_with(&kernel));
    }

    /// Signatures are deterministic, so signing the same contents with the same key must
    /// reproduce futility's bytes exactly. That pins the digest, the padding, and where
    /// each signature is placed.
    #[test]
    fn re_signing_an_unchanged_command_line_reproduces_futilitys_bytes() {
        let mut part = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        part.resign(SIGNED_CMDLINE, &key()).unwrap();
        assert!(part.into_bytes() == SIGNED);
    }

    #[test]
    fn re_signing_a_new_command_line_matches_futilitys_repack() {
        let mut part = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        part.resign(RESIGNED_CMDLINE, &key()).unwrap();
        assert_eq!(part.cmdline().unwrap(), RESIGNED_CMDLINE);
        let bytes = part.into_bytes();
        assert!(
            bytes == RESIGNED,
            "the re-signed partition differs from futility's"
        );
        // And the result reads back as a partition in its own right.
        KernelPartition::parse(bytes).unwrap();
    }

    #[test]
    fn a_partition_changed_after_signing_does_not_parse() {
        // One byte of the kernel blob, which the body signature covers.
        let mut body = SIGNED.to_vec();
        body[0x10000 + 100] ^= 1;
        assert!(matches!(
            KernelPartition::parse(body),
            Err(Error::BadSignature(Region::Body))
        ));
        // One byte of the preamble header, which the preamble signature covers.
        let mut header = SIGNED.to_vec();
        header[0x4b8 + 40] ^= 1;
        assert!(matches!(
            KernelPartition::parse(header),
            Err(Error::BadSignature(Region::Preamble))
        ));
    }

    #[test]
    fn a_key_that_did_not_sign_the_kernel_is_refused_and_changes_nothing() {
        let mut part = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        let other = SigningKey::from_vbprivk(OTHER_KEY).unwrap();
        assert!(matches!(
            part.resign(RESIGNED_CMDLINE, &other),
            Err(Error::WrongKey)
        ));
        assert!(part.into_bytes() == SIGNED);
    }

    /// A signature the data key does not verify is not stored, and the command line that
    /// was written before it is put back.
    #[test]
    fn a_signature_that_does_not_verify_changes_nothing() {
        let mut part = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        let other = SigningKey::from_vbprivk(OTHER_KEY).unwrap();
        // Past the check of the key, which refuses this first.
        assert!(matches!(
            part.replace_cmdline(RESIGNED_CMDLINE, &other),
            Err(Error::BadSignature(Region::Body) | Error::Key { .. })
        ));
        assert!(part.into_bytes() == SIGNED);
    }

    #[test]
    fn a_whole_slot_parses_and_keeps_what_follows_the_kernel() {
        let mut slot = SIGNED.to_vec();
        slot.resize(SIGNED.len() + 0x4000, 0xA5);
        let mut part = KernelPartition::parse(slot).unwrap();
        part.resign(RESIGNED_CMDLINE, &key()).unwrap();
        let bytes = part.into_bytes();
        assert!(bytes[..SIGNED.len()] == *RESIGNED);
        assert!(bytes[SIGNED.len()..].iter().all(|&b| b == 0xA5));
    }

    /// The two addresses place the command line, so a stub address near the top of the
    /// address space asks for one past the end of memory.
    #[test]
    fn a_bootloader_address_that_overflows_is_an_error() {
        let mut bytes = SIGNED.to_vec();
        let preamble = 0x4b8;
        bytes[preamble + PRE_BODY_LOAD..][..8].fill(0);
        bytes[preamble + PRE_BOOTLOADER..][..8].fill(0xFF);
        assert!(matches!(
            KernelPartition::parse(bytes),
            Err(Error::Malformed { .. })
        ));
    }

    /// Every header byte, damaged three ways. The keyblock's own signature is not checked
    /// here, so damage to that alone still parses. Nothing else does, and none panics.
    #[test]
    fn a_damaged_header_is_refused_and_never_panics() {
        let keyblock_signature = 672 + 24..672 + 24 + 512;
        let preamble_end = 0x4b8 + PRE_HEADER;
        for at in 0..preamble_end {
            for value in [0x00, 0x7F, 0xFF] {
                let mut bytes = SIGNED.to_vec();
                if bytes[at] == value {
                    continue;
                }
                bytes[at] = value;
                assert_eq!(
                    KernelPartition::parse(bytes).is_ok(),
                    keyblock_signature.contains(&at),
                    "byte {at} set to {value:#x}"
                );
            }
        }
    }

    /// `bytes` with the keyblock's checksum computed again over what it covers, so that a
    /// test reaches the check behind it.
    fn with_checksum(mut bytes: Vec<u8>) -> Vec<u8> {
        let start = KB_HASH + usize_at(&bytes, KB_HASH).unwrap();
        let covered = usize_at(&bytes, KB_HASH + 16).unwrap();
        let digest = Sha512::digest(&bytes[..covered]);
        bytes[start..start + digest.len()].copy_from_slice(&digest);
        bytes
    }

    #[test]
    fn a_damaged_keyblock_is_refused_by_its_checksum() {
        // The keyblock's flags, which nothing here reads and only the checksum covers.
        let mut bytes = SIGNED.to_vec();
        bytes[72] ^= 1;
        assert_eq!(
            KernelPartition::parse(bytes.clone()).unwrap_err(),
            Error::KeyblockChecksum
        );
        KernelPartition::parse(with_checksum(bytes)).unwrap();
    }

    /// A checksum over fewer bytes than were read vouches for less than it seems to, even
    /// when it matches what it covers.
    #[test]
    fn a_keyblock_checksum_must_cover_the_header_and_the_data_key() {
        for covered in [0u64, 48, KB_HEADER as u64, 631] {
            let mut bytes = SIGNED.to_vec();
            bytes[KB_HASH + 16..][..8].copy_from_slice(&covered.to_le_bytes());
            let err = KernelPartition::parse(with_checksum(bytes)).unwrap_err();
            assert!(
                matches!(&err, Error::Malformed { detail } if detail.contains("checksum covers")),
                "{covered}: {err}"
            );
        }
    }

    /// The same for the preamble, signed again by the right key over too few bytes: it
    /// verifies, and leaves fields that were read outside the signature.
    #[test]
    fn a_preamble_signature_must_cover_every_field_read() {
        let preamble = 0x4b8;
        let shortened = |covered: usize| {
            let mut bytes = SIGNED.to_vec();
            bytes[preamble + PRE_SIGNATURE + 16..][..8]
                .copy_from_slice(&(covered as u64).to_le_bytes());
            let signature = key()
                .sign(&Sha256::digest(&bytes[preamble..preamble + covered]))
                .unwrap();
            let start = preamble + PRE_SIGNATURE + usize_at(SIGNED, preamble + 8).unwrap();
            bytes[start..start + signature.len()].copy_from_slice(&signature);
            KernelPartition::parse(bytes)
        };
        // Everything futility signs.
        shortened(372).unwrap();
        // Part of the header, then the header without the body signature it refers to.
        for (covered, why) in [
            (PRE_HEADER - 1, "header"),
            (PRE_HEADER, "body signature"),
            (371, "body signature"),
        ] {
            let err = shortened(covered).unwrap_err();
            assert!(
                matches!(&err, Error::Malformed { detail } if detail.contains(why)),
                "{covered}: {err}"
            );
        }
    }

    #[test]
    fn a_signing_key_is_not_printed() {
        assert_eq!(format!("{:?}", key()), "SigningKey { algorithm: 4, .. }");
    }

    #[test]
    fn a_command_line_that_does_not_fit_or_holds_a_nul_is_refused() {
        let mut part = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        assert!(part.resign(&"x".repeat(CONFIG_BYTES), &key()).is_err());
        assert!(part.resign("root=/dev/sda\0x", &key()).is_err());
        // The longest line that fits leaves room for its terminator.
        part.resign(&"x".repeat(MAX_CMDLINE), &key()).unwrap();
        assert_eq!(part.cmdline().unwrap().len(), MAX_CMDLINE);
    }

    #[test]
    fn input_that_is_not_a_whole_signed_partition_is_refused() {
        // An empty slot, and something that is not a kernel.
        for unsigned in [vec![0; 0x1000], b"\x1f\x8bnot a keyblock".to_vec(), vec![]] {
            assert_eq!(
                KernelPartition::parse(unsigned).unwrap_err(),
                Error::NotSigned
            );
        }
        assert!(KernelPartition::parse(SIGNED[..100].to_vec()).is_err());
        assert!(KernelPartition::parse(SIGNED[..0x10000].to_vec()).is_err());
        for truncated in [&DATA_KEY[..4], &DATA_KEY[..200]] {
            assert!(matches!(
                SigningKey::from_vbprivk(truncated),
                Err(Error::Key { .. })
            ));
        }
    }
}
