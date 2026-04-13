//! Detects and tests PSRAM on the Teensy 4.1.
//!
//! Initializes FlexSPI2 PSRAM, then demonstrates accessing typed
//! PSRAM-backed buffers via [`psram_bss!`] and [`psram_data!`].
//! Blinks the LED to indicate the result:
//!
//! - **Single flash**: PSRAM initialized and all tests passed
//! - **Panic**: PSRAM init failed or a test failed

#![no_std]
#![no_main]

use teensy4_bsp as bsp;
use teensy4_panic as _;
use teensy4_psram::{initialize_psram, psram_bss, psram_data, PsramPins};

use bsp::{board, hal::timer::Blocking};

const FLASH_MS: u32 = 150;
const LONG_PAUSE_MS: u32 = 1000;

psram_bss! {
    static BUFFER: [u8; 1024];
}

// When built with size-16mb, allocate an extra 8 MB so that the total
// exceeds 8 MB. If this binary is flashed to a Teensy with only 8 MB
// of PSRAM, initialize_psram will return SectionOverflow and panic.
#[cfg(feature = "size-16mb")]
psram_bss! {
    static _OVERFLOW_GUARD: [u8; 8 * 1024 * 1024];
}

const fn make_pattern() -> [u8; 256] {
    let mut p = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        p[i] = i as u8;
        i += 1;
    }
    p
}

psram_data! {
    static PATTERN: [u8; 256] = make_pattern();
}

#[bsp::rt::entry]
fn main() -> ! {
    let board::Resources {
        pit,
        pins,
        mut gpio2,
        flexspi2,
        ..
    } = board::t41(board::instances());
    let led = board::led(&mut gpio2, pins.p13);
    let mut delay = Blocking::<_, { board::PERCLK_FREQUENCY }>::from_pit(pit.0);

    let psram_pins = PsramPins {
        p48: pins.p48,
        p49: pins.p49,
        p50: pins.p50,
        p51: pins.p51,
        p52: pins.p52,
        p53: pins.p53,
        p54: pins.p54,
    };

    // Initialize PSRAM: copies .psram.data from flash, zero-fills .psram.bss
    let token = initialize_psram(flexspi2, psram_pins, Default::default())
        .expect("PSRAM init failed");

    // When built with size-16mb, claim the overflow guard so the linker
    // retains it. This ensures the .psram.bss section exceeds 8 MB,
    // triggering SectionOverflow on hardware with only 8 MB.
    #[cfg(feature = "size-16mb")]
    let _ = _OVERFLOW_GUARD.take(token).unwrap();

    // --- Test psram_bss! with .take() (exclusive mutable access) ---

    let buf: &'static mut [u8; 1024] = BUFFER.take(token).unwrap();

    // Verify the buffer was zero-initialized
    assert!(buf.iter().all(|&b| b == 0), "PSRAM buffer not zeroed");

    // Write a test pattern and verify
    for (i, byte) in buf.iter_mut().enumerate() {
        *byte = (i & 0xFF) as u8;
    }
    for (i, byte) in buf.iter().enumerate() {
        assert_eq!(*byte, (i & 0xFF) as u8, "PSRAM readback mismatch");
    }

    // --- Test psram_data! with .get() (shared immutable access) ---

    let pattern: &'static [u8; 256] = PATTERN.get(token).unwrap();

    // Verify the data was copied from flash correctly
    for (i, byte) in pattern.iter().enumerate() {
        assert_eq!(*byte, i as u8, "PSRAM initialized data mismatch");
    }

    // Demonstrate idempotent .get() — returns the same reference
    let pattern2: &'static [u8; 256] = PATTERN.get(token).unwrap();
    assert!(
        core::ptr::eq(pattern, pattern2),
        "get() returned different pointer"
    );

    // Blink to indicate success
    loop {
        led.set();
        delay.block_ms(FLASH_MS);
        led.clear();
        delay.block_ms(LONG_PAUSE_MS);
    }
}
