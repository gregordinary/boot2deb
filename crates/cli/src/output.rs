//! Printing to a reader that can go away, as in `boot2deb list-recipes | head -1`.
//!
//! The standard `println!` panics when the pipe it writes to is closed. The macros here
//! take its place in the whole crate, since [`main`](crate) declares this module first.
//! They drop what nobody reads, and the command finishes its work. Ending the process
//! instead would leave a build's compilers running, and temporary files behind.
//!
//! In unit tests the standard macros stay in use, because the test harness captures them.

use std::fmt::Arguments;
use std::io::{ErrorKind, Write};

/// Write `text` to `stream`, which a failure message calls `name`. A closed pipe is
/// ignored.
///
/// # Panics
///
/// Any other failure, such as a full disk under a redirected file. The standard macros do
/// the same, and output cut short there has to be noticed.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn emit(mut stream: impl Write, name: &str, text: Arguments) {
    match stream.write_fmt(text) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => {
            panic!("failed printing to {name}: {e}")
        }
        _ => {}
    }
}

#[cfg(not(test))]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::output::emit(std::io::stdout().lock(), "stdout", format_args!($($arg)*))
    };
}

#[cfg(not(test))]
macro_rules! println {
    () => { print!("\n") };
    ($($arg:tt)*) => { print!("{}\n", format_args!($($arg)*)) };
}

#[cfg(not(test))]
macro_rules! eprintln {
    () => { $crate::output::emit(std::io::stderr().lock(), "stderr", format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::output::emit(
            std::io::stderr().lock(),
            "stderr",
            format_args!("{}\n", format_args!($($arg)*)),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Failing(ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_pipe_is_quiet() {
        emit(Failing(ErrorKind::BrokenPipe), "stdout", format_args!("x"));
    }

    #[test]
    #[should_panic(expected = "failed printing to stdout")]
    fn a_full_disk_is_not() {
        emit(Failing(ErrorKind::StorageFull), "stdout", format_args!("x"));
    }
}
