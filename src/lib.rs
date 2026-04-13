#![cfg_attr(not(test), no_std)]
#![deny(missing_docs)]
//! Safe PSRAM statics for the Teensy 4.1.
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
//! Two macros declare PSRAM-backed statics:
//!
//! - [`psram_bss!`] — zero-initialized, no flash cost. Use for buffers.
//! - [`psram_data!`] — initialized from an expression, stored in flash.
//!   Use for lookup tables or data that must start with specific contents.
//!
//! Initialize the hardware with [`initialize_psram`], then call
//! [`.take(token)`](PsramCell::take) for exclusive mutable access or
//! [`.get(token)`](PsramCell::get) for shared immutable access.
//!
//! ```no_run
//! use teensy4_psram::{psram_bss, psram_data, initialize_psram};
//!
//! psram_bss! {
//!     static BUFFER: [u8; 1024];
//! }
//!
//! psram_data! {
//!     static TABLE: [u16; 4] = [10, 20, 30, 40];
//! }
//!
//! # fn example(
//! #     flexspi2: imxrt_ral::flexspi::FLEXSPI2,
//! #     pins: teensy4_psram::PsramPins,
//! # ) {
//! let token = initialize_psram(flexspi2, pins, Default::default())
//!     .expect("PSRAM not detected");
//!
//! let buf: &'static mut [u8; 1024] = BUFFER.take(token).unwrap();
//! buf[0] = 42;
//!
//! let table: &'static [u16; 4] = TABLE.get(token).unwrap();
//! assert_eq!(table[2], 30);
//! # }
//! ```
//!
//! # Zero-validity
//!
//! All types used with [`psram_bss!`] must implement [`Zeroable`] — i.e.
//! they must be valid when every byte is `0x00`. The macro enforces this
//! at compile time. This is true for primitive integer and float types,
//! arrays of such types, and `#[repr(C)]` structs whose fields are all
//! zero-valid. For custom types, `unsafe impl Zeroable for MyType {}`.
//!
//! Types like `NonZeroU32`, `&T`, or `fn()` pointers are **not**
//! zero-valid and will fail to compile in `psram_bss!`.
//!
//! [`psram_data!`] has no such restriction — the initializer expression
//! is a real Rust value, so the compiler enforces validity directly.
//!
//! # DMA and cache coherency
//!
//! Enabling [`PsramConfig::ahb_cacheable`] allows the Cortex-M7 D-cache and
//! hardware prefetcher to cache PSRAM reads. When using PSRAM buffers with
//! DMA, cache maintenance is the caller's responsibility:
//!
//! - Invalidate cache lines before reading DMA-filled buffers.
//! - Flush (clean) cache lines before DMA reads them.

use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU8, Ordering};
use imxrt_ral as ral;
use teensy4_pins::imxrt_iomuxc;
use teensy4_pins::t41;
use teensy4_pins::{configure, Config, DriveStrength, Hysteresis, PullKeeper, SlewRate, Speed};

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

// ---------------------------------------------------------------------------
//  Zeroable
// ---------------------------------------------------------------------------

/// Marker trait for types that are valid when every byte is `0x00`.
///
/// # Safety
///
/// Implementing this trait asserts that an all-zero byte pattern is a valid
/// value of `Self`. This is true for primitive integer and float types,
/// `bool`, arrays of `Zeroable` types, and `#[repr(C)]` structs whose
/// fields are all zero-valid.
///
/// Types like `NonZeroU32`, `&T`, `fn()`, and `Option<NonZeroU32>` are
/// **not** zero-valid and must not implement this trait.
pub unsafe trait Zeroable {}

unsafe impl Zeroable for u8 {}
unsafe impl Zeroable for u16 {}
unsafe impl Zeroable for u32 {}
unsafe impl Zeroable for u64 {}
unsafe impl Zeroable for u128 {}
unsafe impl Zeroable for usize {}
unsafe impl Zeroable for i8 {}
unsafe impl Zeroable for i16 {}
unsafe impl Zeroable for i32 {}
unsafe impl Zeroable for i64 {}
unsafe impl Zeroable for i128 {}
unsafe impl Zeroable for isize {}
unsafe impl Zeroable for f32 {}
unsafe impl Zeroable for f64 {}
unsafe impl Zeroable for bool {}
unsafe impl Zeroable for () {}
unsafe impl<T: Zeroable, const N: usize> Zeroable for [T; N] {}
unsafe impl<T> Zeroable for MaybeUninit<T> {}

// ---------------------------------------------------------------------------
//  PsramToken
// ---------------------------------------------------------------------------

/// Zero-sized proof that PSRAM has been initialized.
///
/// Returned by [`initialize_psram`] on success. Pass to
/// [`PsramCell::take`] or [`PsramCell::get`] to obtain references to
/// PSRAM-backed statics declared with [`psram_bss!`] or [`psram_data!`].
///
/// `Copy` so the same token can be passed to multiple independent statics.
/// Access safety is enforced per-static via an [`AtomicU8`] flag, not by
/// the token.
#[derive(Clone, Copy, Debug)]
pub struct PsramToken(u8);

impl PsramToken {
    /// Returns the detected PSRAM capacity in megabytes.
    pub fn size_mb(self) -> u8 {
        self.0
    }
}

// ---------------------------------------------------------------------------
//  PsramConfig
// ---------------------------------------------------------------------------

/// AHB bus configuration for the FlexSPI2 PSRAM interface.
///
/// Passed to [`initialize_psram`]. All fields default to `false`.
///
/// # Notes on caching
///
/// Setting [`ahb_cacheable`](Self::ahb_cacheable) instructs the FlexSPI2
/// controller to mark AHB reads as cacheable. Combined with the Cortex-M7
/// default memory map (which treats `0x7000_0000` as Normal Cacheable),
/// this enables the D-cache and hardware prefetcher for PSRAM reads.
///
/// When caching is enabled, DMA coherency becomes the caller's
/// responsibility: cache lines must be invalidated before reading
/// DMA-filled buffers, and flushed before DMA reads them.
#[derive(Clone, Copy, Debug, Default)]
pub struct PsramConfig {
    /// Enable AHB read prefetch in the FlexSPI2 controller.
    ///
    /// The controller speculatively issues read commands for the next cache
    /// line when sequential AHB traffic is detected. Independent of the
    /// Cortex-M7 hardware prefetcher.
    pub ahb_prefetch: bool,
    /// Allow AHB writes to be buffered.
    pub ahb_bufferable: bool,
    /// Mark PSRAM AHB reads as cacheable, enabling the Cortex-M7
    /// D-cache and hardware prefetcher for the PSRAM region.
    pub ahb_cacheable: bool,
}

// ---------------------------------------------------------------------------
//  PsramPins
// ---------------------------------------------------------------------------

/// The Teensy 4.1 pins that drive the on-board PSRAM chip.
///
/// These are the seven numbered Teensy 4.1 pins that are physically wired
/// to the FlexSPI2 port A interface shared with the on-board PSRAM:
///
/// | Field   | Teensy pin | Pad     | FlexSPI2 signal   |
/// | ------- | ---------- | ------- | ----------------- |
/// | `p48`   | 48         | EMC_24  | `A_SS0_B`         |
/// | `p49`   | 49         | EMC_27  | `A_DATA1`         |
/// | `p50`   | 50         | EMC_28  | `A_DATA2`         |
/// | `p51`   | 51         | EMC_22  | `A_SS1_B`         |
/// | `p52`   | 52         | EMC_26  | `A_DATA0`         |
/// | `p53`   | 53         | EMC_25  | `A_SCLK`          |
/// | `p54`   | 54         | EMC_29  | `A_DATA3`         |
///
/// Pass this struct to [`initialize_psram`], which consumes it and
/// configures all seven pads for FlexSPI2 operation. After init the
/// pins are dropped, preventing them from being used for anything else.
///
/// Note that the DQS line is `GPIO_EMC_23`, which has no corresponding
/// numbered Teensy pin because it is not brought out to any header or
/// pad on the Teensy 4.1. [`initialize_psram`] configures `GPIO_EMC_23`
/// internally; callers don't need to supply it.
pub struct PsramPins {
    /// Teensy pin 48 — `GPIO_EMC_24`, driven as `FlexSPI2_A_SS0_B`.
    pub p48: t41::P48,
    /// Teensy pin 49 — `GPIO_EMC_27`, driven as `FlexSPI2_A_DATA1`.
    pub p49: t41::P49,
    /// Teensy pin 50 — `GPIO_EMC_28`, driven as `FlexSPI2_A_DATA2`.
    pub p50: t41::P50,
    /// Teensy pin 51 — `GPIO_EMC_22`, driven as `FlexSPI2_A_SS1_B`.
    pub p51: t41::P51,
    /// Teensy pin 52 — `GPIO_EMC_26`, driven as `FlexSPI2_A_DATA0`.
    pub p52: t41::P52,
    /// Teensy pin 53 — `GPIO_EMC_25`, driven as `FlexSPI2_A_SCLK`.
    pub p53: t41::P53,
    /// Teensy pin 54 — `GPIO_EMC_29`, driven as `FlexSPI2_A_DATA3`.
    pub p54: t41::P54,
}

// ---------------------------------------------------------------------------
//  PsramError
// ---------------------------------------------------------------------------

/// Errors returned by [`initialize_psram`].
#[derive(Debug)]
#[non_exhaustive]
pub enum PsramError {
    /// No PSRAM chip was detected on FlexSPI2.
    NotDetected,
    /// The PSRAM sections exceed the detected PSRAM capacity.
    ///
    /// The combined `.psram.data` and `.psram.bss` sections exceed the
    /// amount of PSRAM actually present on the board. If the [`size-8mb`
    /// or `size-16mb` feature](crate) was set correctly for the hardware,
    /// this should have been caught at link time.
    SectionOverflow {
        /// Size of the `.psram.bss` section in bytes.
        bss_size: usize,
        /// Size of the `.psram.data` section in bytes.
        data_size: usize,
        /// Detected PSRAM capacity in bytes.
        detected_size: usize,
    },
}

// ---------------------------------------------------------------------------
//  PsramRegion<T>
// ---------------------------------------------------------------------------

/// Storage for a PSRAM-backed static variable.
///
/// This type is not intended for direct use. It is created by the
/// [`psram_bss!`] and [`psram_data!`] macros and accessed exclusively
/// through [`PsramCell`].
#[repr(transparent)]
#[doc(hidden)]
pub struct PsramRegion<T>(MaybeUninit<T>);

// SAFETY: PsramRegion is only accessed through PsramCell, which enforces
// exclusive or shared access via AtomicU8 before yielding any reference.
unsafe impl<T: Send> Sync for PsramRegion<T> {}

impl<T> PsramRegion<T> {
    /// Creates a zero-initialized `PsramRegion`.
    ///
    /// The ELF representation of this value is all-zero bytes, so placing
    /// it in a `(NOLOAD)` section incurs no flash cost.
    #[doc(hidden)]
    pub const fn __zeroed() -> Self {
        Self(MaybeUninit::zeroed())
    }

    /// Creates a `PsramRegion` initialized with the given value.
    ///
    /// When placed in `.psram.data`, the linker stores the value's bytes
    /// in flash (LMA) and [`initialize_psram`] copies them to PSRAM (VMA).
    #[doc(hidden)]
    pub const fn __new(val: T) -> Self {
        Self(MaybeUninit::new(val))
    }
}

// ---------------------------------------------------------------------------
//  PsramCell<T>
// ---------------------------------------------------------------------------

/// Handle to a PSRAM-backed static variable.
///
/// Created by the [`psram_bss!`] or [`psram_data!`] macros. This handle
/// lives in normal DTCM RAM and holds a pointer to the actual data in
/// PSRAM plus a tri-state flag that enforces Rust's aliasing rules.
///
/// Two access modes are available:
///
/// - [`.take(token)`](Self::take) returns a one-shot `&'static mut T`
///   (exclusive, mutable).
/// - [`.get(token)`](Self::get) returns an idempotent `&'static T`
///   (shared, immutable).
///
/// The two modes are mutually exclusive per cell: once a cell has been
/// taken, it cannot be gotten, and vice versa.
pub struct PsramCell<T> {
    data: *const PsramRegion<T>,
    // Tri-state: 0 = Untouched, 1 = TakenMut, 2 = TakenShared
    state: AtomicU8,
}

// SAFETY: PsramCell is Sync because:
// - `state` is AtomicU8 (inherently Sync).
// - `data` points to a static in PSRAM; take()/get() enforce no aliasing.
// - T: Send is required so the data may be shared across execution contexts.
unsafe impl<T: Send> Sync for PsramCell<T> {}
unsafe impl<T: Send> Send for PsramCell<T> {}

impl<T> PsramCell<T> {
    /// Creates a new `PsramCell` pointing to a PSRAM-backed region.
    ///
    /// # Safety
    ///
    /// `data` must point to a static in `.psram.bss` or `.psram.data`
    /// that will be initialized by [`initialize_psram`] before any
    /// [`PsramToken`] is created. This invariant is upheld by the
    /// [`psram_bss!`] and [`psram_data!`] macros.
    #[doc(hidden)]
    pub const unsafe fn __new(data: *const PsramRegion<T>) -> Self {
        Self {
            data,
            state: AtomicU8::new(0),
        }
    }

    /// Takes a one-shot `&'static mut T` reference to the PSRAM-backed value.
    ///
    /// Returns `Some` on the first call if no prior [`.get()`](Self::get)
    /// has been called on this cell. Returns `None` if the cell was already
    /// taken or shared.
    ///
    /// The [`PsramToken`] proves that [`initialize_psram`] has completed
    /// and the PSRAM sections have been initialized, so the memory is
    /// valid before this reference is issued.
    pub fn take(&self, _token: PsramToken) -> Option<&'static mut T> {
        self.state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        // SAFETY:
        // - PsramToken guarantees initialize_psram completed, so .psram.bss
        //   has been zero-filled and .psram.data has been copied from flash.
        // - CAS 0->1 succeeded: no prior take or get, so no aliasing.
        // - 'static is sound: the underlying storage is a true static.
        // - PsramRegion<T> is repr(transparent) over MaybeUninit<T>.
        Some(unsafe { &mut *(self.data as *mut T) })
    }

    /// Gets a shared `&'static T` reference to the PSRAM-backed value.
    ///
    /// Returns `Some` if the cell has not been previously taken via
    /// [`.take()`](Self::take). This method is idempotent: calling it
    /// multiple times returns the same reference.
    ///
    /// Returns `None` if the cell was already taken mutably.
    ///
    /// The [`PsramToken`] proves that [`initialize_psram`] has completed
    /// and the PSRAM sections have been initialized, so the memory is
    /// valid before this reference is issued.
    pub fn get(&self, _token: PsramToken) -> Option<&'static T> {
        match self.state.compare_exchange(
            0,
            2,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // SAFETY: CAS 0->2 succeeded; no take can succeed after
                // this. Storage is initialized (PsramToken proves it).
                Some(unsafe { &*(self.data as *const T) })
            }
            Err(2) => {
                // Already shared by a previous get(); idempotent.
                Some(unsafe { &*(self.data as *const T) })
            }
            Err(_) => None, // State is 1 (TakenMut); cannot share.
        }
    }
}

// ---------------------------------------------------------------------------
//  psram_bss! macro
// ---------------------------------------------------------------------------

/// Declare zero-initialized static variables backed by PSRAM.
///
/// Each static declared in this macro has its storage placed in the
/// `.psram.bss` linker section (memory-mapped PSRAM at `0x7000_0000`).
/// The section is zero-filled by [`initialize_psram`] at startup. A
/// [`PsramCell`] handle lives in normal DTCM RAM.
///
/// Call [`initialize_psram`] before accessing any static declared here.
/// Then call `.take(token)` to obtain a one-shot `&'static mut T`. The
/// first call returns `Some`; subsequent calls return `None`.
///
/// # Syntax
///
/// ```text
/// psram_bss! {
///     [attributes] [visibility] static NAME: TYPE;
///     ...
/// }
/// ```
///
/// Visibility (`pub`, `pub(crate)`, etc.) and attributes (`#[allow(...)]`,
/// etc.) are supported. There is **no initializer expression** — all
/// storage is always zero-initialized.
///
/// # Example
///
/// ```no_run
/// use teensy4_psram::{psram_bss, initialize_psram};
///
/// psram_bss! {
///     static AUDIO_BUF: [i16; 4096];
///     pub static SHARED_BUF: [u8; 1024];
/// }
///
/// # fn example(
/// #     flexspi2: imxrt_ral::flexspi::FLEXSPI2,
/// #     pins: teensy4_psram::PsramPins,
/// # ) {
/// let token = initialize_psram(flexspi2, pins, Default::default()).unwrap();
///
/// let audio: &'static mut [i16; 4096] = AUDIO_BUF.take(token).unwrap();
/// let shared: &'static [u8; 1024] = SHARED_BUF.get(token).unwrap();
/// # }
/// ```
///
/// # Zero-validity
///
/// `T` must implement [`Zeroable`]. The macro enforces this at compile
/// time. See the [crate-level documentation](crate#zero-validity).
///
/// # Raw memory use
///
/// The returned `&'static mut T` can be used as raw memory for custom
/// allocators, FFI, or DMA:
///
/// ```no_run
/// # use teensy4_psram::{psram_bss, initialize_psram, PsramToken};
/// psram_bss! { static HEAP: [u8; 1_000_000]; }
///
/// # fn example(token: PsramToken) {
/// let heap: &'static mut [u8; 1_000_000] = HEAP.take(token).unwrap();
/// // Pass as raw pointer to an allocator, FFI function, or DMA engine.
/// let ptr: *mut u8 = heap.as_mut_ptr();
/// # }
/// ```
#[macro_export]
macro_rules! psram_bss {
    ($($(#[$attr:meta])* $vis:vis static $name:ident : $ty:ty;)*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::PsramCell<$ty> = {
                // Compile-time check: T must be valid when all bytes are zero.
                const _: () = {
                    fn _assert_zeroable<T: $crate::Zeroable>() {}
                    fn _check() { _assert_zeroable::<$ty>() }
                };

                // Inner static placed in .psram.bss (PSRAM VMA).
                // The nested-static trick gives this its own fixed address
                // without polluting the outer scope with the name PSRAM_REGION.
                // Each macro repetition gets a fresh block scope so multiple
                // declarations don't collide.
                #[link_section = ".psram.bss"]
                static PSRAM_REGION: $crate::PsramRegion<$ty> =
                    $crate::PsramRegion::__zeroed();

                // SAFETY: PSRAM_REGION is in .psram.bss and will be
                // zero-filled by initialize_psram before any PsramToken
                // can be created.
                unsafe {
                    $crate::PsramCell::__new(
                        &PSRAM_REGION as *const $crate::PsramRegion<$ty>,
                    )
                }
            };
        )*
    };
}

// ---------------------------------------------------------------------------
//  psram_data! macro
// ---------------------------------------------------------------------------

/// Declare initialized static variables backed by PSRAM.
///
/// Each static declared in this macro has its storage placed in the
/// `.psram.data` linker section (VMA in PSRAM, LMA in flash). The
/// initializer expression is stored in flash and copied to PSRAM by
/// [`initialize_psram`] at startup. A [`PsramCell`] handle lives in
/// normal DTCM RAM.
///
/// Unlike [`psram_bss!`], this macro **does** consume flash space
/// proportional to `size_of::<T>()` for each static. Use `psram_bss!`
/// for buffers that start zeroed to avoid flash cost.
///
/// Call [`initialize_psram`] before accessing any static declared here.
/// Then call [`.take(token)`](PsramCell::take) for exclusive mutable
/// access, or [`.get(token)`](PsramCell::get) for shared immutable
/// access.
///
/// # Syntax
///
/// ```text
/// psram_data! {
///     [attributes] [visibility] static NAME: TYPE = EXPR;
///     ...
/// }
/// ```
///
/// The initializer expression must be const-evaluable (it appears in a
/// `static` initializer).
///
/// # Example
///
/// ```no_run
/// use teensy4_psram::{psram_data, initialize_psram};
///
/// const fn make_table() -> [u16; 256] {
///     let mut t = [0u16; 256];
///     let mut i = 0;
///     while i < 256 {
///         t[i] = (i * i) as u16;
///         i += 1;
///     }
///     t
/// }
///
/// psram_data! {
///     static SQUARES: [u16; 256] = make_table();
/// }
///
/// # fn example(
/// #     flexspi2: imxrt_ral::flexspi::FLEXSPI2,
/// #     pins: teensy4_psram::PsramPins,
/// # ) {
/// let token = initialize_psram(flexspi2, pins, Default::default()).unwrap();
/// let table: &'static [u16; 256] = SQUARES.get(token).unwrap();
/// assert_eq!(table[10], 100);
/// # }
/// ```
#[macro_export]
macro_rules! psram_data {
    ($($(#[$attr:meta])* $vis:vis static $name:ident : $ty:ty = $init:expr;)*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::PsramCell<$ty> = {
                #[link_section = ".psram.data"]
                static PSRAM_REGION: $crate::PsramRegion<$ty> =
                    $crate::PsramRegion::__new($init);

                // SAFETY: PSRAM_REGION is in .psram.data and will be
                // copied from flash to PSRAM by initialize_psram before
                // any PsramToken can be created.
                unsafe {
                    $crate::PsramCell::__new(
                        &PSRAM_REGION as *const $crate::PsramRegion<$ty>,
                    )
                }
            };
        )*
    };
}

// ---------------------------------------------------------------------------
//  initialize_psram and hardware support
// ---------------------------------------------------------------------------

/// Initialize PSRAM and prepare all PSRAM-backed sections.
///
/// Configures FlexSPI2 hardware and pad muxing for the on-board PSRAM
/// chip (APS6404L-3SQR or compatible), detects installed capacity, applies
/// `config`, then:
///
/// - Copies `.psram.data` from flash (LMA) to PSRAM (VMA).
/// - Zero-fills `.psram.bss`.
///
/// On success, returns a [`PsramToken`] that proves initialization is
/// complete. Pass it to [`PsramCell::take`] or [`PsramCell::get`] to
/// obtain references to statics declared with [`psram_bss!`] or
/// [`psram_data!`].
///
/// Consumes `flexspi2` to prevent further direct access to the peripheral.
/// Consumes `pins` and drops them after pad configuration — the seven
/// FlexSPI2 PSRAM pads are no longer available for other uses. The DQS pad
/// (`GPIO_EMC_23`) is not a numbered Teensy pin and is configured
/// internally; it is not part of [`PsramPins`].
///
/// # Errors
///
/// - [`PsramError::NotDetected`] — no PSRAM chip responded on FlexSPI2.
/// - [`PsramError::SectionOverflow`] — the combined `.psram.data` and
///   `.psram.bss` sections exceed the detected PSRAM capacity. With the
///   correct `size-8mb` or `size-16mb` feature this should have been
///   caught at link time.
///
/// # Prerequisite
///
/// The FlexSPI2 clock must be configured before calling this function.
/// When using `teensy4-bsp`, this is done automatically by
/// `board::prepare_clocks_and_power` (called inside `board::t41`).
pub fn initialize_psram(
    flexspi2: ral::flexspi::FLEXSPI2,
    mut pins: PsramPins,
    config: PsramConfig,
) -> Result<PsramToken, PsramError> {
    let size_mb = init_psram_hw(&flexspi2, &mut pins);
    if size_mb == 0 {
        return Err(PsramError::NotDetected);
    }

    let detected_bytes = size_mb as usize * 1024 * 1024;

    // Linker symbols from psram.x (generated by build.rs).
    //
    // Assumption: psram.x INSERT AFTER .uninit requires that t4link.x
    // (from imxrt-rt) defines a .uninit section and a FLASH memory
    // region. If imxrt-rt renames or removes either, the linker will
    // error at build time.
    extern "C" {
        static __spsram_bss: u8;
        static __epsram_bss: u8;
        static __spsram_data: u8;
        static __epsram_data: u8;
        static __sipsram_data: u8;
    }

    // SAFETY: these symbols are defined by psram.x and bound the
    // .psram.bss and .psram.data sections in the PSRAM memory region.
    let (bss_start, bss_end) = unsafe {
        (
            &__spsram_bss as *const u8 as *mut u8,
            &__epsram_bss as *const u8,
        )
    };
    let (data_vma_start, data_vma_end, data_lma_start) = unsafe {
        (
            &__spsram_data as *const u8 as *mut u8,
            &__epsram_data as *const u8,
            &__sipsram_data as *const u8,
        )
    };
    let bss_size = bss_end as usize - bss_start as usize;
    let data_size = data_vma_end as usize - data_vma_start as usize;

    if bss_size + data_size > detected_bytes {
        return Err(PsramError::SectionOverflow {
            bss_size,
            data_size,
            detected_size: detected_bytes,
        });
    }

    // Copy .psram.data from flash LMA to PSRAM VMA.
    if data_size > 0 {
        // SAFETY: data_lma_start..+data_size is the flash LMA of
        // .psram.data. data_vma_start..+data_size is the PSRAM VMA.
        // The regions do not overlap (flash is 0x6000_0000, PSRAM is
        // 0x7000_0000). PSRAM is accessible after FlexSPI2 init above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data_lma_start,
                data_vma_start,
                data_size,
            );
        }
    }

    // Zero-fill .psram.bss. This is the equivalent of the C runtime's BSS
    // initialization, performed here because PSRAM is not available until
    // FlexSPI2 is configured above.
    if bss_size > 0 {
        // SAFETY: bss_start..bss_end is the .psram.bss section in PSRAM,
        // which is now accessible and exclusively owned by this function.
        unsafe { core::ptr::write_bytes(bss_start, 0u8, bss_size) };
    }

    apply_psram_ahb_config(&flexspi2, config);

    Ok(PsramToken(size_mb))
}

// --- FlexSPI LUT instruction encoding ---
// These constants encode FlexSPI protocol instructions, not register fields.

const FLEXSPI_CMD_SDR: u32 = 0x01;
const FLEXSPI_RADDR_SDR: u32 = 0x02;
const FLEXSPI_READ_SDR: u32 = 0x09;
const FLEXSPI_WRITE_SDR: u32 = 0x08;
const FLEXSPI_DUMMY_SDR: u32 = 0x0C;

const FLEXSPI_PADS_1: u32 = 0;
const FLEXSPI_PADS_4: u32 = 2;

const fn lut_instr(opcode: u32, pads: u32, operand: u32) -> u32 {
    (opcode << 10) | (pads << 8) | operand
}

const fn lut_word(instr0: u32, instr1: u32) -> u32 {
    instr0 | (instr1 << 16)
}

fn apply_psram_ahb_config(
    flexspi2: &ral::flexspi::Instance<2>,
    config: PsramConfig,
) {
    ral::modify_reg!(ral::flexspi, flexspi2, AHBCR,
        PREFETCHEN:   config.ahb_prefetch   as u32,
        BUFFERABLEEN: config.ahb_bufferable as u32,
        CACHABLEEN:   config.ahb_cacheable  as u32);
}

fn flexspi2_command(
    flexspi2: &ral::flexspi::Instance<2>,
    seq_index: u32,
    addr: u32,
) {
    ral::write_reg!(ral::flexspi, flexspi2, IPCR0, SFAR: addr);
    ral::write_reg!(ral::flexspi, flexspi2, IPCR1, ISEQID: seq_index);
    ral::write_reg!(ral::flexspi, flexspi2, IPCMD, TRG: 1);
    while ral::read_reg!(ral::flexspi, flexspi2, INTR, IPCMDDONE) == 0 {}
    ral::write_reg!(ral::flexspi, flexspi2, INTR, IPCMDDONE: 1);
}

fn flexspi2_psram_id(
    flexspi2: &ral::flexspi::Instance<2>,
    addr: u32,
) -> u32 {
    ral::write_reg!(ral::flexspi, flexspi2, IPCR0, SFAR: addr);
    ral::write_reg!(ral::flexspi, flexspi2, IPCR1, ISEQID: 3, IDATSZ: 4);
    ral::write_reg!(ral::flexspi, flexspi2, IPCMD, TRG: 1);
    while ral::read_reg!(ral::flexspi, flexspi2, INTR, IPCMDDONE) == 0 {}
    let id = flexspi2.RFDR[0].read();
    ral::write_reg!(ral::flexspi, flexspi2, INTR, IPCMDDONE: 1, IPRXWA: 1);
    id
}

/// Returns the capacity in MB of the PSRAM chip at `addr`, or 0 if none.
fn flexspi2_psram_size(
    flexspi2: &ral::flexspi::Instance<2>,
    addr: u32,
) -> u8 {
    flexspi2_command(flexspi2, 0, addr);
    flexspi2_command(flexspi2, 1, addr);
    flexspi2_command(flexspi2, 2, addr);

    let id = flexspi2_psram_id(flexspi2, addr);

    // Parse PSRAM device ID (protocol-level, not register fields)
    match id & 0xFFFF {
        0x5D0D => 8,  // AP/Lyontek
        0x5D9D => {   // ISSI
            match (id >> 21) & 0x7 {
                0b011 => 8,
                0b100 => 16,
                _ => 0,
            }
        }
        _ => 0,
    }
}

/// Configure FlexSPI2 hardware and detect PSRAM. Returns total size in MB.
///
/// Returns 0 if no PSRAM chip is detected on the first slot.
fn init_psram_hw(
    flexspi2: &ral::flexspi::Instance<2>,
    pins: &mut PsramPins,
) -> u8 {
    // ---- Pad configuration ----
    //
    // All 8 FlexSPI2 port A pads (GPIO_EMC_22..29) are muxed to ALT8
    // with SION, and configured for high speed: HYS=1, DSE=R0/7 (max
    // drive), SPEED=Max (200 MHz), SRE=Fast. Pull strength varies by
    // signal role, matching NXP's APS6404L application notes.

    // CS and chip-select lines: 100K pull-up.
    const CS_CONFIG: Config = Config::zero()
        .set_hysteresis(Hysteresis::Enabled)
        .set_pull_keeper(Some(PullKeeper::Pullup100k))
        .set_speed(Speed::Max)
        .set_drive_strength(DriveStrength::R0_7)
        .set_slew_rate(SlewRate::Fast);
    // Data lines (DATA0..3): 47K pull-up.
    const DATA_CONFIG: Config = Config::zero()
        .set_hysteresis(Hysteresis::Enabled)
        .set_pull_keeper(Some(PullKeeper::Pullup47k))
        .set_speed(Speed::Max)
        .set_drive_strength(DriveStrength::R0_7)
        .set_slew_rate(SlewRate::Fast);
    // SCLK: no pull, no keeper.
    const SCLK_CONFIG: Config = Config::zero()
        .set_hysteresis(Hysteresis::Enabled)
        .set_pull_keeper(None)
        .set_speed(Speed::Max)
        .set_drive_strength(DriveStrength::R0_7)
        .set_slew_rate(SlewRate::Fast);

    // Program SW_PAD_CTL, then mux ALT8 + SION on each owned pad.
    configure(&mut pins.p51, CS_CONFIG);     // EMC_22: A_SS1_B
    configure(&mut pins.p48, CS_CONFIG);     // EMC_24: A_SS0_B
    configure(&mut pins.p53, SCLK_CONFIG);   // EMC_25: A_SCLK
    configure(&mut pins.p52, DATA_CONFIG);   // EMC_26: A_DATA0
    configure(&mut pins.p49, DATA_CONFIG);   // EMC_27: A_DATA1
    configure(&mut pins.p50, DATA_CONFIG);   // EMC_28: A_DATA2
    configure(&mut pins.p54, DATA_CONFIG);   // EMC_29: A_DATA3

    imxrt_iomuxc::alternate(&mut pins.p51, 8);
    imxrt_iomuxc::alternate(&mut pins.p48, 8);
    imxrt_iomuxc::alternate(&mut pins.p53, 8);
    imxrt_iomuxc::alternate(&mut pins.p52, 8);
    imxrt_iomuxc::alternate(&mut pins.p49, 8);
    imxrt_iomuxc::alternate(&mut pins.p50, 8);
    imxrt_iomuxc::alternate(&mut pins.p54, 8);
    imxrt_iomuxc::set_sion(&mut pins.p51);
    imxrt_iomuxc::set_sion(&mut pins.p48);
    imxrt_iomuxc::set_sion(&mut pins.p53);
    imxrt_iomuxc::set_sion(&mut pins.p52);
    imxrt_iomuxc::set_sion(&mut pins.p49);
    imxrt_iomuxc::set_sion(&mut pins.p50);
    imxrt_iomuxc::set_sion(&mut pins.p54);

    // EMC_23 (DQS) and the six FlexSPI2 input-select (daisy-chain)
    // registers have no typed-pad representation:
    //
    // - GPIO_EMC_23 is physically wired on the Teensy 4.1 to the on-board
    //   PSRAM DQS line. It is not brought out to any header, castellation,
    //   or bottom pad, and `teensy4-pins` does not vend it as a numbered
    //   Teensy pin. No safe Rust code elsewhere in the system can hold a
    //   handle to this pad, so fabricating a bare IOMUXC instance to
    //   configure it cannot alias any other owner.
    //
    // - `FLEXSPI2_IPP_IND_*_SELECT_INPUT` are peripheral input-select
    //   registers, not pad registers. They select which pad drives each
    //   FlexSPI2 input and are logically owned by ownership of the
    //   `FLEXSPI2` peripheral instance (which we hold).
    //
    // We therefore fabricate a bare IOMUXC instance, write only those
    // seven registers, and drop it immediately.
    //
    // SAFETY: see argument above. The writes target exactly:
    //   SW_PAD_CTL_PAD_GPIO_EMC_23, SW_MUX_CTL_PAD_GPIO_EMC_23,
    //   FLEXSPI2_IPP_IND_{DQS_FA, IO_FA_BIT0..3, SCK_FA}_SELECT_INPUT.
    // None of these are reachable through any typed-pad or typed-peripheral
    // handle vended by teensy4-bsp, imxrt-hal, or teensy4-pins.
    unsafe {
        let iomuxc = ral::iomuxc::IOMUXC::instance();
        // EMC_23 (FlexSPI2_A_DQS): keeper only.
        ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_23,
            HYS: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);
        ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_23,
            MUX_MODE: 8, SION: 1);
        // Daisy chains: route the FlexSPI2 port A inputs from the GPIO_EMC pads.
        ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_DQS_FA_SELECT_INPUT, DAISY: 1);
        ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT0_SELECT_INPUT, DAISY: 1);
        ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT1_SELECT_INPUT, DAISY: 1);
        ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT2_SELECT_INPUT, DAISY: 1);
        ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT3_SELECT_INPUT, DAISY: 1);
        ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_SCK_FA_SELECT_INPUT, DAISY: 1);
    }

    // ---- FlexSPI2 peripheral configuration ----

    // Disable module during configuration
    ral::modify_reg!(ral::flexspi, flexspi2, MCR0, MDIS: 1);

    // MCR0: max timeouts, RXCLKSRC=1 (loopback from DQS pad)
    ral::modify_reg!(ral::flexspi, flexspi2, MCR0,
        AHBGRANTWAIT: 0xFF, IPGRANTWAIT: 0xFF,
        SCKFREERUNEN: 0, COMBINATIONEN: 0, DOZEEN: 0, HSEN: 0,
        ATDFEN: 0, ARDFEN: 0, RXCLKSRC: 1, MDIS: 1, SWRESET: 0);

    ral::write_reg!(ral::flexspi, flexspi2, MCR1,
        SEQWAIT: 0xFFFF, AHBBUSWAIT: 0xFFFF);

    ral::modify_reg!(ral::flexspi, flexspi2, MCR2,
        RESUMEWAIT: 0x20, SCKBDIFFOPT: 0, SAMEDEVICEEN: 0,
        CLRLEARNPHASE: 0, CLRAHBBUFOPT: 0);

    // AHB bus config (prefetch, bufferable, cacheable) applied separately
    // via apply_psram_ahb_config after detection.
    ral::modify_reg!(ral::flexspi, flexspi2, AHBCR, READADDROPT: 0);

    // AHB RX buffers 0/1: prefetch enabled, 64 x 64-bit = 512 bytes each
    ral::modify_reg!(ral::flexspi, flexspi2, AHBRXBUF0CR0,
        PREFETCHEN: 1, PRIORITY: 0, MSTRID: 0, BUFSZ: 64);
    ral::modify_reg!(ral::flexspi, flexspi2, AHBRXBUF1CR0,
        PREFETCHEN: 1, PRIORITY: 0, MSTRID: 0, BUFSZ: 64);
    // AHB RX buffers 2/3: all features enabled, max size
    ral::write_reg!(ral::flexspi, flexspi2, AHBRXBUF2CR0,
        PREFETCHEN: 1, PRIORITY: 3, MSTRID: 0xF, BUFSZ: 0xFF);
    ral::write_reg!(ral::flexspi, flexspi2, AHBRXBUF3CR0,
        PREFETCHEN: 1, PRIORITY: 3, MSTRID: 0xF, BUFSZ: 0xFF);

    ral::write_reg!(ral::flexspi, flexspi2, IPRXFCR, CLRIPRXF: 1);
    ral::write_reg!(ral::flexspi, flexspi2, IPTXFCR, CLRIPTXF: 1);
    ral::write_reg!(ral::flexspi, flexspi2, INTEN, 0);

    // FLSHCR1 A1/A2: TCSH=1 cycle CS hold, TCSS=1 cycle CS setup
    ral::write_reg!(ral::flexspi, flexspi2, FLSHCR1[0], TCSH: 1, TCSS: 1);
    ral::write_reg!(ral::flexspi, flexspi2, FLSHCR1[1], TCSH: 1, TCSS: 1);
    // FLSHCR2 A1/A2: AWRSEQID=6 (QPI write), ARDSEQID=5 (QPI read)
    ral::write_reg!(ral::flexspi, flexspi2, FLSHCR2[0], AWRSEQID: 6, ARDSEQID: 5);
    ral::write_reg!(ral::flexspi, flexspi2, FLSHCR2[1], AWRSEQID: 6, ARDSEQID: 5);

    // Enable module
    ral::modify_reg!(ral::flexspi, flexspi2, MCR0, MDIS: 0);

    // ---- LUT programming ----
    ral::write_reg!(ral::flexspi, flexspi2, LUTKEY, KEY: 0x5AF05AF0);
    ral::write_reg!(ral::flexspi, flexspi2, LUTCR, UNLOCK: 1);

    for i in 0..64 {
        flexspi2.LUT[i].write(0);
    }

    // Software reset
    ral::modify_reg!(ral::flexspi, flexspi2, MCR0, SWRESET: 1);
    while ral::read_reg!(ral::flexspi, flexspi2, MCR0, SWRESET) != 0 {}

    ral::write_reg!(ral::flexspi, flexspi2, LUTKEY, KEY: 0x5AF05AF0);
    ral::write_reg!(ral::flexspi, flexspi2, LUTCR, UNLOCK: 1);

    // LUT sequences (instruction encoding, not register fields)
    // Seq 0: Exit QPI mode
    flexspi2.LUT[0].write(lut_word(lut_instr(FLEXSPI_CMD_SDR, FLEXSPI_PADS_4, 0xF5), 0));
    // Seq 1: Reset Enable
    flexspi2.LUT[4].write(lut_word(lut_instr(FLEXSPI_CMD_SDR, FLEXSPI_PADS_1, 0x66), 0));
    // Seq 2: Reset
    flexspi2.LUT[8].write(lut_word(lut_instr(FLEXSPI_CMD_SDR, FLEXSPI_PADS_1, 0x99), 0));
    // Seq 3: Read ID
    flexspi2.LUT[12].write(lut_word(
        lut_instr(FLEXSPI_CMD_SDR, FLEXSPI_PADS_1, 0x9F),
        lut_instr(FLEXSPI_DUMMY_SDR, FLEXSPI_PADS_1, 24),
    ));
    flexspi2.LUT[13].write(lut_word(lut_instr(FLEXSPI_READ_SDR, FLEXSPI_PADS_1, 1), 0));
    // Seq 4: Enter QPI mode
    flexspi2.LUT[16].write(lut_word(lut_instr(FLEXSPI_CMD_SDR, FLEXSPI_PADS_1, 0x35), 0));
    // Seq 5: QPI Fast Read
    flexspi2.LUT[20].write(lut_word(
        lut_instr(FLEXSPI_CMD_SDR, FLEXSPI_PADS_4, 0xEB),
        lut_instr(FLEXSPI_RADDR_SDR, FLEXSPI_PADS_4, 24),
    ));
    flexspi2.LUT[21].write(lut_word(
        lut_instr(FLEXSPI_DUMMY_SDR, FLEXSPI_PADS_4, 6),
        lut_instr(FLEXSPI_READ_SDR, FLEXSPI_PADS_4, 1),
    ));
    // Seq 6: QPI Write
    flexspi2.LUT[24].write(lut_word(
        lut_instr(FLEXSPI_CMD_SDR, FLEXSPI_PADS_4, 0x38),
        lut_instr(FLEXSPI_RADDR_SDR, FLEXSPI_PADS_4, 24),
    ));
    flexspi2.LUT[25].write(lut_word(lut_instr(FLEXSPI_WRITE_SDR, FLEXSPI_PADS_4, 1), 0));

    // ---- PSRAM detection ----
    let size1 = flexspi2_psram_size(flexspi2, 0);
    if size1 == 0 {
        return 0;
    }

    ral::write_reg!(ral::flexspi, flexspi2, FLSHA1CR0, FLSHSZ: (size1 as u32) * 1024);
    flexspi2_command(flexspi2, 4, 0);

    let size2 = flexspi2_psram_size(flexspi2, size1 as u32 * 1024 * 1024);
    if size2 > 0 {
        ral::write_reg!(ral::flexspi, flexspi2, FLSHA2CR0, FLSHSZ: (size2 as u32) * 1024);
        flexspi2_command(flexspi2, 4, size1 as u32 * 1024 * 1024);
    }

    size1 + size2
}

// ---------------------------------------------------------------------------
//  Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;
    use core::num::NonZeroU32;

    /// Create a PsramToken for testing.
    fn test_token() -> PsramToken {
        PsramToken(8)
    }

    /// Create a PsramCell backed by heap-allocated storage.
    ///
    /// On real hardware, PsramRegion lives in PSRAM (writable). On the
    /// host, statics may land in read-only memory, so we heap-allocate
    /// to ensure the memory is writable for take() tests.
    fn test_cell<T>(val: T) -> PsramCell<T> {
        let region = Box::leak(Box::new(PsramRegion::__new(val)));
        unsafe { PsramCell::__new(region as *const PsramRegion<T>) }
    }

    // -- PsramCell tri-state tests --

    #[test]
    fn take_succeeds_once() {
        let cell = test_cell(42u32);
        let token = test_token();
        assert!(cell.take(token).is_some());
        assert!(cell.take(token).is_none());
    }

    #[test]
    fn get_is_idempotent() {
        let cell = test_cell(99u32);
        let token = test_token();
        let a = cell.get(token).unwrap();
        let b = cell.get(token).unwrap();
        assert!(core::ptr::eq(a, b));
    }

    #[test]
    fn take_after_get_fails() {
        let cell = test_cell(0u32);
        let token = test_token();
        assert!(cell.get(token).is_some());
        assert!(cell.take(token).is_none());
    }

    #[test]
    fn get_after_take_fails() {
        let cell = test_cell(0u32);
        let token = test_token();
        assert!(cell.take(token).is_some());
        assert!(cell.get(token).is_none());
    }

    #[test]
    fn take_returns_correct_value() {
        let cell = test_cell(0xDEAD_BEEFu32);
        let token = test_token();
        let val = cell.take(token).unwrap();
        assert_eq!(*val, 0xDEAD_BEEF);
    }

    #[test]
    fn get_returns_correct_value() {
        let cell = test_cell([1u8, 2, 3, 4]);
        let token = test_token();
        let val = cell.get(token).unwrap();
        assert_eq!(*val, [1, 2, 3, 4]);
    }

    #[test]
    fn take_gives_mutable_access() {
        let cell = test_cell(0u32);
        let token = test_token();
        let val = cell.take(token).unwrap();
        *val = 123;
        assert_eq!(*val, 123);
    }

    // -- Zeroable trait tests --

    /// Compile-time assertion helper: if this function compiles, T is Zeroable.
    fn assert_zeroable<T: Zeroable>() {}

    #[test]
    fn zeroable_primitives() {
        assert_zeroable::<u8>();
        assert_zeroable::<u16>();
        assert_zeroable::<u32>();
        assert_zeroable::<u64>();
        assert_zeroable::<u128>();
        assert_zeroable::<usize>();
        assert_zeroable::<i8>();
        assert_zeroable::<i16>();
        assert_zeroable::<i32>();
        assert_zeroable::<i64>();
        assert_zeroable::<i128>();
        assert_zeroable::<isize>();
        assert_zeroable::<f32>();
        assert_zeroable::<f64>();
        assert_zeroable::<bool>();
        assert_zeroable::<()>();
    }

    #[test]
    fn zeroable_arrays() {
        assert_zeroable::<[u8; 0]>();
        assert_zeroable::<[u8; 1024]>();
        assert_zeroable::<[u32; 256]>();
        assert_zeroable::<[i16; 4096]>();
    }

    #[test]
    fn zeroable_maybe_uninit() {
        assert_zeroable::<MaybeUninit<u32>>();
        assert_zeroable::<MaybeUninit<NonZeroU32>>();
        assert_zeroable::<[MaybeUninit<u8>; 1024]>();
    }

    // -- psram_bss! Zeroable enforcement --

    /// This tests that psram_bss! compiles with a Zeroable type.
    /// If Zeroable enforcement is broken, this would not compile.
    #[test]
    fn psram_bss_accepts_zeroable_types() {
        psram_bss! {
            static BSS_TEST_U8: [u8; 64];
            static BSS_TEST_U32: u32;
            static BSS_TEST_I16: [i16; 32];
        }
        // Just verify the statics exist and have the right type.
        let _: &PsramCell<[u8; 64]> = &BSS_TEST_U8;
        let _: &PsramCell<u32> = &BSS_TEST_U32;
        let _: &PsramCell<[i16; 32]> = &BSS_TEST_I16;
    }

    // -- psram_data! tests --

    #[test]
    fn psram_data_compiles_with_initializer() {
        psram_data! {
            static DATA_TEST: [u8; 4] = [10, 20, 30, 40];
        }
        let _: &PsramCell<[u8; 4]> = &DATA_TEST;
    }

    // -- Linker-level overflow detection --
    //
    // The PSRAM MEMORY region in psram.x has a fixed LENGTH (e.g. 8M).
    // If declared psram_bss!/psram_data! statics exceed that capacity,
    // the linker emits:
    //
    //   error: region 'PSRAM' overflowed by N bytes
    //
    // This is a link-time check, not a compile-time or runtime check,
    // so it cannot be tested with #[test]. It is verified by the linker
    // whenever the final binary is linked. The runtime SectionOverflow
    // check in initialize_psram is a safety net for when the feature
    // flag declares more capacity than the hardware actually has.
    //
    // To manually verify: change a psram_bss! declaration to exceed
    // the feature-selected size (e.g. [u8; 16_000_000] with size-8mb)
    // and confirm the linker rejects it.
}
