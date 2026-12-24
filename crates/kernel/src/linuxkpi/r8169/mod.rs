//! Rust-side glue for the vendored Linux r8169 driver
//! (`linux-src/`): registration entry points and PCI/IRQ integration.
//!
//! The driver itself is the unmodified upstream source under
//! `linux-src/` (see `README.md` in this directory for provenance and
//! the never-edit rule). It is meant to be compiled by the kernel build
//! script against the headers in `include/`, which layer on top of the
//! canonical DragOS KPI headers, exactly like the e1000 port in
//! `../e1000/`. This file contains no driver logic: it only connects
//! the C driver to DragOS boot.
//!
//! # Feature gate
//!
//! This module is compiled only under the `oracle-r8169` feature, the
//! r8169 counterpart of `oracle-net` (the feature that gates the e1000
//! port). The inner `#![cfg]` below makes the module empty when the
//! feature is absent, so declaring it in `linuxkpi/mod.rs` is inert
//! until both the feature and the build step exist. M1 adds neither:
//! no build integration, no PCI dispatch, no IRQ routing.
//!
//! # M2 plan (not implemented here)
//!
//! Mirror `../e1000/mod.rs`:
//! - `register()`/`unregister()` call the `module_init`/`module_exit`
//!   wrappers generated for the driver;
//! - `present()` probes Realtek PCI ids (the host NIC is `10ec:8168`),
//!   with the KPI driver claiming the function before any in-tree Rust
//!   driver resets it;
//! - `open()`/`route_irq()` bring the netdev up and route its INTx line
//!   to the KPI IDT vector pool, as the e1000 glue does.
//!
//! The compile step comes first (see `artifacts/r8169-kpi/M1-SKELETON.md`).

#![cfg(feature = "oracle-r8169")]

/// Realtek PCI vendor id (`10ec`), the vendor of every device the
/// vendored driver's PCI table binds.
pub const REALTEK_VENDOR_ID: u16 = 0x10ec;
