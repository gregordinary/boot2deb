//! The on-disk contract of the rootfs filesystem, as the formatter reports it.

use serde::{Deserialize, Serialize};

/// The rootfs filesystem's on-disk contract. That is the format policy it was written
/// to, plus what that policy lays out at a fixed reference size. It also covers the
/// geometry this image's own size realized.
///
/// Every other pin in this manifest says which sources went in. This one says what
/// shape they were written into, and it is the only such determinant that moves
/// independently of the lock.
///
/// The format options are builder constants chosen by the image stage, rather than
/// values resolved from config. A formatter whose baseline set gains a feature therefore
/// relays a different on-disk layout for an unchanged lock. Recording what the format
/// *resolved* makes that a visible difference between two builds rather than a silent
/// one.
///
/// # Three records, because three things move for three reasons
///
/// - [`policy_pin`](Self::policy_pin) is the **intent**: every option by name. It moves
///   when an option is renamed, re-defaulted, or set differently here. It is identical
///   across every image built from these constants. An empty diff between two images'
///   policy pins therefore means they were built to the same contract.
/// - [`reference_geometry_pin`](Self::reference_geometry_pin) is what that policy
///   **lays out**, planned at one size chosen once. It closes the gap the policy pin
///   cannot: a change to the *formula* behind an option whose name did not change.
///   `grow max` reads the same before and after a change to what `Max` reserves, and
///   the blocks it reserves do not.
/// - [`geometry`](Self::geometry) is the **outcome for this image**, which depends on
///   the image's size as well. A larger partition moves every number in it with both
///   pins unchanged, and that is correct rather than drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemProvenance {
    /// The filesystem type (`ext4`).
    pub kind: String,
    /// The formatter's own policy pin document, verbatim. It is the whole format
    /// contract. That is the feature set, plus every option that is a property of *how*
    /// images are built rather than of which image this is.
    ///
    /// Recorded whole rather than rewritten field by field. The
    /// formatter builds it by destructuring its own options exhaustively, so an option
    /// it gains appears here without this crate being changed. A record assembled here
    /// would keep compiling and silently stop covering it.
    ///
    /// It is the whole policy rather than the feature set alone, because the feature set
    /// decides only five of the values that shape an image. Six more move bytes too:
    ///
    /// - The grow reservation and the inode ratio.
    /// - The reserved share and the error behavior.
    /// - The journal size, and the two directory-hash choices.
    ///
    /// The error behavior is the sharp case. It affects neither the feature words nor
    /// the geometry, and so appears in no other record here.
    ///
    /// Self-describing and versioned by its own first line, so it is readable without
    /// this documentation. A reader can also tell one revision of the format from
    /// another.
    ///
    /// **Nothing image-specific is in it**, meaning no UUID, timestamp, label or block
    /// count. Those are the formatter's separate identity pin, which is not recorded.
    /// Every field of it is a superblock field readable back off the image. Recording it
    /// would make every image's record differ for a reason that is not drift.
    pub policy_pin: String,
    /// The formatter's own geometry pin document for this policy planned at a **fixed
    /// reference size**, verbatim.
    ///
    /// Not the geometry of the image beside it, which is [`geometry`](Self::geometry).
    /// The reference size is a constant the image stage chose once and does not
    /// move, which is exactly what makes this comparable across builds.
    ///
    /// Two images of different sizes have the same reference geometry pin unless the
    /// *formula* behind an option changed. That is the class of change a by-name policy
    /// pin cannot see.
    ///
    /// It is a function of the policy options and the reference size alone, so it says
    /// nothing about the rootfs that went in.
    pub reference_geometry_pin: String,
    /// The geometry the format realized for this image's own size.
    pub geometry: FilesystemGeometry,
}

/// The geometry a format realized: what the formatter reports having written, in
/// filesystem blocks.
///
/// Every scalar the formatter's layout contains, projected mechanically. Two of its
/// values are deliberately absent. One is the feature set, which
/// [`FilesystemProvenance::policy_pin`] states in full. The other is the per-group
/// table, which grows with the image to thousands of rows. It is derivable from the
/// scalars here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemGeometry {
    /// Block size in bytes, the unit every other count here is in.
    pub block_size: u32,
    /// Total blocks in the filesystem, so `block_size * total_blocks` is its size.
    pub total_blocks: u64,
    /// Total inodes, the limit on the file count the image can ever hold. Fixed at
    /// format time for every block group the image starts with. An image that grows
    /// therefore gains inodes only in the groups the growth adds.
    pub total_inodes: u32,
    /// Blocks per block group.
    pub blocks_per_group: u32,
    /// Inodes per block group.
    pub inodes_per_group: u32,
    /// Number of block groups.
    pub group_count: u32,
    /// The first block the filesystem's own data occupies (0 at a 4096-byte block,
    /// where the superblock's 1024-byte offset falls inside block 0).
    pub first_data_block: u32,
    /// Block groups per flex group, which is how far apart the allocator spreads metadata.
    pub flex_bg_size: u32,
    /// Blocks the group-descriptor table occupies.
    pub gdt_blocks: u32,
    /// Blocks held in reserve for the group-descriptor table to grow into. This is the
    /// online-resize headroom. An image can grow in place only until the table needs a
    /// block past these. Relocating the table is what an in-place grow cannot do.
    pub reserved_gdt_blocks: u32,
    /// Blocks one group's inode table occupies.
    pub inode_table_blocks: u32,
    /// Blocks held back for the super-user, from the reserved-block ratio.
    pub reserved_blocks: u64,
    /// The largest block count this filesystem can be grown to in place, which is what
    /// [`reserved_gdt_blocks`](Self::reserved_gdt_blocks) provides. First boot resizes the
    /// root onto the whole of whatever disk it is written to. An image whose limit fell
    /// below that disk would therefore come up at its built size and stay there.
    pub max_grow_blocks: u64,
}
