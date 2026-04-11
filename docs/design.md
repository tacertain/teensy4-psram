# Design: Zero-Initialized PSRAM Statics

## 1. Motivation

The primary use case for PSRAM is large mutable buffers (audio, DMA, frame
buffers) that start zeroed. Storing initializer data in flash for these
buffers wastes flash space for a region that will be overwritten anyway.

This crate uses a `.psram.bss` linker section: VMA in PSRAM, no LMA. Zero
flash cost. Mutability is explicit — the macro syntax is `static NAME: TYPE;`
with no initializer expression, and callers get a one-shot `&'static mut T`
rather than a handle that hides the mutable access.

### 1.1 Read-only PSRAM data: why we don't support it (yet)

A natural follow-up question is whether the crate should also support
*read-only* PSRAM statics — i.e. constant data stored in PSRAM that the
application reads but never writes. There are legitimate scenarios where
moving read-only data *off flash* is valuable:

- **Execute-in-place (XiP) bandwidth.** When code runs directly from flash
  via FlexSPI1, every CPU read of flash-resident data contends with
  instruction fetches on the same interface, potentially thrashing the
  FlexSPI cache. Moving read-only data off flash frees FlexSPI1 cycles for
  instruction fetch. `teensy4-bsp`'s default runtime does not impose XiP,
  but `imxrt-rt` supports an XiP runtime where this matters.
- **DMA contention with flash.** If a DMA engine is streaming from flash
  (for example, audio samples to SAI), simultaneous CPU reads of other
  flash-resident data contend on the FlexSPI1 interface and can disrupt
  smooth playback. Relocating CPU-read data avoids the contention.

Crucially, "off flash" does **not** automatically mean "into PSRAM". On-chip
RAM (DTCM/OCRAM) is usually a better choice when the data fits — it is much
faster than PSRAM and does not require FlexSPI2 init. PSRAM is only the
right answer when the read-only blob is too large for on-chip RAM. This is
a narrower case than "large mutable buffer", which is why v1 scopes to
mutable zero-init only. The open question of adding read-only support is
tracked in [§8.1](#81-should-we-support-read-only-psram-statics).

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

The `AtomicBool` lives in DTCM (normal RAM), not PSRAM. This is a
**performance** choice, not a correctness requirement. LDREX/STREX do
work correctly on FlexSPI2-mapped PSRAM for single-core thread-vs-interrupt
atomics on the i.MX RT1062. The analysis below explains why.

**Why LDREX/STREX work on PSRAM (single-core i.MX RT1062).**

The Cortex-M7 local exclusive monitor is a simple one-bit flag inside
the CPU core (DDI 0489, Ch. 5). It is not address-tagged — it does not
care which memory region the LDREX/STREX targets. The flag tracks
whether an exclusive sequence is in progress, not where:

1. LDREX sets the flag to Exclusive.
2. STREX checks the flag: if Exclusive, performs the store and returns 0
   (success); if Open, returns 1 (failure) without storing.
3. Exception entry clears the flag. This is what invalidates a
   main-thread LDREX/STREX pair when an ISR preempts between them.

On a single-core SoC, only this local monitor is consulted for
Non-shareable Normal memory (ARMv7-M ARM DDI 0403E.e, §A3.4.4). No
bus-level or peripheral-level exclusive monitor is needed. The fact that
the FlexSPI2 AHB slave and the bus matrix have no exclusive monitor
(IMXRT1060RM, Ch. 3 and Ch. 27) is irrelevant — external monitors only
matter for multi-core exclusives.

Two conditions must hold:

- The PSRAM region must be mapped as **Normal** memory type. LDREX/STREX
  on Device or Strongly-ordered memory is UNPREDICTABLE in ARMv7-M
  (DDI 0403E.e, §A3.4.5). The Cortex-M7 default memory map classifies
  0x6000_0000–0x9FFF_FFFF as Normal (Write-through), so this holds
  unless the MPU overrides it to a non-Normal type.
- The region must be **Non-shareable**. If configured as Shareable, the
  architecture requires a global monitor that this SoC does not have,
  and STREX would always fail.

Both conditions are met by the default memory map and by any reasonable
MPU configuration for PSRAM.

**Note on DMA.** LDREX/STREX do not protect against DMA races. DMA is a
separate bus master, and without a global monitor, the local monitor
cannot detect DMA writes. This is not a concern here — Rust atomics
protect same-core thread/interrupt concurrency, not DMA coherency.

**Why we keep atomics in DTCM anyway.** DTCM is single-cycle access.
PSRAM access goes through FlexSPI2 with significantly higher latency.
Placing an `AtomicBool` CAS on the critical path of `.take()` in PSRAM
would be functionally correct but unnecessarily slow. The nested-static
trick keeps atomics fast at no cost.

**References:**

| Document | ID | Sections |
|---|---|---|
| ARMv7-M Architecture Reference Manual | DDI 0403E.e | A3.4.1, A3.4.3, A3.4.4, A3.4.5 |
| Cortex-M7 Technical Reference Manual | DDI 0489D | Ch. 5 (exclusive monitor) |
| i.MX RT1060 Processor Reference Manual | IMXRT1060RM Rev 3 | Ch. 2 (memory map), Ch. 3 (bus), Ch. 27 (FlexSPI) |

**Layout.** `PsramRegion<T>` is the actual storage: a `repr(transparent)`
wrapper around `MaybeUninit<T>` placed in `.psram.bss` by the
`#[link_section]` attribute. `PsramCell<T>` is the user-facing handle: it
holds a raw pointer to the `PsramRegion` and an `AtomicBool` taken flag,
and is what the `psram_bss!` macro exposes as the named static. Because
`PsramCell` is a separate object in normal RAM, all atomic operations
stay in DTCM and the PSRAM region is only accessed through the
`&'static mut T` returned by `.take()`.

### 7.4 Zero-Safety

Zero-safety (ensuring `T` is valid when all bytes are `0x00`) is enforced
by **documentation only** for now. The `take()` method documents that the
caller must ensure `T` is zero-valid. Types like `NonZeroU32` or `&T`
would be unsound.

The preferred path for compile-time enforcement is a `Zeroable` trait
bound checked in the `psram_bss!` macro expansion, not on `PsramCell`'s
methods. The macro can emit a compile-time assertion per static:

```rust
const _: () = {
    fn _assert_zeroable<T: Zeroable>() {}
    fn _check() { _assert_zeroable::<$ty>() }
};
```

This catches zero-safety violations at the declaration site. The
`Zeroable` trait itself can come from `bytemuck` (optional dependency)
or be rolled in-crate. See [Appendix A](#appendix-a-zeroable-future-work)
for details on both options.

---

## 8. Open Questions

The following questions were raised during review and are intentionally
unresolved by the current design. They are recorded here so future work
has the full context behind each decision.

### 8.1 Should we support read-only PSRAM statics?

**Context.** [§1.1](#11-read-only-psram-data-why-we-dont-support-it-yet)
describes the scenarios (XiP bandwidth, DMA contention) where moving
read-only data off flash into PSRAM is worthwhile. The current API only
produces `&'static mut T`, which is awkward for "module-global read-only
table" use cases where multiple callers want to borrow the same data.

**Options.**

1. **User downgrades.** Callers can already take `&'static mut T` once and
   coerce it to `&'static [u8; N]`. This is simple and requires no API
   change, but it only works when a single component "owns" the take and
   then hands shared references around — it does not naturally model a
   table that several independent modules want to read.

2. **Add `.get(token) -> &'static T`.** A second accessor on `PsramCell<T>`
   that issues shared references instead of a one-shot `&'static mut`.
   Small API surface addition. Open sub-question: should `get` and `take`
   be mutually exclusive (calling `get` burns the one-shot flag), or
   coexist (any number of `get`s are allowed, but then `take` must be
   forbidden)? The cleanest invariant is probably "once you call `get`,
   `take` always returns `None`, and vice versa".

3. **Separate cell type / macro for read-only.** e.g. a `psram_ro!` macro
   that creates a `PsramRoCell<T>` exposing only `.get()`. More code, but
   the read-only-ness is visible at the declaration site.

4. **Non-zero read-only data.** If the read-only data is meaningfully
   non-zero (e.g. a lookup table), we additionally need to solve the
   initializer problem from §8.2 — a `.psram.bss`-only design cannot store
   non-zero read-only data without a runtime copy from flash.

**Status.** Deferred until a user of this crate has a concrete need.
Option 2 is the most likely path if we add support, possibly together
with §8.2.

### 8.2 Should we support non-zero initializers?

**Context.** The current design deliberately rules out non-zero
initializers: the macro syntax is `static NAME: TYPE;` (no `= expr`) and
storage lives in `.psram.bss` (NOLOAD). Adding non-zero support
reintroduces the flash-overhead problem for statics that are genuinely
non-zero, but may be necessary for the read-only use cases in §8.1.

**Options.**

1. **Never support.** Keep the crate scope tight. Users who need non-zero
   initial contents can take an `&'static mut T` from a zero-init buffer
   and fill it at startup (from flash-resident const data, from a file,
   etc.). Simplest, and matches v1.

2. **Add a second macro `psram_data!`.** Explicit opt-in; users reaching
   for it know they are paying flash cost. `build.rs` grows a `.psram.data`
   section with LMA in flash and VMA in PSRAM, and `initialize_psram`
   grows a copy loop (LMA → VMA) alongside the existing zero-fill.

3. **Unified macro with attribute.** A single `psram_static!` macro that
   dispatches on the presence of an initializer (or an explicit `#[zeroed]`
   attribute) to choose between `.psram.bss` and `.psram.data`:

   ```rust
   psram_static! {
       #[zeroed] static Z_BUF: [u8; 1024];              // .psram.bss
       static TABLE: [u32; 256] = precomputed_table();  // .psram.data
   }
   ```

   Most ergonomic, largest API surface, most room for surprise (users may
   not notice the flash cost of the non-`#[zeroed]` variant).

**Status.** Not planned for v1. If adopted later, option 2 is the
lowest-risk path; option 3 is the most ergonomic.

### 8.3 Should we build on `static_cell::ConstStaticCell` instead of our own `PsramCell`?

**Context.** Reviewer suggestion: rather than writing our own one-shot
cell type, layer on top of
[`static_cell::ConstStaticCell`](https://docs.rs/static_cell/latest/static_cell/struct.ConstStaticCell.html).
Users would write:

```rust
psram_static! {
    static RO_BUF: [u8; 1024] = [0; 1024];
    static RW_BUF: ConstStaticCell<[u8; 1024]> = ConstStaticCell::new([0; 1024]);
}

let ro: &'static [u8; 1024] = RO_BUF.get(token);
let rw_cell: &'static ConstStaticCell<[u8; 1024]> = RW_BUF.get(token);
let rw: &'static mut [u8; 1024] = rw_cell.take();
```

`get()` always returns a shared reference; mutability becomes an
inner-type decision (wrap in `ConstStaticCell` for mutable, don't for
read-only). `ConstStaticCell::take()` already implements the one-shot
`&'static mut` flag, so we would not need our own `AtomicBool` / `PsramCell`.

**Advantages.**

- Read-only and read-write share a single macro; mutability is declared
  at the type site, not with a keyword the macro has to parse.
- Less code in this crate — `ConstStaticCell` is already audited and
  widely used.
- Naturally answers §8.1 (read-only access is the default) and §8.2 (the
  initializer syntax is just a regular static initializer).

**Disadvantages.**

- `ConstStaticCell::new([0; N])` relies on a compiler optimization to
  avoid a flash LMA copy of the zero array. The `static_cell` docs
  [note this optimization exists](https://docs.rs/static_cell/latest/static_cell/struct.ConstStaticCell.html)
  ("If your values are all zero initialized, the resulting ConstStaticCell
  should be placed in .bss, not taking flash space for initialization
  either"), but relying on a "should" is more fragile than an explicit
  `(NOLOAD)` section. On a Teensy 4.1 with 8 MB PSRAM, a missed
  optimization means megabytes of zeros burned into flash.
- `.psram.bss` placement via `#[link_section]` would still be needed —
  `ConstStaticCell`'s storage would have to land in the PSRAM section,
  which means the macro is still doing placement work.
- LDREX/STREX concerns from §7.3: `ConstStaticCell`'s internal
  `AtomicBool` would need to live in DTCM, not PSRAM. Either we rely on
  `ConstStaticCell` being split-able that way (it isn't), or we fall back
  to our own nested-static trick, at which point much of the code-saving
  benefit disappears.

**Status.** Current design prefers explicit `.psram.bss` placement and
its own `PsramCell` precisely because the "zero in flash" guarantee
needs to be structural, not optimization-dependent. Worth revisiting if
§8.1 or §8.2 is adopted — the `ConstStaticCell` pattern becomes more
attractive once non-zero initializers are in scope, because the flash-LMA
discussion becomes "you opted in" rather than "you got it silently".

### 8.4 Compile-time `Zeroable` enforcement

See [§7.4](#74-zero-safety) and [Appendix A](#appendix-a-zeroable-future-work).
The current stance is documentation-only. The preferred approach is to
enforce `T: Zeroable` inside the `psram_bss!` macro expansion rather than
on `PsramCell`'s methods. This keeps `PsramCell` unconstrained — important
if a future `psram_data!` macro (§8.2) reuses the same cell type for
initialized data that does not need `Zeroable`. The trait itself would
most likely come from `bytemuck::Zeroable` (which also provides
`#[derive(Zeroable)]` for user structs) behind an optional Cargo feature.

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
