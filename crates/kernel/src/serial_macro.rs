use core::fmt::{self, Write};

use crate::{
    sync::{lazy::Lazy, spinlock::SpinLock},
    drivers::serial::{COM1, SerialPort},
};

pub static COM1_PORT: Lazy<SpinLock<SerialPort>> = Lazy::new(|| {
    let mut port = SerialPort::new(COM1);
    unsafe {
        port.init();
    }
    SpinLock::new(port)
});

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let mut port = COM1_PORT.lock();
    // Forward to COM1 and capture into the /dev/kmsg ring.
    let _ = crate::fs::kmsg::CaptureWriter(&mut *port).write_fmt(args);
}

/// Compile-time flag: true when the `quiet` Cargo feature is enabled.
/// All `print!`/`println!` output is suppressed when this is true.
pub const QUIET: bool = cfg!(feature = "quiet");

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        if !$crate::serial_macro::QUIET {
            $crate::serial_macro::_print(format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}
