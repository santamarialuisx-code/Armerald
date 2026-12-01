//! Hardware facts the rest of Armerald needs: the memory map and the addresses of the
//! registers the runtime has to model.
//!
//! The crate is a dictionary, not a machine: it holds no unsafe code and no state. Anything
//! that *behaves* (interrupts, DMA, the PPU) belongs in `armerald-rt`; anything that is
//! merely *located* belongs here. See `docs/HARDWARE.md` for the prose version.

#![forbid(unsafe_code)]

pub mod io;
pub mod memory_map;

pub use io::*;
pub use memory_map::Region;
