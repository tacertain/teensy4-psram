use core::num::NonZeroU32;
use teensy4_psram::psram_bss;

psram_bss! {
    static BAD: NonZeroU32;
}

fn main() {}
