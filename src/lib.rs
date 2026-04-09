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
//! # fn example(flexspi2: imxrt_ral::flexspi::FLEXSPI2) {
//! let token = initialize_psram(flexspi2, Default::default())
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
//! Enabling [`PsramConfig::ahb_cacheable`] allows the Cortex-M7 D-cache and
//! hardware prefetcher to cache PSRAM reads. When using PSRAM buffers with
//! DMA, cache maintenance is the caller's responsibility:
//!
//! - Invalidate cache lines before reading DMA-filled buffers.
//! - Flush (clean) cache lines before DMA reads them.

use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, Ordering};
use imxrt_ral as ral;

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
//  PsramToken
// ---------------------------------------------------------------------------

/// Zero-sized proof that PSRAM has been initialized.
///
/// Returned by [`initialize_psram`] on success. Pass to
/// [`PsramCell::take`] to obtain references to PSRAM-backed statics
/// declared with [`psram_bss!`].
///
/// `Copy` so the same token can be passed to multiple independent statics.
/// One-shot safety is enforced per-static via [`AtomicBool`], not by the
/// token.
#[derive(Clone, Copy, Debug)]
pub struct PsramToken(());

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
//  PsramError
// ---------------------------------------------------------------------------

/// Errors returned by [`initialize_psram`].
#[derive(Debug)]
#[non_exhaustive]
pub enum PsramError {
    /// No PSRAM chip was detected on FlexSPI2.
    NotDetected,
    /// The `.psram.bss` section is larger than the detected PSRAM capacity.
    ///
    /// This means the declared [`psram_bss!`] statics exceed the amount of
    /// PSRAM actually present on the board. If the [`size-8mb` or
    /// `size-16mb` feature](crate) was set correctly for the hardware, this
    /// should have been caught at link time.
    SectionOverflow {
        /// Size of the `.psram.bss` section in bytes.
        section_size: usize,
        /// Detected PSRAM capacity in bytes.
        detected_size: usize,
    },
}

// ---------------------------------------------------------------------------
//  PsramRegion<T>
// ---------------------------------------------------------------------------

/// Zero-initialized storage placed in the `.psram.bss` linker section.
///
/// This type is not intended for direct use. It is created by the
/// [`psram_bss!`] macro and accessed exclusively through [`PsramCell`].
#[repr(transparent)]
#[doc(hidden)]
pub struct PsramRegion<T>(MaybeUninit<T>);

// SAFETY: PsramRegion is only accessed through PsramCell, which enforces
// one-shot exclusive access via AtomicBool before yielding any reference.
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
}

// ---------------------------------------------------------------------------
//  PsramCell<T>
// ---------------------------------------------------------------------------

/// Handle to a zero-initialized PSRAM-backed static variable.
///
/// Created by the [`psram_bss!`] macro. This handle lives in normal DTCM
/// RAM and holds a pointer to the actual data in PSRAM plus a one-shot flag.
///
/// Call [`.take(token)`](Self::take) to obtain a `&'static mut T` reference.
/// The first call returns `Some`; all subsequent calls return `None`.
pub struct PsramCell<T> {
    data: *const PsramRegion<T>,
    taken: AtomicBool,
}

// SAFETY: PsramCell is Sync because:
// - `taken` is AtomicBool (inherently Sync).
// - `data` points to a static in .psram.bss; take() ensures no aliasing.
// - T: Send is required so the data may be shared across execution contexts.
unsafe impl<T: Send> Sync for PsramCell<T> {}
unsafe impl<T: Send> Send for PsramCell<T> {}

impl<T> PsramCell<T> {
    /// Creates a new `PsramCell` pointing to a PSRAM-backed region.
    ///
    /// # Safety
    ///
    /// `data` must point to a static in the `.psram.bss` section that will
    /// be zero-filled by [`initialize_psram`] before any [`PsramToken`]
    /// is created. This invariant is upheld by the [`psram_bss!`] macro.
    #[doc(hidden)]
    pub const unsafe fn __new(data: *const PsramRegion<T>) -> Self {
        Self {
            data,
            taken: AtomicBool::new(false),
        }
    }

    /// Takes a one-shot `&'static mut T` reference to the PSRAM-backed value.
    ///
    /// Returns `Some` on the first call, `None` on all subsequent calls.
    ///
    /// The [`PsramToken`] proves that [`initialize_psram`] has completed and
    /// the `.psram.bss` section has been zero-filled, so the memory is
    /// initialized before this reference is issued.
    ///
    /// # Zero-validity
    ///
    /// The caller must ensure `T` is valid when all bytes are `0x00`. This
    /// is true for primitive integer and float types, arrays of such types,
    /// and `#[repr(C)]` structs whose fields are all zero-valid. Refer to
    /// the [crate-level documentation](crate#zero-validity) for details.
    pub fn take(&self, _token: PsramToken) -> Option<&'static mut T> {
        if self
            .taken
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // SAFETY:
            // - PsramToken guarantees initialize_psram completed, so .psram.bss
            //   has been zero-filled and the memory is initialized.
            // - compare_exchange succeeded: this is the first and only call,
            //   so no aliasing is possible.
            // - 'static is sound: the underlying storage is a true static in
            //   .psram.bss.
            // - PsramRegion<T> is repr(transparent) over MaybeUninit<T>, which
            //   has the same layout as T.
            Some(unsafe { &mut *(self.data as *mut T) })
        } else {
            None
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
/// # fn example(flexspi2: imxrt_ral::flexspi::FLEXSPI2, iomuxc: &mut imxrt_ral::iomuxc::IOMUXC) {
/// let token = initialize_psram(flexspi2, iomuxc, Default::default()).unwrap();
///
/// let audio: &'static mut [i16; 4096] = AUDIO_BUF.take(token).unwrap();
/// let shared: &'static mut [u8; 1024] = SHARED_BUF.take(token).unwrap();
/// # }
/// ```
///
/// # Zero-validity
///
/// `T` must be valid when all bytes are `0x00`. See the
/// [crate-level documentation](crate#zero-validity).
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
//  initialize_psram and hardware support
// ---------------------------------------------------------------------------

/// Initialize PSRAM and zero-fill the `.psram.bss` section.
///
/// Configures FlexSPI2 hardware and pad muxing for the on-board PSRAM
/// chip (APS6404L-3SQR or compatible), detects installed capacity, applies
/// `config`, then zero-fills the `.psram.bss` section so all statics
/// declared with [`psram_bss!`] are ready to use.
///
/// On success, returns a [`PsramToken`] that proves initialization is
/// complete. Pass it to [`PsramCell::take`] to obtain `&'static mut T`
/// references.
///
/// Consumes `flexspi2` to prevent further direct access to the peripheral.
/// Borrows `iomuxc` exclusively to configure pad mux and daisy-chain
/// select registers; the borrow is released on return.
///
/// # Errors
///
/// - [`PsramError::NotDetected`] — no PSRAM chip responded on FlexSPI2.
/// - [`PsramError::SectionOverflow`] — the `.psram.bss` section is larger
///   than the detected PSRAM capacity. With the correct `size-8mb` or
///   `size-16mb` feature this should have been a link-time error.
///
/// # Prerequisite
///
/// The FlexSPI2 clock must be configured before calling this function.
/// When using `teensy4-bsp`, this is done automatically by
/// `board::prepare_clocks_and_power` (called inside `board::t41`).
pub fn initialize_psram(
    flexspi2: ral::flexspi::FLEXSPI2,
    config: PsramConfig,
) -> Result<PsramToken, PsramError> {
    // SAFETY: the FlexSPI2 PSRAM pads (GPIO_EMC_22..29) are dedicated
    // hardware on the Teensy 4.1 — soldered to the on-board PSRAM chip and
    // never vended as typed pins by teensy4-bsp. Fabricating a raw IOMUXC
    // instance here is therefore disjoint from the typed pin system.
    let mut iomuxc = unsafe { ral::iomuxc::IOMUXC::instance() };
    // SAFETY: we own flexspi2; iomuxc covers only the dedicated PSRAM pads.
    let size_mb = unsafe { init_psram_hw(&flexspi2, &mut iomuxc) };
    if size_mb == 0 {
        return Err(PsramError::NotDetected);
    }

    let detected_bytes = size_mb as usize * 1024 * 1024;

    // Linker symbols from psram.x (generated by build.rs).
    //
    // Assumption: psram.x INSERT AFTER .uninit requires that t4link.x
    // (from imxrt-rt) defines a .uninit section. If imxrt-rt renames or
    // removes it, the linker will error at build time.
    extern "C" {
        static __spsram_bss: u8;
        static __epsram_bss: u8;
    }

    // SAFETY: these symbols are defined by psram.x and bound the .psram.bss
    // section in the PSRAM memory region (0x7000_0000+).
    let (bss_start, bss_end) = unsafe {
        (
            &__spsram_bss as *const u8 as *mut u8,
            &__epsram_bss as *const u8,
        )
    };
    let section_size = bss_end as usize - bss_start as usize;

    if section_size > detected_bytes {
        return Err(PsramError::SectionOverflow {
            section_size,
            detected_size: detected_bytes,
        });
    }

    // Zero-fill .psram.bss. This is the equivalent of the C runtime's BSS
    // initialization, performed here because PSRAM is not available until
    // FlexSPI2 is configured above.
    if section_size > 0 {
        // SAFETY: bss_start..bss_end is the .psram.bss section in PSRAM,
        // which is now accessible and exclusively owned by this function.
        unsafe { core::ptr::write_bytes(bss_start, 0u8, section_size) };
    }

    // SAFETY: we own flexspi2 and hardware init completed successfully.
    unsafe { apply_psram_ahb_config(&flexspi2, config) };

    Ok(PsramToken(()))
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

unsafe fn apply_psram_ahb_config(
    flexspi2: &ral::flexspi::Instance<2>,
    config: PsramConfig,
) {
    ral::modify_reg!(ral::flexspi, flexspi2, AHBCR,
        PREFETCHEN:   config.ahb_prefetch   as u32,
        BUFFERABLEEN: config.ahb_bufferable as u32,
        CACHABLEEN:   config.ahb_cacheable  as u32);
}

unsafe fn flexspi2_command(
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

unsafe fn flexspi2_psram_id(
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
unsafe fn flexspi2_psram_size(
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
unsafe fn init_psram_hw(
    flexspi2: &ral::flexspi::Instance<2>,
    iomuxc: &mut ral::iomuxc::IOMUXC,
) -> u8 {
    // ---- Pad configuration ----
    // 8 pads on GPIO_EMC_22..29, all ALT8 for FlexSPI2 port A.
    // All high-speed: HYS=1, DSE=7(R0/7), SPEED=3(200MHz), SRE=1(fast).
    // Pull-up varies per pin function.

    // EMC_22 (FlexSPI2_A_SS1_B): 100K pull-up
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_22,
        HYS: 1, PUS: 2, PUE: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);
    // EMC_23 (FlexSPI2_A_DQS): keeper only
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_23,
        HYS: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);
    // EMC_24 (FlexSPI2_A_SS0_B): 100K pull-up
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_24,
        HYS: 1, PUS: 2, PUE: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);
    // EMC_25 (FlexSPI2_A_SCLK): no pull
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_25,
        HYS: 1, DSE: 7, SPEED: 3, SRE: 1);
    // EMC_26..29 (FlexSPI2_A_DATA0..3): 47K pull-up
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_26,
        HYS: 1, PUS: 1, PUE: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_27,
        HYS: 1, PUS: 1, PUE: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_28,
        HYS: 1, PUS: 1, PUE: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_PAD_CTL_PAD_GPIO_EMC_29,
        HYS: 1, PUS: 1, PUE: 1, PKE: 1, DSE: 7, SPEED: 3, SRE: 1);

    // Mux: ALT8 + SION for all FlexSPI2 pads
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_22, MUX_MODE: 8, SION: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_23, MUX_MODE: 8, SION: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_24, MUX_MODE: 8, SION: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_25, MUX_MODE: 8, SION: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_26, MUX_MODE: 8, SION: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_27, MUX_MODE: 8, SION: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_28, MUX_MODE: 8, SION: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, SW_MUX_CTL_PAD_GPIO_EMC_29, MUX_MODE: 8, SION: 1);

    // Input daisy chains: select GPIO_EMC path
    ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_DQS_FA_SELECT_INPUT, DAISY: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT0_SELECT_INPUT, DAISY: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT1_SELECT_INPUT, DAISY: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT2_SELECT_INPUT, DAISY: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_IO_FA_BIT3_SELECT_INPUT, DAISY: 1);
    ral::write_reg!(ral::iomuxc, iomuxc, FLEXSPI2_IPP_IND_SCK_FA_SELECT_INPUT, DAISY: 1);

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

    // FLSHCR1/2 are array registers — use named offsets from RAL field modules.
    // FLSHCR1 A1/A2: TCSH=1 cycle CS hold, TCSS=1 cycle CS setup
    let flshcr1: u32 = (1 << ral::flexspi::FLSHCR1::TCSH::offset)
        | (1 << ral::flexspi::FLSHCR1::TCSS::offset);
    flexspi2.FLSHCR1[0].write(flshcr1);
    flexspi2.FLSHCR1[1].write(flshcr1);
    // FLSHCR2 A1/A2: AWRSEQID=6 (QPI write), ARDSEQID=5 (QPI read)
    let flshcr2: u32 = (6 << ral::flexspi::FLSHCR2::AWRSEQID::offset)
        | (5 << ral::flexspi::FLSHCR2::ARDSEQID::offset);
    flexspi2.FLSHCR2[0].write(flshcr2);
    flexspi2.FLSHCR2[1].write(flshcr2);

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
