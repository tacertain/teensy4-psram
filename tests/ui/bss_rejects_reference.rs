use teensy4_psram::psram_bss;

psram_bss! {
    static BAD: &'static u32;
}

fn main() {}
