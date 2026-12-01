//! Command-line surface: parsing, defaults and conversions between CLI and library types.

use std::path::PathBuf;

use armerald_arm::Mode;
use clap::{Parser, Subcommand, ValueEnum};

/// Static recompiler for *Pokémon Edición Esmeralda* (Spain) — ARM in, Rust out.
#[derive(Debug, Parser)]
#[command(name = "armerald", version, about, propagate_version = true)]
pub struct Cli {
    /// Increase log verbosity: `-v` for info, `-vv` for debug.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// Available subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Report the header, hashes and save media of a cartridge image.
    #[command(name = "rom-info")]
    RomInfo {
        /// Cartridge image (`.gba`) to inspect.
        rom: PathBuf,

        /// Print the report as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Disassemble a range of the cartridge image.
    #[command(name = "disasm")]
    Disasm {
        /// Cartridge image (`.gba`) to read.
        rom: PathBuf,

        /// Instruction set state to decode in.
        #[arg(long, value_enum, default_value = "arm")]
        mode: ModeArgument,

        /// Absolute GBA address to start at (decimal or `0x` hexadecimal).
        #[arg(long, default_value = "0x08000204", value_parser = parse_address)]
        addr: u32,

        /// How many instructions to print.
        #[arg(long, default_value_t = 20)]
        count: usize,
    },
}

/// Instruction set state as accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeArgument {
    /// 32-bit ARM state.
    Arm,
    /// 16-bit Thumb state.
    Thumb,
}

impl From<ModeArgument> for Mode {
    fn from(argument: ModeArgument) -> Self {
        match argument {
            ModeArgument::Arm => Self::Arm,
            ModeArgument::Thumb => Self::Thumb,
        }
    }
}

/// Parses a decimal or `0x`-prefixed hexadecimal address.
fn parse_address(text: &str) -> Result<u32, String> {
    let trimmed = text.trim();
    let parsed = match trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        Some(digits) => u32::from_str_radix(digits, 16),
        None => trimmed.parse::<u32>(),
    };
    parsed.map_err(|error| format!("invalid address '{text}': {error}"))
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command, ModeArgument, parse_address};
    use armerald_arm::Mode;
    use clap::Parser as _;

    #[test]
    fn addresses_accept_decimal_and_hexadecimal() {
        assert_eq!(parse_address("0x08000204"), Ok(0x0800_0204));
        assert_eq!(parse_address("134218244"), Ok(0x0800_0204));
        assert_eq!(parse_address(" 0X10 "), Ok(16));
        assert!(parse_address("0xZZ").is_err());
        assert!(parse_address("").is_err());
    }

    #[test]
    fn mode_argument_maps_to_the_decoder_mode() {
        assert_eq!(Mode::from(ModeArgument::Arm), Mode::Arm);
        assert_eq!(Mode::from(ModeArgument::Thumb), Mode::Thumb);
    }

    #[test]
    fn disasm_defaults_match_the_documented_example() {
        let cli = Cli::try_parse_from(["armerald", "disasm", "cart.gba"]).expect("parses");
        let Command::Disasm {
            mode, addr, count, ..
        } = cli.command
        else {
            panic!("expected the disasm subcommand");
        };
        assert_eq!(mode, ModeArgument::Arm);
        assert_eq!(addr, 0x0800_0204);
        assert_eq!(count, 20);
    }

    #[test]
    fn rom_info_takes_a_path_and_an_optional_json_flag() {
        let cli =
            Cli::try_parse_from(["armerald", "rom-info", "cart.gba", "--json"]).expect("parses");
        let Command::RomInfo { rom, json } = cli.command else {
            panic!("expected the rom-info subcommand");
        };
        assert_eq!(rom.to_string_lossy(), "cart.gba");
        assert!(json);
        assert_eq!(cli.verbose, 0);
    }
}
