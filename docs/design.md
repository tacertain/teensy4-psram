# Design: Zero-Initialized PSRAM Statics

## 1. Motivation

The primary use case for PSRAM is large mutable buffers (audio, DMA, frame
buffers) that start zeroed. Storing initializer data in flash for these
buffers wastes flash space for a region that will be overwritten anyway.

This crate uses a `.psram.bss` linker section: VMA in PSRAM, no LMA. Zero
flash cost. Mutability is explicit — the macro syntax is `static NAME: TYPE;`
with no initializer expression, and callers get a one-shot `&'static mut T`
rather than a handle that hides the mutable access.

---

## 2. Design Goals

| Goal | Rationale |
|------|-----------|
| Zero-initialized only | Eliminates flash LMA overhead; matches primary use case |
| Safe mutable access | No aliasing; initialization proof via token |
| Idiomatic Rust | Follow established embedded patterns (`static_cell`) |
| Easy to use | Minimal boilerplate for the common case (large mutable buffers) |
| No flash cost | `.psram.bss` section has VMA in PSRAM, no LMA |
| Required size declaration | Cargo feature selects PSRAM capacity; no silent default |
| Standalone crate | Versioned independently from the BSP |

---

## 3. Crate Structure

**teensy4-bsp responsibilities:**
- FlexSPI2 clock initialization in `prepare_clocks_and_power`
- Return `FLEXSPI2` and `IOMUXC` instances in `board::Resources`

**teensy4-psram responsibilities:**
- All PSRAM types: `PsramCell<T>`, `PsramRegion<T>`, `PsramToken`, `PsramConfig`
- `psram_bss!` macro
- `initialize_psram` function (hardware init, zero-fill)
- Linker script generation (`psram.x`) via `build.rs`
- Size selection via Cargo features

**Dependency graph:**
```
application
  ├── teensy4-bsp    (board init, clock setup, returns FLEXSPI2)
  └── teensy4-psram  (PSRAM init and typed access)
        └── imxrt-ral (register access)
```

`teensy4-psram` does **not** depend on `teensy4-bsp`. It only needs
`imxrt-ral` for FlexSPI2 and IOMUXC register access.

---

## 4. API Design

### 4.1 Macro: `psram_bss!`

```rust
use teensy4_psram::psram_bss;

psram_bss! {
    static BUFFER: [u8; 1024];
    pub static SHARED_BUF: [u8; 4096];
    pub(crate) static INTERNAL_BUF: [u8; 512];
}
```

- **No `= expr` initializer.** Syntax is `static NAME: TYPE;` — no
  assignment. This eliminates the flash-copy path entirely.
- **Name signals behavior.** `bss` is universally understood in embedded
  to mean "zero-initialized, no load image."
- **Visibility supported.** `pub`, `pub(crate)`, etc. are accepted.
- **`static mut` is rejected.** The macro only accepts `static`.

### 4.2 Access: One-Shot `&'static mut T`

```rust
use teensy4_psram::{psram_bss, initialize_psram};

psram_bss! {
    static BUFFER: [u8; 1024];
}

fn main() -> ! {
    let board::Resources { flexspi2, .. } = board::t41(board::instances());

    let token = initialize_psram(flexspi2, Default::default())
        .expect("PSRAM not detected");

    // One-shot: first call returns Some, subsequent calls return None.
    let buf: &'static mut [u8; 1024] = BUFFER.take(token).unwrap();

    // User decides what to do with the &'static mut:
    //   - Keep for exclusive access (most common).
    //   - Downgrade: let shared: &'static [u8; 1024] = buf;
    //   - Wrap in Mutex for shared interior mutability.
    //   - Use as raw memory: buf.as_mut_ptr() for FFI/allocators.
    buf.fill(0xAA);

    loop {}
}
```

The one-shot `&'static mut T` pattern is the most ergonomic for the primary
use case (exclusive mutable access to large buffers). Users who need raw
memory for allocators or FFI can use the returned reference directly —
`&'static mut [u8; N]` is already raw access, no separate API needed.


### 4.3 Token: `PsramToken`

`PsramToken` is zero-sized and `Copy`. It proves PSRAM has been initialized
(hardware configured, `.psram.bss` zeroed). Required by `.take()` so that
PSRAM statics cannot be accessed before initialization.

`initialize_psram` returns `PsramToken` directly (not a `Psram` handle).
AHB bus settings are configured at init time only — no runtime
reconfiguration API.

---

## 5. PSRAM Size: Required Cargo Features

The PSRAM size is selected via mutually exclusive Cargo features. There is
**no default** — the user must explicitly choose their hardware configuration.

```toml
# Application's Cargo.toml
[dependencies]
teensy4-psram = { path = "../teensy4-psram", features = ["size-8mb"] }
```

**Crate features:**

```toml
# teensy4-psram/Cargo.toml
[features]
size-8mb = []
size-16mb = []
```

**build.rs uses the feature to generate the linker script:** No static
`psram.x` file in the repo. The generated script looks like this (shown
for `size-8mb`):

```
MEMORY {
    PSRAM (rwx) : ORIGIN = 0x70000000, LENGTH = 8M
}

SECTIONS {
    .psram.bss (NOLOAD) : {
        __spsram_bss = .;
        *(.psram.bss .psram.bss.*)
        __epsram_bss = .;
    } > PSRAM
} INSERT AFTER .uninit
```

Key properties:
- `(NOLOAD)` — no flash LMA. Zero flash cost.
- `INSERT AFTER .uninit` — requires `t4link.x` (from `imxrt-rt`) to define
  a `.uninit` output section.
- Linker symbols `__spsram_bss` / `__epsram_bss` used by `initialize_psram`
  to know what region to zero-fill.

**Link ordering:** `build.rs` emits `cargo:rustc-link-arg=-T<path>/psram.x`
with the full path to the generated file in `$OUT_DIR`. Since `t4link.x` is
passed via RUSTFLAGS in `.cargo/config.toml`, Cargo processes it before
`rustc-link-arg` values from `build.rs`, ensuring `FLASH` and `.uninit` are
defined before `psram.x` references them.

---

## 6. Initialization

`initialize_psram` configures FlexSPI2 hardware, detects PSRAM, zero-fills
`.psram.bss`, applies AHB config, and returns `PsramToken`.

The function signature is safe (not `unsafe`): consuming `FLEXSPI2` prevents
double-init, and `PsramToken` prevents premature PSRAM access.

**Performance note:** Zeroing uses `core::ptr::write_bytes` (compiles to
`memset`). Only the `.psram.bss` section is zeroed — startup cost is
proportional to declared statics, not total PSRAM capacity.

---

## 7. Safety Analysis

### 7.1 Soundness of `&'static mut T` from zeroed memory

1. **Memory is zeroed.** `initialize_psram` calls `write_bytes(ptr, 0, len)`
   on `.psram.bss` before returning `PsramToken`. The token is the only way
   to call `.take()`, so zeroing is guaranteed before access.

2. **`T` is zero-valid.** Enforced by documentation for now. See 7.4 below.

3. **No aliasing.** `AtomicBool` compare-exchange ensures exactly one caller
   gets the `&'static mut T`. The `'static` lifetime is sound because the
   storage is a true static in PSRAM.

### 7.2 Interrupt safety

`AtomicBool::compare_exchange` with `AcqRel`/`Acquire` is interrupt-safe on
ARMv7-M. If an interrupt handler and main both call `.take()`, exactly one
succeeds.

### 7.3 LDREX/STREX on PSRAM

The `AtomicBool` lives in DTCM (normal RAM), not PSRAM. FlexSPI2-mapped
memory may not support exclusive-monitor instructions. The nested-static
trick in the macro ensures `PsramCell` (with `AtomicBool`) lands in `.bss`
(DTCM) while `PsramRegion` lands in `.psram.bss` (PSRAM).

`PsramRegion<T>` is the actual storage: a `repr(transparent)` wrapper around
`MaybeUninit<T>` placed in `.psram.bss` by the `#[link_section]` attribute.
`PsramCell<T>` is the user-facing handle: it holds a raw pointer to the
`PsramRegion` and an `AtomicBool` taken flag, and is what the `psram_bss!`
macro exposes as the named static. Because `PsramCell` is a separate object
in normal RAM, all atomic operations stay in DTCM and the PSRAM region is
only accessed through the `&'static mut T` returned by `.take()`.

### 7.4 Zero-Safety

Zero-safety (ensuring `T` is valid when all bytes are `0x00`) is enforced
by **documentation only** for now. The `take()` method documents that the
caller must ensure `T` is zero-valid. Types like `NonZeroU32` or `&T`
would be unsound.

A `Zeroable` trait
(either our own or via `bytemuck`) can be added later as an optional
compile-time check. See [Appendix A](#appendix-a-zeroable-future-work) .

---

## Appendix A: Zeroable Future Work

`take()` currently does not enforce zero-safety - it's by documentation only. A future
version could add a `Zeroable` trait bound as an optional compile-time check.

### Option 1: Roll our own trait

```rust
/// # Safety
/// All-zero bytes must be a valid bit pattern for `T`.
pub unsafe trait Zeroable {}

unsafe impl Zeroable for u8 {}
unsafe impl Zeroable for u16 {}
unsafe impl Zeroable for u32 {}
unsafe impl Zeroable for u64 {}
unsafe impl Zeroable for i8 {}
// ... etc.
unsafe impl<T: Zeroable, const N: usize> Zeroable for [T; N] {}
```

Then the `take` signature becomes:

```rust
pub fn take(&self, _token: PsramToken) -> Option<&'static mut T>
where
    T: Zeroable,
```

### Option 2: Depend on `bytemuck`

`bytemuck::Zeroable` is a well-known, widely-implemented trait with the same
semantics. Adding `bytemuck` as an optional dependency behind a Cargo feature
(e.g. `features = ["bytemuck"]`) avoids forcing the dependency on users who
don't need it:

```toml
[features]
bytemuck = ["dep:bytemuck"]

[dependencies]
bytemuck = { version = "1", optional = true }
```
