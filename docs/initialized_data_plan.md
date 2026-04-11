# Plan: Initialized (Non-Zero) PSRAM Data

## 1. Problem

The current [`design.md`](design.md) only supports zero-initialized PSRAM
statics. Several review questions collapse into one underlying concern —
**should the crate support PSRAM statics with user-supplied initial
contents?** — because:

- Read-only PSRAM data is only useful if it has meaningful contents, i.e.
  a non-zero initializer.
- "Non-zero initializers" *is* that question, stated directly.
- `static_cell::ConstStaticCell` and `.get()` vs `.take()` only become
  interesting once there is initialized data worth sharing.

This plan consolidates those into a single design problem with a
recommended solution.

## 2. Goals

1. **Support initialized PSRAM statics.** Users can declare PSRAM-backed
   statics whose initial contents come from a real Rust expression, not
   just zero-fill.
2. **Support read-only *and* read-write access.** Initialized data may be
   a lookup table (shared, read-only) or a state block (exclusive,
   mutable). Both must work through a coherent API.
3. **Preserve zero-flash-cost for `psram_bss!`.** Adding an
   initialized-data path must not erode the "no LMA, no flash overhead"
   guarantee that today's zero-init macro provides. It must be impossible
   to accidentally burn flash when what you wanted was `psram_bss!`.
4. **Small surface area.** Reuse `PsramCell<T>`, `PsramToken`, and
   `initialize_psram` rather than introducing parallel type stacks.
5. **Preserve safety invariants.** Init-before-use via `PsramToken`, no
   aliasing, atomics kept in DTCM for performance.

### 2.1 Non-goals

- Arbitrary per-static placement control.
- Partially-initialized data (a mix of init and uninit fields).
- Runtime re-initialization.
- Lifetime narrower than `'static`.

## 3. Use cases

Three scenarios from review motivate initialized PSRAM data. All three
assume the user has already concluded that on-chip RAM (DTCM/OCRAM) is
too small for the data in question.

| # | Scenario | Access | Data shape |
|---|---|---|---|
| 1 | Large read-only table; XiP code competes with CPU reads on FlexSPI1 | Shared `&'static T` | Non-zero, immutable |
| 2 | Large read-only table; DMA competes with CPU reads on FlexSPI1 | Shared `&'static T` | Non-zero, immutable |
| 3 | State block with compile-time defaults, edited at runtime | Exclusive `&'static mut T` | Non-zero, mutable |

The shared-access cases (1 and 2) are the ones the current design
cannot express at all. Case 3 can technically be done today by taking a
zero-init buffer and filling it at startup, but the defaults then live
as code rather than as data, which is clumsy.

## 4. Coherent design options

Rather than enumerate every orthogonal sub-choice, this section
presents three complete, coherent designs that each answer every
sub-question at once. §5 picks one.

### Option A — Twin macros, shared cell type, dual accessors

- **Macros.** Keep `psram_bss!` unchanged. Add a sibling `psram_data!`
  that takes an initializer expression and places storage in a new
  `.psram.data` linker section (LMA in flash, VMA in PSRAM).
- **Cell type.** A single `PsramCell<T>` backs both macros. The cell
  holds a raw pointer to PSRAM; it is agnostic to how the storage got
  initialized.
- **Accessors.** `PsramCell<T>` grows a `.get(token) -> Option<&'static T>`
  method alongside the existing `.take(token) -> Option<&'static mut T>`.
  An internal tri-state flag enforces Rust's borrow rules at runtime:
  take is exclusive and one-shot, get is shared and idempotent, and the
  two modes are mutually exclusive per cell.
- **Linker.** `.psram.data` is a LOAD section with LMA in FLASH and VMA
  in PSRAM. `.psram.bss` is unchanged. `initialize_psram` gains a
  LMA→VMA copy loop alongside the zero-fill.

Declaration and use:

```rust
psram_bss!  { static SCRATCH: [u8; 1_048_576]; }
psram_data! {
    static SINE: [i16; 4096]  = generate_sine_table();
    static CFG:  Config       = Config::factory_defaults();
}

let token = initialize_psram(flexspi2, Default::default())?;

let scratch: &'static mut [u8; 1_048_576] = SCRATCH.take(token).unwrap();
let sine:    &'static [i16; 4096]         = SINE.get(token).unwrap();
let cfg:     &'static Config              = CFG.get(token).unwrap();
```

### Option B — Unified `psram_static!` macro

- **Macros.** Replace (or deprecate) `psram_bss!` with a single
  `psram_static!` that dispatches on the presence of an initializer
  expression or an explicit `#[zeroed]` attribute.
- **Cell type and accessors.** Same as Option A.
- **Linker.** Same as Option A.

Declaration:

```rust
psram_static! {
    #[zeroed] static SCRATCH: [u8; 1_048_576];
    static SINE: [i16; 4096] = generate_sine_table();
    static CFG:  Config      = Config::factory_defaults();
}
```

### Option C — Build on `static_cell::ConstStaticCell`

- **Macros.** Single `psram_static!` macro that reuses Rust's own static
  syntax. Users wrap mutable data in
  [`static_cell::ConstStaticCell`](https://docs.rs/static_cell/); the
  macro places the wrapper in PSRAM.
- **Cell type.** No `PsramCell` — the user's type (possibly wrapping
  `ConstStaticCell`) *is* the cell.
- **Accessors.** `.get(token) -> &'static T`. For mutable access, call
  `ConstStaticCell::take()` on the returned reference.
- **Linker.** Same `.psram.data` / `.psram.bss` split; placement via
  `#[link_section]` on the generated statics.

Declaration:

```rust
use core::cell::RefCell;
use static_cell::ConstStaticCell;

psram_static! {
    static SINE: [i16; 4096] = generate_sine_table();
    static SCRATCH: ConstStaticCell<[u8; 1_048_576]> =
        ConstStaticCell::new([0; 1_048_576]);
}

let sine = SINE.get(token);
let scratch: &'static mut [u8; 1_048_576] = SCRATCH.get(token).take();
```

### Comparison

| Criterion | A: Twin macros | B: Unified | C: static_cell |
|---|---|---|---|
| Flash cost visible at declaration site | **Yes** (macro name) | Partial (`#[zeroed]`) | No |
| Zero-cost for bss is *structural* | **Yes** (`NOLOAD`) | Yes (`NOLOAD`) | No (compiler optimization) |
| Backward compatible with existing `psram_bss!` code | **Yes** | No | No |
| Code in this crate | +1 macro, +accessor | +syntax, +accessor | Less (leans on `static_cell`) |
| Atomics stay in fast DTCM | Yes | Yes | **No** — `ConstStaticCell`'s atomic lives in PSRAM (slow) |
| Read-only vs read-write is a call-site decision | **Yes** | Yes | No (type-site, via `ConstStaticCell`) |

## 5. Recommendation

**Adopt Option A: twin macros, shared cell type, dual accessors.**

### 5.1 Rationale

**Why Option A over B.** The flash-cost distinction is load-bearing for
this crate's value proposition. Typing `psram_data!` vs `psram_bss!`
puts the decision in front of the user at the declaration site. A
`#[zeroed]` attribute is too easy to forget, and when forgotten the
only symptom is a mysteriously larger flash image — precisely the
problem this crate was built to avoid. The twin-macro approach also
means existing `psram_bss!` users need zero changes.

**Why Option A over C.** `static_cell` is tempting as a code-reduction
play, but three concerns disqualify it as the primary design:

1. **Fragile zero-cost guarantee.** `ConstStaticCell::new([0; N])`
   relies on a compiler optimization ("should be placed in .bss") to
   avoid a flash LMA. On a Teensy 4.1 with 8 MB PSRAM, a missed
   optimization silently burns megabytes of flash. Option A achieves
   the same guarantee *structurally* via `(NOLOAD)`.
2. **Atomic performance.** `ConstStaticCell` holds its `AtomicBool`
   inside the wrapped value, which means the atomic lives in PSRAM when
   the cell is placed there. While LDREX/STREX do work correctly on
   FlexSPI2-mapped PSRAM on the single-core i.MX RT1062 (see
   `design.md` §7.3 for the full analysis), PSRAM access has
   significantly higher latency than DTCM. Placing a CAS on the
   critical path of `.take()` in PSRAM is unnecessarily slow. The
   current design keeps atomics in single-cycle DTCM via a
   nested-static trick — that split is incompatible with
   `ConstStaticCell`'s layout.
3. **Placement tricks still required.** Even with `ConstStaticCell`,
   the macro still has to do `#[link_section]` work to get the storage
   into the right PSRAM section. The code-saving benefit mostly
   evaporates once that's accounted for.

**Why dual `.take()` + `.get()` accessors.** The XiP and DMA-contention
use cases genuinely need *multiple* consumers holding shared references
to the same PSRAM blob. A "downgrade-from-mut" approach forces an
artificial owner who takes once and distributes, which is awkward for
module-level data shared across unrelated components. The tri-state
flag costs one additional state and no code complexity.

**Why a single cell type.** `Zeroable` enforcement — the only reason to
consider splitting `PsramCell` into bss and data variants — does not
require separate types. The `psram_bss!` macro can enforce `T: Zeroable`
at the declaration site via a compile-time assertion in its expansion:

```rust
// Inside psram_bss! expansion (per static):
const _: () = {
    fn _assert_zeroable<T: Zeroable>() {}
    fn _check() { _assert_zeroable::<$ty>() }
};
```

This catches zero-safety violations when the static is declared, not
when `.take()` or `.get()` is called. `psram_data!` simply omits the
assertion, so its types are unconstrained. `PsramCell<T>` needs no
`Zeroable` bound on any method. One type, one docs page, one test
surface — and zero-safety is still enforced at compile time for bss
cells.

### 5.2 Cell implementation sketch

```rust
#[repr(u8)]
enum State {
    Untouched = 0,
    TakenMut = 1,
    TakenShared = 2,
}

pub struct PsramCell<T> {
    data: *const PsramRegion<T>,
    state: AtomicU8,
}

impl<T> PsramCell<T> {
    pub fn take(&self, _token: PsramToken) -> Option<&'static mut T> {
        self.state
            .compare_exchange(
                State::Untouched as u8,
                State::TakenMut as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok()?;
        // SAFETY: Untouched -> TakenMut CAS succeeded; no other take
        // or get has been or can be issued. Storage is initialized
        // (PsramToken proves .psram.bss was zeroed and .psram.data was
        // copied from flash).
        Some(unsafe { &mut *(self.data as *mut T) })
    }

    pub fn get(&self, _token: PsramToken) -> Option<&'static T> {
        match self.state.compare_exchange(
            State::Untouched as u8,
            State::TakenShared as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // SAFETY: Untouched -> TakenShared; no take can
                // succeed after this, so the shared reference is sound.
                Some(unsafe { &*(self.data as *const T) })
            }
            Err(actual) if actual == State::TakenShared as u8 => {
                // Already shared by a previous get(); idempotent.
                Some(unsafe { &*(self.data as *const T) })
            }
            Err(_) => None, // TakenMut: cannot hand out a shared ref.
        }
    }
}
```

### 5.3 Linker script additions

```
MEMORY {
    PSRAM (rwx) : ORIGIN = 0x70000000, LENGTH = 8M  /* or 16M */
}

SECTIONS {
    .psram.data : {
        __spsram_data = .;
        *(.psram.data .psram.data.*)
        __epsram_data = .;
    } > PSRAM AT > FLASH
    __sipsram_data = LOADADDR(.psram.data);

    .psram.bss (NOLOAD) : {
        __spsram_bss = .;
        *(.psram.bss .psram.bss.*)
        __epsram_bss = .;
    } > PSRAM
} INSERT AFTER .uninit
```

`.psram.data` is a real LOAD section: the linker stores a copy of the
initializer in flash (LMA) and expects the runtime to move it to PSRAM
(VMA). `.psram.bss` remains unchanged.

### 5.4 `initialize_psram` changes

```rust
pub fn initialize_psram(
    flexspi2: ral::flexspi::FLEXSPI2,
    config: PsramConfig,
) -> Result<PsramToken, PsramError> {
    // ... existing FlexSPI2 hardware init and detection ...

    extern "C" {
        static __spsram_bss:  u8;
        static __epsram_bss:  u8;
        static __spsram_data: u8;
        static __epsram_data: u8;
        static __sipsram_data: u8;
    }

    let bss_size  = /* __epsram_bss - __spsram_bss */;
    let data_size = /* __epsram_data - __spsram_data */;

    if bss_size + data_size > detected_bytes {
        return Err(PsramError::SectionOverflow { bss_size, data_size, detected_size: detected_bytes });
    }

    // Zero-fill .psram.bss (unchanged).
    if bss_size > 0 {
        unsafe { core::ptr::write_bytes(bss_start, 0u8, bss_size) };
    }

    // Copy .psram.data from flash LMA to PSRAM VMA (new).
    if data_size > 0 {
        unsafe {
            core::ptr::copy_nonoverlapping(
                &__sipsram_data as *const u8,
                &__spsram_data as *const u8 as *mut u8,
                data_size,
            );
        }
    }

    unsafe { apply_psram_ahb_config(&flexspi2, config) };
    Ok(PsramToken(()))
}
```

### 5.5 Safety argument

- **Initialization proof.** `PsramToken` is created only after both the
  zero-fill *and* the flash copy complete. `take()`/`get()` require the
  token, so no access to either section is possible before storage is
  valid.
- **Zero-validity.** Only applies to `psram_bss!` cells. The macro
  enforces `T: Zeroable` at compile time via an assertion in its
  expansion — the error appears at the declaration site if `T` is not
  zero-valid. `psram_data!` cells are initialized from a real Rust
  expression, so the compiler already enforces `T`'s validity invariants
  on the LMA copy. No `Zeroable` bound is needed on `PsramCell`'s
  methods.
- **Aliasing.** Tri-state CAS guarantees exactly one of {no access,
  exclusive mutable, shared immutable} for any cell at any time. The
  mutable path is one-shot; the shared path is idempotent; the two are
  mutually exclusive.
- **Atomics stay in DTCM.** `PsramCell` (with its `AtomicU8`) lives in
  DTCM via the existing nested-static trick. Only `PsramRegion` lands
  in `.psram.bss` / `.psram.data`. While LDREX/STREX would work
  correctly on PSRAM (see `design.md` §7.3), keeping atomics in
  single-cycle DTCM avoids unnecessary latency on the `.take()`/`.get()`
  critical path.
- **DMA coherency.** Unchanged — caller's responsibility when
  `PsramConfig::ahb_cacheable` is set.

## 6. Migration and phasing

`psram_bss!` users see no breaking changes. `PsramCell`'s internal
`AtomicBool` becomes an `AtomicU8`, but that's a private field. Adding
`.get()` is additive.

`PsramError::SectionOverflow` gains a new `data_size` field, which is
a breaking change. This crate is pre-1.0, so that's acceptable.

The work can ship in two phases if desired:

- **Phase 1 — accessors only.** Introduce the tri-state flag and
  `.get()` on `PsramCell<T>`. Works with existing zero-init data; gives
  users the "module-shared read-only zero-init buffer" pattern. Ship as
  a minor version bump.
- **Phase 2 — initialized data.** Add `psram_data!`, the `.psram.data`
  linker section, and the copy loop in `initialize_psram`. This is the
  phase that delivers the XiP / DMA-contention use cases.

Phase 1 has independent value but does not address the primary
motivation (read-only tables with meaningful contents). If both phases
land in one release, skip the split.

## 7. Open implementation questions

Minor, not worth expanding into full options:

1. **Section order.** `.psram.data` before `.psram.bss` or the reverse?
   No functional impact. Arbitrary; prefer `.psram.data` first to match
   the usual `.data`/`.bss` ordering.
2. **`SectionOverflow` shape.** Report combined or split sizes?
   Recommendation: split (`bss_size`, `data_size`, `detected_size`) for
   debuggability.
3. **`.get()` return type.** `Option<&'static T>` (for symmetry with
   `.take()`) or `&'static T` with a panicking contract?
   Recommendation: `Option`, for symmetry and to keep both accessors
   infallible at the type level.
4. **Section overflow check granularity.** Bss and data checked
   separately, or combined against `detected_bytes`? Recommendation:
   combined — the linker catches most overflows at build time, and the
   runtime check exists only as a safety net for the
   hardware-smaller-than-feature case.
