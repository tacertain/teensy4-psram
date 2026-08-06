//! Detects PSRAM capacity and blinks the LED to report it.
//!
//! Flashes the LED N times to indicate the detected PSRAM size,
//! where N is the power-of-two exponent in megabytes:
//!
//! - **Panic**: no PSRAM detected (0 MB)
//! - **0 flashes** (long pause only): 1 MB
//! - **1 flash**: 2 MB
//! - **2 flashes**: 4 MB
//! - **3 flashes**: 8 MB
//! - **4 flashes**: 16 MB

#![no_std]
#![no_main]

use teensy4_bsp as bsp;
use teensy4_panic as _;
use teensy4_psram::{initialize_psram, PsramPins};

use bsp::{board, hal::timer::Blocking};

const FLASH_MS: u32 = 250;
const GAP_MS: u32 = 250;
const LONG_PAUSE_MS: u32 = 2000;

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

    let token = initialize_psram(flexspi2, psram_pins, Default::default())
        .expect("No PSRAM detected");

    let flashes = token.size_mb().trailing_zeros();

    loop {
        for _ in 0..flashes {
            led.set();
            delay.block_ms(FLASH_MS);
            led.clear();
            delay.block_ms(GAP_MS);
        }
        delay.block_ms(LONG_PAUSE_MS);
    }
}
