# `teensy4-psram` Examples

This directory contains examples that run on a Teensy 4.1 with PSRAM
installed. To understand what each example does, see the documentation at
the top of the source file.

## Build and flash

Make sure you have the build dependencies from the [teensy4-bsp
README](https://github.com/mciantyre/teensy4-rs#dependencies):

- A stable Rust toolchain with the `thumbv7em-none-eabihf` target
- [`cargo-binutils`](https://github.com/rust-embedded/cargo-binutils) for
  `rust-objcopy`
- [`teensy_loader_cli`](https://github.com/PaulStoffregen/teensy_loader_cli)
  or the [Teensy Loader Application](https://www.pjrc.com/teensy/loader.html)

### With `teensy_loader_cli` (cargo run)

If `teensy_loader_cli` is on your PATH and configured as the Cargo runner,
`cargo run` will build, convert, and flash in one step:

```
cargo run --release --example blocking_psram --features size-8mb
```

### Without `teensy_loader_cli`

**Build** the example:

```
cargo build --release --example blocking_psram --features size-8mb
```

**Convert** the ELF to a HEX file:

```
rust-objcopy -O ihex target/thumbv7em-none-eabihf/release/examples/blocking_psram blocking_psram.hex
```

**Flash** the HEX file using the Teensy Loader Application or
`teensy_loader_cli`.

## PSRAM size feature

Each example's required feature is listed in `Cargo.toml`. Use `size-8mb`
for an 8 MB PSRAM chip or `size-16mb` for a 16 MB chip. Using the wrong
size will not damage hardware, but `initialize_psram` may return an error
if the detected chip is smaller than declared.
