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

    /// Discover functions, classify bytes and write the coverage report.
    #[command(name = "analyze")]
    Analyze {
        /// Cartridge image (`.gba`) to analyse.
        rom: PathBuf,

        /// Directory that receives `symbols.json` and `coverage.md`.
        #[arg(long, default_value = "gen")]
        out: PathBuf,

        /// Symbol overlay to apply. Defaults to `symbols.toml` when that file exists.
        #[arg(long)]
        symbols: Option<PathBuf>,

        /// Do not apply a symbol overlay.
        #[arg(long)]
        no_symbols: bool,

        /// Do not expand function-pointer tables found in referenced data.
        #[arg(long)]
        no_pointer_tables: bool,

        /// Do not treat literal-pool code pointers as function entries.
        #[arg(long)]
        no_literal_pointers: bool,

        /// Do not resolve ARM jump tables.
        #[arg(long)]
        no_jump_tables: bool,

        /// Bound on basic blocks explored from one root.
        #[arg(long, value_parser = clap::value_parser!(usize))]
        max_blocks_per_root: Option<usize>,
    },

    /// Recompile the analysed cartridge into a Rust module.
    #[command(name = "emit")]
    Emit {
        /// Cartridge image (`.gba`) to recompile.
        rom: PathBuf,

        /// Directory that receives `generated.rs`.
        #[arg(long, default_value = "gen")]
        out: PathBuf,

        /// Symbol overlay to apply. Defaults to `symbols.toml` when that file exists.
        #[arg(long)]
        symbols: Option<PathBuf>,

        /// Do not apply a symbol overlay.
        #[arg(long)]
        no_symbols: bool,

        /// Keep PC-relative literal-pool loads as memory accesses instead of constants.
        #[arg(long)]
        no_fold_pools: bool,

        /// Read jump tables at runtime instead of expanding them to static arrays.
        #[arg(long)]
        no_jump_tables: bool,

        /// Turn unresolved indirect destinations into a hard failure instead of a stop.
        #[arg(long)]
        deny_interpreter_fallback: bool,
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
    use std::path::PathBuf;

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

    #[test]
    fn analyze_defaults_enable_the_validated_heuristics() {
        let cli = Cli::try_parse_from(["armerald", "analyze", "cart.gba"]).expect("parses");
        let Command::Analyze {
            out,
            symbols,
            no_symbols,
            no_pointer_tables,
            no_literal_pointers,
            no_jump_tables,
            max_blocks_per_root,
            ..
        } = cli.command
        else {
            panic!("expected the analyze subcommand");
        };
        assert_eq!(out, PathBuf::from("gen"));
        assert!(symbols.is_none());
        assert!(!no_symbols);
        assert!(!no_pointer_tables);
        assert!(!no_literal_pointers);
        assert!(!no_jump_tables);
        assert!(max_blocks_per_root.is_none());
    }

    #[test]
    fn analyze_accepts_every_knob() {
        let cli = Cli::try_parse_from([
            "armerald",
            "analyze",
            "cart.gba",
            "--out",
            "out",
            "--symbols",
            "names.toml",
            "--no-symbols",
            "--no-pointer-tables",
            "--no-literal-pointers",
            "--no-jump-tables",
            "--max-blocks-per-root",
            "7",
        ])
        .expect("parses");
        let Command::Analyze {
            out,
            symbols,
            no_symbols,
            no_pointer_tables,
            no_literal_pointers,
            no_jump_tables,
            max_blocks_per_root,
            ..
        } = cli.command
        else {
            panic!("expected the analyze subcommand");
        };
        assert_eq!(out, PathBuf::from("out"));
        assert_eq!(
            symbols.map(|path| path.to_string_lossy().into_owned()),
            Some("names.toml".to_owned())
        );
        assert!(no_symbols && no_pointer_tables && no_literal_pointers && no_jump_tables);
        assert_eq!(max_blocks_per_root, Some(7));
    }

    #[test]
    fn emit_defaults_to_gen_and_folds_everything() {
        let cli = Cli::try_parse_from(["armerald", "emit", "cart.gba"]).expect("parses");
        let Command::Emit {
            out,
            symbols,
            no_symbols,
            no_fold_pools,
            no_jump_tables,
            deny_interpreter_fallback,
            ..
        } = cli.command
        else {
            panic!("expected the emit subcommand");
        };
        assert_eq!(out, PathBuf::from("gen"));
        assert!(symbols.is_none());
        assert!(!no_symbols && !no_fold_pools && !no_jump_tables);
        assert!(!deny_interpreter_fallback);
    }

    #[test]
    fn emit_accepts_every_knob() {
        let cli = Cli::try_parse_from([
            "armerald",
            "emit",
            "cart.gba",
            "--out",
            "build",
            "--symbols",
            "names.toml",
            "--no-symbols",
            "--no-fold-pools",
            "--no-jump-tables",
            "--deny-interpreter-fallback",
        ])
        .expect("parses");
        let Command::Emit {
            out,
            symbols,
            no_symbols,
            no_fold_pools,
            no_jump_tables,
            deny_interpreter_fallback,
            ..
        } = cli.command
        else {
            panic!("expected the emit subcommand");
        };
        assert_eq!(out, PathBuf::from("build"));
        assert_eq!(
            symbols.map(|path| path.to_string_lossy().into_owned()),
            Some("names.toml".to_owned())
        );
        assert!(no_symbols && no_fold_pools && no_jump_tables && deny_interpreter_fallback);
    }
}
