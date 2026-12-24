//! Byte-wide x86 I/O port access, forwarded through `kernel-hal`.
//!
//! The kernel's `arch::x86_64::port::Port` is generic over `PortIO`; the HAL
//! seam only exposes byte port I/O (`inb`/`outb`), which is all the moved
//! drivers use. The API shape (`Port::new`/`read`/`write`) is kept identical
//! so the moved code is unchanged apart from the import path.
use core::marker::PhantomData;

pub trait PortIO: Copy {
    unsafe fn read(port: u16) -> Self;
    unsafe fn write(port: u16, value: Self);
}

impl PortIO for u8 {
    #[inline(always)]
    unsafe fn read(port: u16) -> Self {
        // SAFETY: forwarded from the caller - the port must be safe to read
        // on this machine (kernel_hal::inb contract).
        unsafe { kernel_hal::inb(port) }
    }

    #[inline(always)]
    unsafe fn write(port: u16, value: Self) {
        // SAFETY: forwarded from the caller - the port must be safe to write
        // on this machine (kernel_hal::outb contract).
        unsafe { kernel_hal::outb(port, value) }
    }
}

pub struct Port<T: PortIO> {
    port: u16,
    phantom: PhantomData<T>,
}

impl<T: PortIO> Port<T> {
    pub const fn new(port: u16) -> Self {
        Self {
            port,
            phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub unsafe fn read(&self) -> T {
        // SAFETY: forwarded from the caller.
        unsafe { T::read(self.port) }
    }

    #[inline(always)]
    pub unsafe fn write(&mut self, value: T) {
        // SAFETY: forwarded from the caller.
        unsafe { T::write(self.port, value) }
    }
}
