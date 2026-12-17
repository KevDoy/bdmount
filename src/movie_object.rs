// MovieObject.bdmv parser, serializer, and HDMV PSR 19 / PSR 20 patcher.
//
// Adapted from bd-region <https://github.com/zetafunction/bd-region>.
// Copyright (c) 2025 Daniel Cheng
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Parse and patch `MovieObject.bdmv`.
//!
//! The on-disc layout (big-endian) is:
//!
//! ```text
//!  0..4   "MOBJ"
//!  4..8   version: "0200" (BD-ROM), "0300" (Ultra HD), or "0030"
//!  8..12  ExtensionData start address (byte offset; 0 if none)
//! 12..40  reserved
//! 40..    MovieObjects(), then padding, then ExtensionData
//! ```
//!
//! [`MovieObjectFile::parse`] refuses a file whose serializer cannot reproduce
//! the original bytes. Patching runs only after that check, and it rewrites
//! navigation commands in place so the extension-data offset and payload stay
//! put.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use clap::ValueEnum;

/// Blu-ray region bits stored in PSR 20.
///
/// A is bit 0 (`1`), B is bit 1 (`2`), C is bit 2 (`4`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
#[clap(rename_all = "UPPERCASE")]
pub enum Region {
    /// North America, South America, Japan, Korea, Taiwan, and parts of Southeast Asia.
    A = 1,
    /// Europe, Africa, Middle East, Australia, and New Zealand.
    B = 2,
    /// Asia except the territories in region A.
    C = 4,
}

impl Region {
    pub const fn value(self) -> u32 {
        self as u32
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Region::A => "A",
            Region::B => "B",
            Region::C => "C",
        })
    }
}

/// ISO 3166-1 alpha-2 country code. Lowercase ASCII is accepted and uppercased.
pub fn parse_country(s: &str) -> Result<String, String> {
    if s.len() == 2 && s.chars().all(|c| c.is_ascii_alphabetic()) {
        Ok(s.to_ascii_uppercase())
    } else {
        Err("country must be an ISO 3166-1 alpha-2 code, for example US or JP".into())
    }
}

/// Immediate values written over PSR 20 and PSR 19 reads.
#[derive(Clone, Copy, Debug)]
pub struct Patch {
    pub region: Region,
    /// Two uppercase ASCII letters, for example `b"US"`.
    pub country: [u8; 2],
}

#[derive(Debug)]
pub enum Error {
    TruncatedHeader,
    BadMagic([u8; 8]),
    MovieObjectsNoLength,
    MovieObjectsNoReservedBytes,
    MovieObjectsNoCount,
    MovieObjectNoFlags,
    NavigationCommandsNoCount,
    NavigationCommandTruncated {
        object: u16,
        command: u16,
    },
    NavigationCommandInvalid {
        object: u16,
        command: u16,
        detail: NavigationCommandParseError,
    },
    /// Serializer output was not byte-identical to the input, so the file is
    /// not safe to patch.
    RoundTrip,
    #[allow(dead_code)] // constructed by [`MovieObjectFile::open`]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::TruncatedHeader => write!(f, "invalid MovieObject.bdmv: header too short"),
            Error::BadMagic(bytes) => {
                write!(f, "invalid MovieObject.bdmv header: {bytes:02x?}")
            }
            Error::MovieObjectsNoLength => {
                write!(
                    f,
                    "invalid MovieObject.bdmv header: no length for movie objects"
                )
            }
            Error::MovieObjectsNoReservedBytes => {
                write!(
                    f,
                    "invalid MovieObject.bdmv header: no reserved bytes for movie objects"
                )
            }
            Error::MovieObjectsNoCount => {
                write!(
                    f,
                    "invalid MovieObject.bdmv header: no count of movie objects"
                )
            }
            Error::MovieObjectNoFlags => {
                write!(f, "invalid MovieObject.bdmv: movie object missing flags")
            }
            Error::NavigationCommandsNoCount => {
                write!(
                    f,
                    "invalid MovieObject.bdmv: movie object missing navigation commands count"
                )
            }
            Error::NavigationCommandTruncated { object, command } => {
                write!(
                    f,
                    "invalid MovieObject.bdmv: movie object #{object} navigation command #{command} truncated"
                )
            }
            Error::NavigationCommandInvalid {
                object,
                command,
                detail,
            } => {
                write!(
                    f,
                    "invalid MovieObject.bdmv: movie object #{object} navigation command #{command} is invalid: {detail}"
                )
            }
            Error::RoundTrip => write!(
                f,
                "unsupported MovieObject.bdmv: re-serialization round-trip safety check failed"
            ),
            Error::Io { path, source } => write!(f, "IO error for {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::NavigationCommandInvalid { detail, .. } => Some(detail),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum NavigationCommandParseError {
    DecodeFailed([u8; 12]),
    BadOperandCount(u8),
}

impl fmt::Display for NavigationCommandParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NavigationCommandParseError::DecodeFailed(bytes) => {
                write!(f, "failed to decode {bytes:02x?}")
            }
            NavigationCommandParseError::BadOperandCount(n) => {
                write!(f, "bad operand count {n:#04x}")
            }
        }
    }
}

impl std::error::Error for NavigationCommandParseError {}

/// Accepted type+version strings. `0200` is BD-ROM. `0300` is the Ultra HD
/// version used on disc. `0030` is the other UHD spelling called out by
/// bd-region's header comment.
fn accepted_magic(magic: &[u8; 8]) -> bool {
    matches!(&magic[0..4], b"MOBJ") && matches!(&magic[4..8], b"0200" | b"0030" | b"0300")
}

#[derive(Debug)]
pub struct MovieObjectFile {
    /// Bytes 0..40. Bytes 8..12 are the ExtensionData start address.
    pub header: [u8; 40],
    pub movie_objects: MovieObjects,
    /// Every byte after the parsed movie objects, including padding that sits
    /// in front of ExtensionData. Preserved verbatim on serialize.
    pub extension_data: Vec<u8>,
}

impl MovieObjectFile {
    #[allow(dead_code)] // path helper; the mount reads bytes through the disc engine
    pub fn open(path: &Path) -> Result<Self, Error> {
        let mut file = File::open(path).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)
            .map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })?;
        Self::parse(&contents)
    }

    /// Parse `contents`. Returns [`Error::RoundTrip`] when serializing the
    /// result is not byte-identical to `contents`.
    pub fn parse(contents: &[u8]) -> Result<Self, Error> {
        let file = parse_unverified(contents)?;
        require_round_trip(contents, &file)?;
        Ok(file)
    }

    pub fn extension_start(&self) -> u32 {
        u32::from_be_bytes(self.header[8..12].try_into().unwrap())
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&self.header);
        bytes.extend_from_slice(&self.movie_objects.byte_len.to_be_bytes());
        bytes.extend_from_slice(&self.movie_objects.reserved);
        bytes.extend_from_slice(
            &u16::try_from(self.movie_objects.movie_objects.len())
                .expect("movie object count fits in u16")
                .to_be_bytes(),
        );
        for movie_object in &self.movie_objects.movie_objects {
            bytes.extend_from_slice(&movie_object.header.to_be_bytes());
            bytes.extend_from_slice(
                &u16::try_from(movie_object.navigation_commands.len())
                    .expect("navigation command count fits in u16")
                    .to_be_bytes(),
            );
            for navigation_command in &movie_object.navigation_commands {
                bytes.extend_from_slice(&navigation_command.raw_bytes);
            }
        }
        bytes.extend_from_slice(&self.extension_data);
        bytes
    }

    /// Rewrite PSR 19 / PSR 20 source operands into immediates.
    ///
    /// PSR 20 becomes [`Region::value`]. PSR 19 becomes the two-byte country
    /// code in the low 16 bits (big-endian ASCII). The PSR-select bit that
    /// marks a register operand is cleared: bd-region wrote the country into
    /// the low 16 bits only and left `0x80000000` set, which would make the
    /// immediate differ from the country code players store in PSR 19.
    /// Command size does not change, so the extension offset stays valid.
    pub fn patch_psr19_psr20(&mut self, patch: Patch) -> Result<usize, Error> {
        let mut patched = 0usize;
        for object in &mut self.movie_objects.movie_objects {
            for command in &mut object.navigation_commands {
                if !matches!(command.operand_count, OperandCount::DestinationAndSource) {
                    continue;
                }
                let Operand::Psr(psr @ (19 | 20)) = command.source else {
                    continue;
                };
                let mut raw = command.raw_bytes;
                raw[1] |= 1 << 6; // source is an immediate
                let immediate = if psr == 19 {
                    u32::from_be_bytes([0, 0, patch.country[0], patch.country[1]])
                } else {
                    patch.region.value()
                };
                raw[8..12].copy_from_slice(&immediate.to_be_bytes());
                *command = NavigationCommand::from_bytes(&raw).map_err(|detail| {
                    Error::NavigationCommandInvalid {
                        object: 0,
                        command: 0,
                        detail,
                    }
                })?;
                patched += 1;
            }
        }
        Ok(patched)
    }
}

/// Parse, require a byte-identical round trip, then patch.
///
/// The patched bytes are parsed again. The 40-byte header (including the
/// extension-data offset) and the extension payload must be unchanged.
pub fn patch_bytes(input: &[u8], patch: Patch) -> Result<Patched, Error> {
    let mut file = MovieObjectFile::parse(input)?;
    let commands = file.patch_psr19_psr20(patch)?;
    let bytes = file.serialize();
    let again = MovieObjectFile::parse(&bytes)?;
    if again.header != file.header || again.extension_data != file.extension_data {
        return Err(Error::RoundTrip);
    }
    let ext = file.extension_start() as usize;
    if ext != 0 && (ext > input.len() || ext > bytes.len() || input[ext..] != bytes[ext..]) {
        return Err(Error::RoundTrip);
    }
    Ok(Patched { bytes, commands })
}

#[derive(Debug)]
pub struct Patched {
    pub bytes: Vec<u8>,
    pub commands: usize,
}

/// Byte-equality guard used before a file is eligible for patching.
pub(crate) fn require_round_trip(original: &[u8], file: &MovieObjectFile) -> Result<(), Error> {
    if file.serialize() == original {
        Ok(())
    } else {
        Err(Error::RoundTrip)
    }
}

fn parse_unverified(contents: &[u8]) -> Result<MovieObjectFile, Error> {
    let (header, remainder) = contents
        .split_first_chunk::<40>()
        .ok_or(Error::TruncatedHeader)?;
    let magic = header.first_chunk::<8>().unwrap();
    if !accepted_magic(magic) {
        return Err(Error::BadMagic(*magic));
    }
    let (movie_objects_len, remainder) = remainder
        .split_first_chunk::<4>()
        .ok_or(Error::MovieObjectsNoLength)?;
    let movie_objects_len = u32::from_be_bytes(*movie_objects_len);
    let (movie_objects_reserved, remainder) = remainder
        .split_first_chunk::<4>()
        .ok_or(Error::MovieObjectsNoReservedBytes)?;
    let (movie_objects_count, remainder) = remainder
        .split_first_chunk::<2>()
        .ok_or(Error::MovieObjectsNoCount)?;
    let movie_objects_count = u16::from_be_bytes(*movie_objects_count);

    let mut movie_object_file = MovieObjectFile {
        header: *header,
        movie_objects: MovieObjects {
            byte_len: movie_objects_len,
            reserved: *movie_objects_reserved,
            movie_objects: Vec::new(),
        },
        extension_data: Vec::new(),
    };
    let mut unparsed = remainder;
    for i in 0..movie_objects_count {
        let (flags, remainder) = unparsed
            .split_first_chunk::<2>()
            .ok_or(Error::MovieObjectNoFlags)?;
        unparsed = remainder;
        let header = u16::from_be_bytes(*flags);
        let (navigation_commands_count, remainder) = unparsed
            .split_first_chunk::<2>()
            .ok_or(Error::NavigationCommandsNoCount)?;
        unparsed = remainder;
        let navigation_commands_count = u16::from_be_bytes(*navigation_commands_count);

        let mut navigation_commands = Vec::with_capacity(navigation_commands_count as usize);
        for j in 0..navigation_commands_count {
            let (bytes, remainder) =
                unparsed
                    .split_first_chunk::<12>()
                    .ok_or(Error::NavigationCommandTruncated {
                        object: i,
                        command: j,
                    })?;
            unparsed = remainder;
            navigation_commands.push(NavigationCommand::from_bytes(bytes).map_err(|detail| {
                Error::NavigationCommandInvalid {
                    object: i,
                    command: j,
                    detail,
                }
            })?);
        }
        movie_object_file
            .movie_objects
            .movie_objects
            .push(MovieObject {
                header,
                navigation_commands,
            });
    }
    movie_object_file.extension_data = unparsed.to_vec();
    Ok(movie_object_file)
}

#[derive(Debug)]
pub struct MovieObjects {
    /// Byte length of the movie objects, as stored on disc (big-endian).
    pub byte_len: u32,
    pub reserved: [u8; 4],
    pub movie_objects: Vec<MovieObject>,
}

#[derive(Debug)]
pub struct MovieObject {
    /// bit 15: resume intention flag
    /// bit 14: menu call mask
    /// bit 13: title search mask
    pub header: u16,
    pub navigation_commands: Vec<NavigationCommand>,
}

#[derive(Clone, Copy)]
pub struct NavigationCommand {
    pub command: Command,
    pub operand_count: OperandCount,
    pub destination: Operand,
    pub source: Operand,
    pub raw_bytes: [u8; 12],
}

impl NavigationCommand {
    pub fn from_bytes(bytes: &[u8; 12]) -> Result<Self, NavigationCommandParseError> {
        let destination = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let source = u32::from_be_bytes(bytes[8..12].try_into().unwrap());

        let operand_count = (bytes[0] >> 5) & 0x7;
        let operand_count = match operand_count {
            0 => Ok(OperandCount::None),
            1 => Ok(OperandCount::DestinationOnly),
            2 => Ok(OperandCount::DestinationAndSource),
            _ => Err(NavigationCommandParseError::BadOperandCount(operand_count)),
        }?;
        let command_group = (bytes[0] >> 3) & 0x3;
        let command_sub_group = bytes[0] & 0x7;

        let destination_is_immediate_value = (bytes[1] & (1 << 7)) != 0;
        let source_is_immediate_value = (bytes[1] & (1 << 6)) != 0;
        let branch_option = bytes[1] & 0xf;
        let compare_option = bytes[2] & 0xf;
        let set_option = bytes[3] & 0x1f;

        let command = decode_command(
            command_group,
            command_sub_group,
            branch_option,
            compare_option,
            set_option,
        )
        .ok_or(NavigationCommandParseError::DecodeFailed(*bytes))?;

        let destination = if destination_is_immediate_value {
            Operand::Immediate(destination)
        } else {
            Operand::new_register(destination)
        };
        let source = if source_is_immediate_value {
            Operand::Immediate(source)
        } else {
            Operand::new_register(source)
        };
        Ok(Self {
            command,
            operand_count,
            destination,
            source,
            raw_bytes: *bytes,
        })
    }
}

impl fmt::Debug for NavigationCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavigationCommand")
            .field("command", &self.command)
            .field("operand_count", &self.operand_count)
            .field("destination", &self.destination)
            .field("source", &self.source)
            .finish()?;
        write!(f, " with raw bytes: {:02x?}", self.raw_bytes)
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Command {
    Branch(Branch),
    Compare(Compare),
    Set(Set),
}

#[derive(Clone, Copy, Debug)]
pub enum Branch {
    Nop,
    GoTo,
    Break,
    JumpObject,
    JumpTitle,
    CallObject,
    CallTitle,
    Resume,
    PlayList,
    PlayItem,
    PlayMark,
    Terminate,
    LinkItem,
    LinkMark,
}

#[derive(Clone, Copy, Debug)]
pub enum Compare {
    Bc,
    Eq,
    Ne,
    Ge,
    Gt,
    Le,
    Lt,
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug)]
pub enum Set {
    Move,
    Swap,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Rnd,
    And,
    Or,
    Xor,
    Bitset,
    Bitclr,
    ShiftLeft,
    ShiftRight,
    SetStream,
    SetNVTimer,
    ButtonPage,
    EnableButton,
    DisableButton,
    SetSecondaryStream,
    PopupOff,
    StillOn,
    StillOff,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperandCount {
    None,
    DestinationOnly,
    DestinationAndSource,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operand {
    Immediate(u32),
    /// General-purpose register. Valid values are 0 to 4095 inclusive.
    Gpr(u16),
    /// Player status register. PSR 19 is the country code. PSR 20 is the region.
    Psr(u8),
    Unknown(u32),
}

impl Operand {
    fn new_register(num: u32) -> Operand {
        if (num & 0x8000_0000) != 0 {
            let num = num & !0x8000_0000;
            if num < 128 {
                Operand::Psr(num.try_into().unwrap())
            } else {
                Operand::Unknown(num)
            }
        } else if num < 4096 {
            Operand::Gpr(num.try_into().unwrap())
        } else {
            Operand::Unknown(num)
        }
    }
}

fn decode_command(
    command_group: u8,
    command_sub_group: u8,
    branch_option: u8,
    compare_option: u8,
    set_option: u8,
) -> Option<Command> {
    // Based on https://github.com/lw/BluRay/wiki/NavigationCommand and
    // https://forum.doom9.org/showthread.php?p=1423615, as used by bd-region.
    Some(
        match (
            command_group,
            command_sub_group,
            branch_option,
            compare_option,
            set_option,
        ) {
            (0, 0, 0, _, _) => Command::Branch(Branch::Nop),
            (0, 0, 1, _, _) => Command::Branch(Branch::GoTo),
            (0, 0, 2, _, _) => Command::Branch(Branch::Break),
            (0, 1, 0, _, _) => Command::Branch(Branch::JumpObject),
            (0, 1, 1, _, _) => Command::Branch(Branch::JumpTitle),
            (0, 1, 2, _, _) => Command::Branch(Branch::CallObject),
            (0, 1, 3, _, _) => Command::Branch(Branch::CallTitle),
            (0, 1, 4, _, _) => Command::Branch(Branch::Resume),
            (0, 2, 0, _, _) => Command::Branch(Branch::PlayList),
            (0, 2, 1, _, _) => Command::Branch(Branch::PlayItem),
            (0, 2, 2, _, _) => Command::Branch(Branch::PlayMark),
            (0, 2, 3, _, _) => Command::Branch(Branch::Terminate),
            (0, 2, 4, _, _) => Command::Branch(Branch::LinkItem),
            (0, 2, 5, _, _) => Command::Branch(Branch::LinkMark),
            (1, _, _, 1, _) => Command::Compare(Compare::Bc),
            (1, _, _, 2, _) => Command::Compare(Compare::Eq),
            (1, _, _, 3, _) => Command::Compare(Compare::Ne),
            (1, _, _, 4, _) => Command::Compare(Compare::Ge),
            (1, _, _, 5, _) => Command::Compare(Compare::Gt),
            (1, _, _, 6, _) => Command::Compare(Compare::Le),
            (1, _, _, 7, _) => Command::Compare(Compare::Lt),
            (2, 0, _, _, 0x1) => Command::Set(Set::Move),
            (2, 0, _, _, 0x2) => Command::Set(Set::Swap),
            (2, 0, _, _, 0x3) => Command::Set(Set::Add),
            (2, 0, _, _, 0x4) => Command::Set(Set::Sub),
            (2, 0, _, _, 0x5) => Command::Set(Set::Mul),
            (2, 0, _, _, 0x6) => Command::Set(Set::Div),
            (2, 0, _, _, 0x7) => Command::Set(Set::Mod),
            (2, 0, _, _, 0x8) => Command::Set(Set::Rnd),
            (2, 0, _, _, 0x9) => Command::Set(Set::And),
            (2, 0, _, _, 0xa) => Command::Set(Set::Or),
            (2, 0, _, _, 0xb) => Command::Set(Set::Xor),
            (2, 0, _, _, 0xc) => Command::Set(Set::Bitset),
            (2, 0, _, _, 0xd) => Command::Set(Set::Bitclr),
            (2, 0, _, _, 0xe) => Command::Set(Set::ShiftLeft),
            (2, 0, _, _, 0xf) => Command::Set(Set::ShiftRight),
            (2, 1, _, _, 0x1) => Command::Set(Set::SetStream),
            (2, 1, _, _, 0x2) => Command::Set(Set::SetNVTimer),
            (2, 1, _, _, 0x3) => Command::Set(Set::ButtonPage),
            (2, 1, _, _, 0x4) => Command::Set(Set::EnableButton),
            (2, 1, _, _, 0x5) => Command::Set(Set::DisableButton),
            (2, 1, _, _, 0x6) => Command::Set(Set::SetSecondaryStream),
            (2, 1, _, _, 0x7) => Command::Set(Set::PopupOff),
            (2, 1, _, _, 0x8) => Command::Set(Set::StillOn),
            (2, 1, _, _, 0x9) => Command::Set(Set::StillOff),
            _ => return None,
        },
    )
}

/// Build a MovieObject.bdmv for tests.
///
/// `pad` zero bytes are inserted between MovieObjects() and `extension`.
/// The extension-data offset in the header points at `extension` when either
/// `pad` or `extension` is non-empty, and is 0 otherwise.
#[cfg(test)]
pub(crate) fn assemble_movie_object(
    version: &[u8; 4],
    objects: &[Vec<[u8; 12]>],
    pad: usize,
    extension: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&(objects.len() as u16).to_be_bytes());
    for commands in objects {
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&(commands.len() as u16).to_be_bytes());
        for command in commands {
            body.extend_from_slice(command);
        }
    }
    let movie_len = (body.len() - 4) as u32;
    body[..4].copy_from_slice(&movie_len.to_be_bytes());

    let ext_pos = 40 + body.len() + pad;
    let ext_off = if extension.is_empty() && pad == 0 {
        0u32
    } else {
        ext_pos as u32
    };

    let mut file = Vec::new();
    file.extend_from_slice(b"MOBJ");
    file.extend_from_slice(version);
    file.extend_from_slice(&ext_off.to_be_bytes());
    file.extend_from_slice(&[0u8; 28]);
    debug_assert_eq!(file.len(), 40);
    file.extend_from_slice(&body);
    file.extend(std::iter::repeat_n(0u8, pad));
    file.extend_from_slice(extension);
    file
}

#[cfg(test)]
pub(crate) fn move_from_psr(psr: u8, dest_gpr: u32) -> [u8; 12] {
    let mut command = [0u8; 12];
    // operand count 2, Set group, subgroup 0.
    command[0] = (2 << 5) | (2 << 3);
    command[3] = 0x01; // Move
    command[4..8].copy_from_slice(&dest_gpr.to_be_bytes());
    command[8..12].copy_from_slice(&(0x8000_0000u32 | u32::from(psr)).to_be_bytes());
    command
}

#[cfg(test)]
pub(crate) fn compare_eq_psr(psr: u8, dest_gpr: u32) -> [u8; 12] {
    let mut command = [0u8; 12];
    // operand count 2, Compare group, subgroup 0.
    command[0] = (2 << 5) | (1 << 3);
    command[2] = 2; // Eq
    command[4..8].copy_from_slice(&dest_gpr.to_be_bytes());
    command[8..12].copy_from_slice(&(0x8000_0000u32 | u32::from(psr)).to_be_bytes());
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(version: &[u8; 4]) -> Vec<u8> {
        let nop = [0u8; 12];
        let objects = vec![
            vec![move_from_psr(20, 0), compare_eq_psr(19, 1), nop],
            vec![move_from_psr(19, 2)],
        ];
        assemble_movie_object(version, &objects, 4, b"EXTDATA!!")
    }

    fn us_patch(region: Region) -> Patch {
        Patch {
            region,
            country: *b"US",
        }
    }

    #[test]
    fn parses_and_round_trips_0200_0030_and_0300() {
        for version in [b"0200", b"0030", b"0300"] {
            let bytes = sample(version);
            let file = MovieObjectFile::parse(&bytes).unwrap();
            assert_eq!(
                file.serialize(),
                bytes,
                "version {}",
                std::str::from_utf8(version).unwrap()
            );
            assert_eq!(
                &file.header[0..8],
                [b"MOBJ".as_slice(), version.as_slice()].concat().as_slice()
            );
            assert_eq!(file.movie_objects.movie_objects.len(), 2);
            assert_eq!(
                file.movie_objects.movie_objects[0]
                    .navigation_commands
                    .len(),
                3
            );
            assert_eq!(
                file.extension_data,
                [
                    0, 0, 0, 0, b'E', b'X', b'T', b'D', b'A', b'T', b'A', b'!', b'!'
                ]
            );
            let ext = file.extension_start() as usize;
            assert_ne!(ext, 0);
            assert_eq!(&bytes[ext..], b"EXTDATA!!");
            assert_eq!(
                file.movie_objects.movie_objects[0].navigation_commands[0].source,
                Operand::Psr(20)
            );
            assert_eq!(
                file.movie_objects.movie_objects[0].navigation_commands[1].source,
                Operand::Psr(19)
            );
        }
    }

    #[test]
    fn round_trip_guard_rejects_a_serializer_mismatch() {
        let bytes = sample(b"0200");
        let mut file = MovieObjectFile::parse(&bytes).unwrap();
        assert!(require_round_trip(&bytes, &file).is_ok());
        file.movie_objects.byte_len = file.movie_objects.byte_len.wrapping_add(1);
        assert!(matches!(
            require_round_trip(&bytes, &file),
            Err(Error::RoundTrip)
        ));
    }

    #[test]
    fn rejects_bad_magic_truncated_and_undecodable_commands() {
        assert!(matches!(
            MovieObjectFile::parse(b"MOBJ0100"),
            Err(Error::TruncatedHeader)
        ));
        let mut bad_ver = sample(b"0200");
        bad_ver[4..8].copy_from_slice(b"0100");
        assert!(matches!(
            MovieObjectFile::parse(&bad_ver),
            Err(Error::BadMagic(_))
        ));

        let undecodable = {
            let mut command = move_from_psr(20, 0);
            command[3] = 0; // Set subgroup with no set option does not decode.
            assemble_movie_object(b"0200", &[vec![command]], 0, b"")
        };
        assert!(matches!(
            MovieObjectFile::parse(&undecodable),
            Err(Error::NavigationCommandInvalid { .. })
        ));
        assert!(patch_bytes(&undecodable, us_patch(Region::A)).is_err());
    }

    #[test]
    fn patches_psr20_and_psr19_and_preserves_extension() {
        for version in [b"0200", b"0030", b"0300"] {
            let original = sample(version);
            let ext = u32::from_be_bytes(original[8..12].try_into().unwrap()) as usize;
            let patched = patch_bytes(&original, us_patch(Region::B)).unwrap();
            assert_eq!(patched.commands, 3, "two PSR 19 reads and one PSR 20 read");
            assert_eq!(patched.bytes.len(), original.len());
            assert_eq!(&patched.bytes[8..12], &original[8..12], "extension offset");
            assert_eq!(&patched.bytes[ext..], &original[ext..], "extension payload");
            assert_eq!(&patched.bytes[0..8], &original[0..8]);

            let file = MovieObjectFile::parse(&patched.bytes).unwrap();
            assert_eq!(file.serialize(), patched.bytes);
            let commands = &file.movie_objects.movie_objects[0].navigation_commands;
            assert_eq!(commands[0].source, Operand::Immediate(Region::B.value()));
            assert_eq!(commands[0].raw_bytes[1] & (1 << 6), 1 << 6);
            assert_eq!(
                &commands[0].raw_bytes[8..12],
                &Region::B.value().to_be_bytes()
            );
            assert_eq!(
                commands[1].source,
                Operand::Immediate(u32::from_be_bytes(*b"\0\0US"))
            );
            assert_eq!(&commands[1].raw_bytes[8..12], b"\0\0US");
            // The NOP sitting between the checks is untouched, and so is a
            // command that merely names PSR 20 as a destination.
            assert_eq!(commands[2].raw_bytes, [0u8; 12]);
            assert_eq!(
                file.movie_objects.movie_objects[1].navigation_commands[0].source,
                Operand::Immediate(u32::from_be_bytes(*b"\0\0US"))
            );

            let again = patch_bytes(&patched.bytes, us_patch(Region::B)).unwrap();
            assert_eq!(
                again.commands, 0,
                "immediates are not patched a second time"
            );
            assert_eq!(again.bytes, patched.bytes);
        }
    }

    #[test]
    fn leaves_psr_destinations_alone() {
        let mut dest_psr20 = move_from_psr(1, 0);
        dest_psr20[4..8].copy_from_slice(&0x8000_0014u32.to_be_bytes());
        let bytes = assemble_movie_object(
            b"0030",
            &[vec![dest_psr20, move_from_psr(20, 3)]],
            2,
            b"UHD",
        );
        let patched = patch_bytes(
            &bytes,
            Patch {
                region: Region::C,
                country: *b"JP",
            },
        )
        .unwrap();
        assert_eq!(patched.commands, 1);
        let file = MovieObjectFile::parse(&patched.bytes).unwrap();
        let commands = &file.movie_objects.movie_objects[0].navigation_commands;
        assert_eq!(commands[0].destination, Operand::Psr(20));
        assert_eq!(commands[0].raw_bytes, dest_psr20);
        assert_eq!(commands[1].source, Operand::Immediate(Region::C.value()));
        let ext = file.extension_start() as usize;
        assert_eq!(&patched.bytes[ext..], b"UHD");
    }

    #[test]
    fn open_reads_a_file_and_reports_io_errors() {
        let dir = std::env::temp_dir().join(format!(
            "bdmount-mobj-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MovieObject.bdmv");
        let bytes = sample(b"0200");
        std::fs::write(&path, &bytes).unwrap();
        let file = MovieObjectFile::open(&path).unwrap();
        assert_eq!(file.serialize(), bytes);
        let missing = dir.join("missing.bdmv");
        assert!(matches!(
            MovieObjectFile::open(&missing),
            Err(Error::Io { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn country_parser_accepts_letters_only() {
        assert_eq!(parse_country("us").unwrap(), "US");
        assert_eq!(parse_country("JP").unwrap(), "JP");
        assert!(parse_country("USA").is_err());
        assert!(parse_country("U1").is_err());
        assert!(parse_country("u").is_err());
    }
}
