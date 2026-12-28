# cros-kpart

`cros-kpart` reads and writes the ChromeOS kernel partition: the format in which a
Chromebook's firmware finds, chooses and checks a kernel.

It covers two things:

- **The slot.** A kernel partition is an ordinary GPT entry with a type GUID of its own. Its
  attribute bits say how much the firmware prefers it, how many boot attempts it has left,
  and whether it is known to work. The crate packs and unpacks those bits, and gives the
  order the firmware tries a disk's slots in.
- **The kernel.** The partition contains a kernel signed for verified boot. The crate
  parses it, verifies its checksum and signatures, reads its command line, and signs it again under a new
  one.

It takes bytes and returns bytes. It opens no files, runs no tools, and links no C code. It
does not read partition tables, build kernel images or make keys.

## Example

```rust
use cros_kpart::{boot_order, SlotAttributes};

let a = SlotAttributes::from_word(0x015A_0000_0000_0000);
assert_eq!((a.priority(), a.tries(), a.successful()), (10, 5, true));

// An upgrade writes the other slot and gives it one attempt at a higher priority.
let b = SlotAttributes::new(11, 1, false)?;
assert_eq!(boot_order(&[a, b]), [1, 0]);
# Ok::<(), cros_kpart::AttributeError>(())
```
