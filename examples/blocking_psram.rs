//! Detects and tests PSRAM on the Teensy 4.1.
//!
//! Initializes FlexSPI2 PSRAM, then demonstrates accessing typed
//! PSRAM-backed buffers via [`psram_bss!`] and [`psram_data!`].
//! Blinks the LED to indicate the result:
//!
//! - **LED off**: no PSRAM detected
//! - **Single flash**: PSRAM initialized and all tests passed
//! - **Panic**: a test failed

#![no_std]
#![no_main]

use teensy4_bsp as bsp;
use teensy4_panic as _;
use teensy4_psram::{initialize_psram, psram_bss, psram_data};

use bsp::{board, hal::timer::Blocking};

const FLASH_MS: u32 = 150;
const LONG_PAUSE_MS: u32 = 1000;

psram_bss! {
    static BUFFER: [u8; 1024];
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

    // Initialize PSRAM: copies .psram.data from flash, zero-fills .psram.bss
    let token = match initialize_psram(flexspi2, Default::default()) {
        Ok(token) => token,
        Err(_) => {
            led.clear();
            loop {
                cortex_m::asm::wfi();
            }
        }
    };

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
