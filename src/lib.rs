//! CardputerZero platform layer for wasdf: a ratatui backend that paints cells
//! onto the LCD framebuffer with a PCF bitmap font, plus an evdev keyboard
//! reader. The wasdf application itself lives in the `wasdf` submodule and is
//! compiled into the `cz-wasdf` binary (see `src/main.rs`).

pub mod fbbackend;
pub mod input;
pub mod kitty;
pub mod pcf;
pub mod sixel;
