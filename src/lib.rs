#![no_std]
#![deny(missing_docs)]
//! Safe zero-initialized PSRAM statics for the Teensy 4.1.
//!
//! # Getting Started
//!
//! Add `teensy4-psram` to your application's `Cargo.toml`, selecting the
//! feature that matches your hardware:
//!
//! ```toml
//! [dependencies]
//! teensy4-psram = { version = "0.1", features = ["size-8mb"] }
//! # Use "size-16mb" if you have two PSRAM chips soldered.
//! ```
//!
//! You must also patch `imxrt-ral` to the same revision used by the BSP:
//!
//! ```toml
//! [patch.crates-io.imxrt-ral]
//! git = "https://github.com/imxrt-rs/imxrt-ral"
//! ```
//!
//! # Usage
//!
//! Declare PSRAM-backed statics with [`psram_bss!`], initialize the hardware
//! with [`initialize_psram`], then call `.take(token)` to get a one-shot
//! `&'static mut T` reference. The memory is guaranteed zeroed before the
//! token is issued.
//!
//! ```no_run
//! use teensy4_psram::{psram_bss, initialize_psram};
//!
//! psram_bss! {
//!     static BUFFER: [u8; 1024];
//! }
//!
//! # fn example(flexspi2: imxrt_ral::flexspi::FLEXSPI2, iomuxc: &mut imxrt_ral::iomuxc::IOMUXC) {
//! let token = initialize_psram(flexspi2, iomuxc, Default::default())
//!     .expect("PSRAM not detected");
//!
//! let buf: &'static mut [u8; 1024] = BUFFER.take(token).unwrap();
//! buf[0] = 42;
//! # }
//! ```
//!
//! # Zero-validity
//!
//! All types used with [`psram_bss!`] must be valid when every byte is `0x00`.
//! This is true for primitive integer and float types, arrays of such types,
//! and `#[repr(C)]` structs whose fields are all zero-valid. Types like
//! `NonZeroU32`, `&T`, or `fn()` pointers are **not** zero-valid and must
//! not be used.
//!
//! # DMA and cache coherency
//!
//! Enabling `PsramConfig::ahb_cacheable` allows the Cortex-M7 D-cache and
//! hardware prefetcher to cache PSRAM reads. When using PSRAM buffers with
//! DMA, cache maintenance is the caller's responsibility:
//!
//! - Invalidate cache lines before reading DMA-filled buffers.
//! - Flush (clean) cache lines before DMA reads them.

#[cfg(not(any(feature = "size-8mb", feature = "size-16mb")))]
compile_error!(
    "teensy4-psram requires a size feature. \
     Add `features = [\"size-8mb\"]` or `features = [\"size-16mb\"]` \
     to your Cargo.toml dependency on teensy4-psram."
);

#[cfg(all(feature = "size-8mb", feature = "size-16mb"))]
compile_error!(
    "teensy4-psram size features are mutually exclusive. \
     Choose either \"size-8mb\" or \"size-16mb\", not both."
);
