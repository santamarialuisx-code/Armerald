//! Why recompiled code stopped running.
//!
//! Generated functions return `Result<(), Stop>` and propagate the first stop with `?`, so
//! a `Halt`, an unresolved indirect destination or a protection fault unwinds the whole
//! static call chain without introducing a per-instruction check in the hot path.

use core::fmt;

/// Reason the machine stopped executing recompiled code.
///
/// [`Stop::Halt`] is the expected outcome of `swi 0x02`/`0x03`/`0x04`/`0x05`: the BIOS
/// would park the CPU until an interrupt arrives. A later milestone resumes from there; M4
/// stops and reports it, which is exactly the acceptance trace the roadmap asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A BIOS wait call was reached (`Halt`, `Stop`, `IntrWait`, `VBlankIntrWait`).
    Halt {
        /// SWI comment number that halted (`2`, `3`, `4` or `5`).
        swi: u32,
        /// Address of the `swi` instruction.
        address: u32,
    },
    /// An indirect branch target is not in the recompiled function table.
    ///
    /// This is the hook the interpreter fallback plugs into in a later milestone; for now
    /// it is counted and surfaced instead of silently doing something wrong.
    Unresolved {
        /// Destination the branch wanted to reach.
        target: u32,
        /// Address of the branching instruction, when known.
        address: u32,
    },
    /// The work budget handed to [`crate::Cpu`] ran out before the program stopped.
    Budget {
        /// Instructions executed when the budget expired.
        instructions: u64,
        /// Address the CPU was at.
        address: u32,
    },
    /// A debugger breakpoint installed by the harness was reached.
    Breakpoint {
        /// Address of the breakpoint.
        address: u32,
    },
    /// The frame observer asked the machine to stop after a completed frame.
    Frame {
        /// Index of the frame that ended the run.
        frame: u64,
    },
    /// A BIOS `SoftReset` call: the caller should start a fresh machine.
    SoftReset {
        /// Address of the `swi` instruction.
        address: u32,
    },
    /// The program did something the runtime does not model (undefined encoding, an
    /// unhandled BIOS call, an impossible control-flow edge).
    Fault {
        /// Address the CPU was at.
        address: u32,
        /// Short, stable reason.
        reason: &'static str,
    },
}

impl Stop {
    /// The address the stop is associated with.
    #[must_use]
    pub const fn address(self) -> u32 {
        match self {
            Self::Halt { address, .. }
            | Self::Unresolved { address, .. }
            | Self::Budget { address, .. }
            | Self::Breakpoint { address }
            | Self::SoftReset { address }
            | Self::Fault { address, .. } => address,
            Self::Frame { .. } => 0,
        }
    }

    /// Whether this stop is the expected "the game is waiting for an interrupt" state.
    #[must_use]
    pub const fn is_halt(self) -> bool {
        matches!(self, Self::Halt { .. })
    }
}

impl fmt::Display for Stop {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Halt { swi, address } => {
                write!(formatter, "halt (swi {swi:#04X}) at {address:#010X}")
            }
            Self::Unresolved { target, address } => {
                write!(
                    formatter,
                    "unresolved indirect branch to {target:#010X} at {address:#010X}"
                )
            }
            Self::Budget {
                instructions,
                address,
            } => write!(
                formatter,
                "instruction budget exhausted after {instructions} instructions at {address:#010X}"
            ),
            Self::Breakpoint { address } => {
                write!(formatter, "breakpoint at {address:#010X}")
            }
            Self::Frame { frame } => write!(formatter, "frame {frame} completed"),
            Self::SoftReset { address } => {
                write!(formatter, "soft reset at {address:#010X}")
            }
            Self::Fault { address, reason } => {
                write!(formatter, "fault at {address:#010X}: {reason}")
            }
        }
    }
}

impl std::error::Error for Stop {}

#[cfg(test)]
mod tests {
    use super::Stop;

    #[test]
    fn halts_are_recognised_and_render_their_swi() {
        let stop = Stop::Halt {
            swi: 5,
            address: 0x0800_1234,
        };
        assert!(stop.is_halt());
        assert_eq!(stop.address(), 0x0800_1234);
        assert!(stop.to_string().contains("swi 0x05"));
        assert!(
            !Stop::Fault {
                address: 0,
                reason: "x"
            }
            .is_halt()
        );
    }
}
