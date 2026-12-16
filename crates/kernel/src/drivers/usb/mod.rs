//! USB support — host controller drivers and class drivers.
//!
//! xHCI host controller (`xhci`): HID boot-protocol keyboard/mouse/tablet,
//! mass storage (`msc`), USB audio (`uaudio`) and USB video (`uvc`) over
//! control, interrupt, bulk and isochronous endpoints.
//!
//! ponytail: polled event ring (no MSI/MSI-X required), port detect at init
//! plus deferred hotplug. Add descriptor-driven HID parsing, hub support and
//! MSI when a consumer needs them.

pub mod msc;
pub mod uaudio;
pub mod uvc;
pub mod xhci;
