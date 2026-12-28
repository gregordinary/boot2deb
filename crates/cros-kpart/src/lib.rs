//! The ChromeOS kernel partition: how a Chromebook's firmware finds, chooses and checks a
//! kernel.
//!
//! The firmware has no bootloader at a fixed offset. It looks through a disk's GPT for
//! entries of one type, [`KERNEL_TYPE_GUID`]. The attribute bits of each entry say whether
//! and when to try it, which is [`SlotAttributes`] and [`boot_order`]. The partition
//! itself contains a signed kernel, which is [`KernelPartition`].
//!
//! The crate is pure: bytes in, bytes out. It opens no files and runs no tools. A caller
//! reads the partition table with whatever GPT library it has, and passes the attribute
//! word and the partition's bytes here.
//!
//! Every parser accepts any input. Damaged or hostile bytes give an [`Error`]. They do not
//! panic, and they cannot make the parser allocate more than the input's own size.
#![warn(missing_docs)]
#![warn(missing_debug_implementations)]
#![warn(rustdoc::broken_intra_doc_links)]

mod error;
mod kernel;
mod slot;

pub use error::{AttributeError, Error, Region};
pub use kernel::{KernelPartition, SigningKey, KEYBLOCK_MAGIC, MAX_CMDLINE};
pub use slot::{boot_order, SlotAttributes, KERNEL_TYPE_GUID};

// The README's example is compiled and run as a doc test.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
