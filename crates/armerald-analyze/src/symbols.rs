//! The `symbols.toml` overlay: human-readable names for generated symbols.
//!
//! The format is documented in the repository's `symbols.toml`; it is deliberately a
//! small, strict subset of TOML (`[meta]`, `[functions]`, `[data]`, `[comments]` with
//! quoted addresses as keys and quoted strings as values). A purpose-built parser keeps
//! the crate dependency-free and lets every diagnostic carry a line number. Unknown
//! tables and keys are reported as warnings, never silently ignored; a name collision is
//! a hard error because it would produce invalid Rust.
//!
//! Applying the overlay never invents functions: an address that names an undiscovered
//! function, or a data label that lands in unclassified bytes, is reported in the coverage
//! output instead of being forced into the graph.

use std::collections::BTreeMap;
use std::path::Path;

use thiserror::Error;

use crate::Analysis;
use crate::analysis::OverlaySummary;
use crate::report::Classification;

/// Why a symbol overlay could not be loaded or applied.
#[derive(Debug, Error)]
pub enum SymbolError {
    /// The overlay file could not be read.
    #[error("cannot read symbol overlay '{path}': {source}")]
    Io {
        /// Path that was read.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The overlay is not valid for the documented subset.
    #[error("line {line}: {message}")]
    Syntax {
        /// One-based line number.
        line: usize,
        /// What is wrong.
        message: String,
    },
    /// The same address appears twice in one table.
    #[error("line {line}: duplicate address {address:#010X} in [{table}]")]
    DuplicateAddress {
        /// One-based line number.
        line: usize,
        /// Table the duplicate is in.
        table: String,
        /// The repeated address.
        address: u32,
    },
    /// A name is not a usable Rust identifier.
    #[error("line {line}: name '{name}' is not a valid Rust identifier")]
    InvalidName {
        /// One-based line number.
        line: usize,
        /// The offending name.
        name: String,
    },
    /// Two addresses claim the same name (within the overlay).
    #[error("line {line}: name '{name}' is used by more than one address")]
    DuplicateName {
        /// One-based line number.
        line: usize,
        /// The repeated name.
        name: String,
    },
    /// Applying the overlay would give two symbols the same Rust name.
    #[error("symbol name '{name}' collides with an existing generated or overlay name")]
    NameCollision {
        /// The colliding name.
        name: String,
    },
}

/// The `[meta]` table of the overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayMeta {
    /// Overlay format version (`1` for the current format).
    pub version: Option<u64>,
    /// Free-form description.
    pub description: Option<String>,
    /// Four-character game code the overlay was written for.
    pub game_code: Option<String>,
    /// SHA-1 of the image the overlay was written for.
    pub rom_sha1: Option<String>,
}

/// A parsed symbol overlay.
#[derive(Debug, Clone, Default)]
pub struct SymbolOverlay {
    /// The `[meta]` table.
    pub meta: OverlayMeta,
    /// Function entry address → name.
    pub functions: BTreeMap<u32, String>,
    /// Data address → label.
    pub data: BTreeMap<u32, String>,
    /// Address → free-form comment.
    pub comments: BTreeMap<u32, String>,
    /// Non-fatal problems found while parsing, with line numbers.
    pub warnings: Vec<String>,
}

impl SymbolOverlay {
    /// Reads and parses an overlay from disk.
    ///
    /// # Errors
    ///
    /// Returns [`SymbolError::Io`] when the file cannot be read and the parse errors
    /// documented on [`SymbolOverlay::parse`].
    pub fn load(path: impl AsRef<Path>) -> Result<Self, SymbolError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|source| SymbolError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&text)
    }

    /// Parses the documented TOML subset.
    ///
    /// # Errors
    ///
    /// Returns a [`SymbolError::Syntax`] with the offending line for malformed input, and
    /// the duplicate-address/name variants when the document repeats a key or a name.
    pub fn parse(text: &str) -> Result<Self, SymbolError> {
        let mut overlay = Self::default();
        let mut table = Table::None;
        let mut seen_tables: Vec<String> = Vec::new();
        let mut names: BTreeMap<String, (String, u32, usize)> = BTreeMap::new();

        for (index, raw) in text.lines().enumerate() {
            let line_number = index + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }

            if let Some(header) = line.strip_prefix('[') {
                let Some(name) = header.strip_suffix(']') else {
                    return Err(syntax(line_number, "unterminated table header"));
                };
                let name = name.trim();
                if name.is_empty() {
                    return Err(syntax(line_number, "empty table name"));
                }
                if seen_tables.iter().any(|seen| seen == name) {
                    return Err(syntax(line_number, format!("duplicate table [{name}]")));
                }
                seen_tables.push(name.to_owned());
                table = match name {
                    "meta" => Table::Meta,
                    "functions" => Table::Functions,
                    "data" => Table::Data,
                    "comments" => Table::Comments,
                    other => {
                        overlay.warnings.push(format!(
                            "line {line_number}: unknown table [{other}] ignored"
                        ));
                        Table::Unknown
                    }
                };
                continue;
            }

            let Some((key, value)) = split_key_value(line) else {
                return Err(syntax(line_number, "expected `key = value`"));
            };

            match table {
                Table::None => {
                    return Err(syntax(
                        line_number,
                        "key outside any table; start with [meta], [functions], [data] or [comments]",
                    ));
                }
                Table::Unknown => continue,
                Table::Meta => {
                    parse_meta(&mut overlay, key.trim(), value.trim(), line_number)?;
                }
                Table::Functions | Table::Data | Table::Comments => {
                    let (address_text, rest) =
                        parse_string(key.trim()).map_err(|message| syntax(line_number, message))?;
                    if !rest.trim().is_empty() {
                        return Err(syntax(line_number, "unexpected text after the address key"));
                    }
                    let address = parse_address(address_text.trim())
                        .map_err(|message| syntax(line_number, message))?;
                    let (value_text, rest) = parse_string(value.trim())
                        .map_err(|message| syntax(line_number, message))?;
                    if !rest.trim().is_empty() {
                        return Err(syntax(
                            line_number,
                            "unexpected text after the quoted value",
                        ));
                    }
                    match table {
                        Table::Functions => {
                            insert_unique(
                                &mut overlay.functions,
                                address,
                                value_text.clone(),
                                "functions",
                                line_number,
                            )?;
                            validate_name(&value_text, line_number)?;
                            insert_name(
                                &mut names,
                                &value_text,
                                "functions",
                                address,
                                line_number,
                            )?;
                        }
                        Table::Data => {
                            insert_unique(
                                &mut overlay.data,
                                address,
                                value_text.clone(),
                                "data",
                                line_number,
                            )?;
                            validate_name(&value_text, line_number)?;
                            insert_name(&mut names, &value_text, "data", address, line_number)?;
                        }
                        Table::Comments => {
                            insert_unique(
                                &mut overlay.comments,
                                address,
                                value_text,
                                "comments",
                                line_number,
                            )?;
                        }
                        _ => unreachable!("table handled above"),
                    }
                }
            }
        }

        if let Some(version) = overlay.meta.version {
            if version != 1 {
                overlay.warnings.push(format!(
                    "overlay version {version} is not 1; fields may be ignored"
                ));
            }
        }
        if overlay.meta.version.is_none() {
            overlay
                .warnings
                .push("overlay has no [meta] version; assuming version 1".to_owned());
        }

        Ok(overlay)
    }
}

impl Analysis {
    /// Applies a parsed overlay to this analysis.
    ///
    /// # Errors
    ///
    /// Returns [`SymbolError::NameCollision`] when the final symbol set would contain two
    /// symbols with the same Rust name.
    pub fn apply_overlay(&mut self, overlay: &SymbolOverlay) -> Result<(), SymbolError> {
        let mut summary = OverlaySummary::default();
        self.overlay_warnings
            .extend(overlay.warnings.iter().cloned());

        if let Some(game_code) = &overlay.meta.game_code {
            if !game_code.eq_ignore_ascii_case(&self.rom_game_code) {
                self.overlay_warnings.push(format!(
                    "overlay was written for game code '{game_code}' but the image is '{}'",
                    self.rom_game_code
                ));
            }
        }
        if let Some(sha1) = &overlay.meta.rom_sha1 {
            if !sha1.eq_ignore_ascii_case(&self.rom_sha1) {
                self.overlay_warnings.push(format!(
                    "overlay was written for SHA-1 '{sha1}' but the image is '{}'; \
                     addresses may belong to another revision",
                    self.rom_sha1
                ));
            }
        }

        let mut names: BTreeMap<String, u32> = self
            .functions
            .iter()
            .map(|function| (function.generated_name.clone(), function.address))
            .collect();

        for (&address, name) in &overlay.functions {
            let lookup = address & !1;
            let Some(index) = self
                .functions
                .iter()
                .position(|function| function.address == lookup)
            else {
                self.overlay_warnings.push(format!(
                    "overlay names function {address:#010X}, which the analysis did not \
                     discover; the name was not applied"
                ));
                continue;
            };
            if address & 1 != 0 {
                self.overlay_warnings.push(format!(
                    "overlay address {address:#010X} has the Thumb bit set; naming the \
                     even entry {lookup:#010X}"
                ));
            }
            if let Some(&previous) = names.get(name) {
                if previous != lookup {
                    return Err(SymbolError::NameCollision { name: name.clone() });
                }
            }
            names.insert(name.clone(), lookup);
            self.functions[index].name = Some(name.clone());
            summary.functions += 1;
        }

        for (&address, text) in &overlay.comments {
            self.comments.entry(address).or_default().push(text.clone());
            summary.comments += 1;
        }

        for (&address, name) in &overlay.data {
            if self
                .functions
                .iter()
                .any(|function| function.address == address & !1)
            {
                self.overlay_warnings.push(format!(
                    "data label '{name}' at {address:#010X} is also a function entry"
                ));
            }
            if let Some(&previous) = names.get(name) {
                if previous != address {
                    return Err(SymbolError::NameCollision { name: name.clone() });
                }
            }
            if let Some(classification) = self.classification_of(address) {
                match classification {
                    Classification::Unknown => self.overlay_warnings.push(format!(
                        "data label '{name}' at {address:#010X} is in unclassified bytes"
                    )),
                    Classification::Code => self.overlay_warnings.push(format!(
                        "data label '{name}' at {address:#010X} points at code"
                    )),
                    _ => {}
                }
            } else {
                self.overlay_warnings.push(format!(
                    "data label '{name}' at {address:#010X} is outside the image"
                ));
            }
            names.insert(name.clone(), address);
            self.data_symbols.push(crate::analysis::DataSymbol {
                address,
                name: name.clone(),
            });
            summary.data += 1;
        }
        self.data_symbols.sort_by_key(|symbol| symbol.address);

        self.overlay = Some(summary);
        Ok(())
    }
}

/// Which table the current line belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Table {
    /// No table seen yet.
    None,
    /// `[meta]`.
    Meta,
    /// `[functions]`.
    Functions,
    /// `[data]`.
    Data,
    /// `[comments]`.
    Comments,
    /// A section this parser does not know; skipped after one warning.
    Unknown,
}

fn syntax(line: usize, message: impl Into<String>) -> SymbolError {
    SymbolError::Syntax {
        line,
        message: message.into(),
    }
}

fn parse_meta(
    overlay: &mut SymbolOverlay,
    key: &str,
    value: &str,
    line: usize,
) -> Result<(), SymbolError> {
    match key {
        "version" => {
            let version = value
                .parse::<u64>()
                .map_err(|_| syntax(line, "'version' must be an integer"))?;
            overlay.meta.version = Some(version);
        }
        "description" | "game_code" | "rom_sha1" => {
            let (text, rest) = parse_string(value).map_err(|message| syntax(line, message))?;
            if !rest.trim().is_empty() {
                return Err(syntax(line, "unexpected text after the quoted value"));
            }
            match key {
                "description" => overlay.meta.description = Some(text),
                "game_code" => overlay.meta.game_code = Some(text),
                _ => overlay.meta.rom_sha1 = Some(text),
            }
        }
        other => overlay
            .warnings
            .push(format!("line {line}: unknown [meta] key '{other}' ignored")),
    }
    Ok(())
}

fn insert_unique(
    map: &mut BTreeMap<u32, String>,
    address: u32,
    value: String,
    table: &str,
    line: usize,
) -> Result<(), SymbolError> {
    if map.contains_key(&address) {
        return Err(SymbolError::DuplicateAddress {
            line,
            table: table.to_owned(),
            address,
        });
    }
    map.insert(address, value);
    Ok(())
}

fn insert_name(
    names: &mut BTreeMap<String, (String, u32, usize)>,
    name: &str,
    table: &str,
    address: u32,
    line: usize,
) -> Result<(), SymbolError> {
    if names.contains_key(name) {
        return Err(SymbolError::DuplicateName {
            line,
            name: name.to_owned(),
        });
    }
    names.insert(name.to_owned(), (table.to_owned(), address, line));
    Ok(())
}

fn validate_name(name: &str, line: usize) -> Result<(), SymbolError> {
    if is_rust_identifier(name) {
        Ok(())
    } else {
        Err(SymbolError::InvalidName {
            line,
            name: name.to_owned(),
        })
    }
}

/// Whether `name` can be emitted as a Rust function or static name.
fn is_rust_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !characters.all(|character| character.is_ascii_alphanumeric() || character == '_') {
        return false;
    }
    name != "_" && !RUST_KEYWORDS.contains(&name)
}

/// Reserved words, so an overlay cannot produce an unparsable generated crate.
const RUST_KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
    "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
    "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// Removes a `#` comment, honouring string literals.
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '#' if !in_string => return &line[..index],
            _ => {}
        }
    }
    line
}

/// Splits `key = value` at the first `=` outside a string.
fn split_key_value(text: &str) -> Option<(&str, &str)> {
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '=' if !in_string => return Some((&text[..index], &text[index + 1..])),
            _ => {}
        }
    }
    None
}

/// Parses the leading quoted string and returns it with the remaining text.
fn parse_string(text: &str) -> Result<(String, &str), String> {
    let text = text.trim_start();
    let mut characters = text.char_indices();
    match characters.next() {
        Some((_, '"')) => {}
        _ => return Err("expected a quoted string".to_owned()),
    }
    let mut value = String::new();
    let mut escaped = false;
    for (index, character) in characters {
        if escaped {
            match character {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                '"' => value.push('"'),
                '\\' => value.push('\\'),
                other => return Err(format!("unsupported escape '\\{other}'")),
            }
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            return Ok((value, &text[index + character.len_utf8()..]));
        } else {
            value.push(character);
        }
    }
    Err("unterminated string".to_owned())
}

/// Parses a quoted `0x` address.
fn parse_address(text: &str) -> Result<u32, String> {
    let text = text.trim();
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .ok_or_else(|| format!("address '{text}' must be written as \"0x…\" hexadecimal"))?;
    u32::from_str_radix(digits, 16).map_err(|error| format!("invalid address '{text}': {error}"))
}

#[cfg(test)]
mod tests {
    use super::{SymbolError, SymbolOverlay, is_rust_identifier, parse_string, split_key_value};

    const SAMPLE: &str = r#"
# A comment
[meta]
version = 1
description = "Names for the Spanish revision."
game_code = "BPES"
rom_sha1 = "fe1558a3dcb0360ab558969e09b690888b846dd9"

[functions]
"0x08000204" = "start"
"0x08000248" = "irq_dispatch" # trailing comment

[data]
"0x08000238" = "reset_stack"

[comments]
"0x08000204" = "Reset vector; enters IRQ mode then system mode."
"#;

    #[test]
    fn parses_the_documented_format() {
        let overlay = SymbolOverlay::parse(SAMPLE).expect("sample parses");
        assert_eq!(overlay.meta.version, Some(1));
        assert_eq!(overlay.meta.game_code.as_deref(), Some("BPES"));
        assert_eq!(
            overlay.functions.get(&0x0800_0204).map(String::as_str),
            Some("start")
        );
        assert_eq!(
            overlay.functions.get(&0x0800_0248).map(String::as_str),
            Some("irq_dispatch")
        );
        assert_eq!(
            overlay.data.get(&0x0800_0238).map(String::as_str),
            Some("reset_stack")
        );
        assert!(overlay.comments.contains_key(&0x0800_0204));
        assert!(overlay.warnings.is_empty(), "{:?}", overlay.warnings);
    }

    #[test]
    fn unknown_tables_and_keys_are_reported_not_ignored() {
        let overlay = SymbolOverlay::parse(
            "[meta]\nversion = 1\nmystery = \"x\"\n[scripts]\n\"0x08000000\" = \"nope\"\n",
        )
        .expect("parses");
        assert_eq!(overlay.warnings.len(), 2);
        assert!(overlay.warnings[0].contains("unknown [meta] key"));
        assert!(overlay.warnings[1].contains("unknown table [scripts]"));
        assert!(overlay.functions.is_empty());
    }

    #[test]
    fn duplicate_addresses_and_names_are_errors() {
        let duplicate_address =
            SymbolOverlay::parse("[functions]\n\"0x08000204\" = \"a\"\n\"0x08000204\" = \"b\"\n")
                .expect_err("duplicate address rejected");
        assert!(matches!(
            duplicate_address,
            SymbolError::DuplicateAddress { .. }
        ));

        let duplicate_name = SymbolOverlay::parse(
            "[functions]\n\"0x08000204\" = \"same\"\n\"0x08000208\" = \"same\"\n",
        )
        .expect_err("duplicate name rejected");
        assert!(matches!(duplicate_name, SymbolError::DuplicateName { .. }));
    }

    #[test]
    fn invalid_identifiers_are_rejected() {
        for name in ["1abc", "has space", "fn", "with-dash", "with.dot", "_"] {
            assert!(!is_rust_identifier(name), "{name} must be rejected");
        }
        for name in ["start", "_start", "sub_08000204", "identifier_2"] {
            assert!(is_rust_identifier(name), "{name} must be accepted");
        }
        let error = SymbolOverlay::parse("[functions]\n\"0x08000204\" = \"1bad\"\n")
            .expect_err("invalid name rejected");
        assert!(matches!(error, SymbolError::InvalidName { line: 2, .. }));
    }

    #[test]
    fn malformed_lines_carry_the_line_number() {
        let error = SymbolOverlay::parse("[functions]\nnot a key value pair\n")
            .expect_err("malformed line rejected");
        match error {
            SymbolError::Syntax { line, .. } => assert_eq!(line, 2),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn strings_are_unescaped() {
        let (value, rest) = parse_string(r#""a \"quote\" and \\ and \n""#).expect("parses");
        assert_eq!(value, "a \"quote\" and \\ and \n");
        assert!(rest.is_empty());
    }

    #[test]
    fn comments_do_not_break_strings() {
        assert_eq!(
            split_key_value(r#""0x1" = "a # b""#),
            Some(("\"0x1\" ", " \"a # b\""))
        );
        let overlay = SymbolOverlay::parse("[comments]\n\"0x08000000\" = \"# not a comment\"\n")
            .expect("parses");
        assert_eq!(
            overlay.comments.get(&0x0800_0000).map(String::as_str),
            Some("# not a comment")
        );
    }

    #[test]
    fn missing_version_is_reported() {
        let overlay = SymbolOverlay::parse("[functions]\n").expect("parses");
        assert!(
            overlay
                .warnings
                .iter()
                .any(|warning| warning.contains("version"))
        );
    }
}
