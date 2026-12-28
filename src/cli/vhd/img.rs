//! `img.vhd <image> <verb>`: an errand inside a VHD disk image, without a
//! hypervisor.
//!
//! The verbs are the shared set for disk images: `info`/`get`, `read`,
//! `write`, `create`, `resize`, `set`. Metadata is JSON (or `--text`); the
//! guest's bytes are raw. `read` with no range streams the whole virtual
//! disk, so converting to a raw image is reading it. `resize` grows fixed
//! and dynamic images; shrinking is refused before anything is changed. A
//! verb the library cannot do yet still exists and answers `not
//! implemented` with exit status 3, so a script moved between formats
//! fails loudly instead of meaning something else.

use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use clap::{value_parser, Arg, ArgAction, ArgMatches, Command as Cmd};

use fs_core::cli::{CliError, Json, Outcome, Tool};
use img_vhd::format::footer_offsets as at;
use img_vhd::{DiskType, VhdReader};

pub const TOOL: Tool = Tool {
    name: "img.vhd",
    verb: "img",
    section: 1,
    usage_exit: fs_core::cli::output::EXIT_USAGE,
    about: "Report, read and write a VHD disk image without a hypervisor",
    command,
    run,
};

/// The canonical keys every `img.<fmt>` answers, in the shared order.
/// The format's own fields are nested under `vhd`.
pub const KEYS: &[&str] = &[
    "format",
    "virtual_size",
    "block_size",
    "backing",
    "dirty",
    "vhd",
];

/// The keys `set` accepts, and the values each takes.
pub const SETTABLE: &[&str] = &["vhd.saved_state"];

/// How much of the guest is moved at a time.
const CHUNK: usize = 1 << 20;

fn command() -> Cmd {
    Cmd::new("img.vhd")
        .about("Report, read and write a VHD disk image without a hypervisor")
        .long_about(
            "Work inside a VHD (Virtual PC / Hyper-V) disk image directly: fixed, dynamic \
             and differencing images, no hypervisor and no conversion tool.\n\n\
             Metadata is JSON on stdout (--text for people); `read` writes the guest's raw \
             bytes, the whole virtual disk when no range is given, so converting to a raw \
             image is reading it. A failure is {\"error\": \"...\", \"code\": N} on stderr, \
             N being the exit status: 1 failed, 2 wrong command line, 3 not implemented.",
        )
        .arg(
            Arg::new("image")
                .value_name("IMAGE")
                .help("The VHD image file")
                .value_parser(value_parser!(OsString))
                .required(true),
        )
        .args(fs_core::cli::format_args().map(|a| a.global(true)))
        .subcommand_required(true)
        .subcommand(key_command(
            "info",
            "Report the image's properties, or one of them",
        ))
        .subcommand(key_command(
            "get",
            "The same as info: every property, or one of them",
        ))
        .subcommand(
            Cmd::new("read")
                .about("Write the guest's bytes to stdout, or to a file with -o: the whole disk, or a range")
                .arg(byte_count("offset", "Where to start, in the guest (default 0)"))
                .arg(byte_count(
                    "length",
                    "How many bytes (default: to the end of the virtual disk)",
                ))
                .arg(
                    Arg::new("output")
                        .short('o')
                        .long("output")
                        .value_name("FILE")
                        .value_parser(value_parser!(OsString))
                        .help("Write here instead of stdout (zero runs are left sparse)"),
                )
                .after_help(
                    "Examples:\n  img.vhd disk.vhd read -o disk.raw\n  \
                     img.vhd disk.vhd read --offset 0 --length 512 | xxd\n  \
                     img.vhd disk.vhd read --offset 1M --length 64K > chunk.bin",
                ),
        )
        .subcommand(
            Cmd::new("write")
                .about("Write the bytes on stdin into the guest at an offset")
                .arg(byte_count("offset", "Where to write, in the guest").required(true))
                .after_help(
                    "Examples:\n  img.vhd disk.vhd write --offset 0 < mbr.bin\n  \
                     img.vhd src.vhd read | img.vhd dst.vhd write --offset 0\n  \
                     printf 'hello' | img.vhd disk.vhd write --offset 1M\n\n\
                     Input that would run past the end of the virtual disk is refused before \
                     anything is written. In a differencing image only the sectors written \
                     are marked as the child's; the rest still read through to its parent.",
                ),
        )
        .subcommand(
            Cmd::new("create")
                .about("Create a new, empty fixed, dynamic or differencing image")
                .arg(
                    Arg::new("size")
                        .value_name("SIZE")
                        .help("The virtual disk's size: bytes, or with K, M, G, T (a multiple of 512)")
                        .value_parser(super::size::parse)
                        .required(true),
                )
                .arg(
                    Arg::new("type")
                        .long("type")
                        .value_name("TYPE")
                        .value_parser(["fixed", "dynamic", "differencing"])
                        .default_value("dynamic")
                        .help("fixed: every byte allocated up front; dynamic: blocks allocated as written; differencing: a child over --parent"),
                )
                .arg(
                    Arg::new("parent")
                        .long("parent")
                        .value_name("PARENT")
                        .value_parser(value_parser!(OsString))
                        .help("A differencing image's parent VHD, beside the child"),
                )
                .arg(byte_count(
                    "block-size",
                    "A dynamic image's block size, a power of two of at least 512 (default 2M)",
                ))
                .arg(
                    Arg::new("force")
                        .long("force")
                        .action(ArgAction::SetTrue)
                        .help("Replace IMAGE if it already exists"),
                )
                .after_help(
                    "Examples:\n  img.vhd new.vhd create 64M\n  \
                     img.vhd new.vhd create 1G --type fixed\n  \
                     img.vhd new.vhd create 10G --block-size 512K\n  \
                     img.vhd child.vhd create 8M --type differencing --parent parent.vhd\n\n\
                     The size is rounded up to one the footer's CHS geometry describes, as \
                     other VHD tools do; `virtual_size` in the report is the size created. \
                     A differencing image must be the same virtual size as its parent.",
                ),
        )
        .subcommand(
            Cmd::new("set")
                .about("Change a supported footer property")
                .arg(
                    Arg::new("key")
                        .value_name("KEY")
                        .help(format!("One of: {}", SETTABLE.join(", ")))
                        .required(true),
                )
                .arg(Arg::new("value").value_name("VALUE").required(true))
                .after_help(
                    "Accepted keys:\n  vhd.saved_state true|false   Set the footer's saved-state flag\n\n\
                     Examples:\n  img.vhd disk.vhd set vhd.saved_state false\n\n\
                     The updated footer is written to the trailing slot and, for dynamic and \
                     differencing images, to the offset-0 mirror with a valid checksum. A fixed \
                     image has no mirror. Unknown keys and values other than true or false are \
                     refused (exit 2), and a read-only image is refused (exit 1); the image is \
                     left untouched in every refusal.",
                ),
        )
        .subcommand(
            Cmd::new("resize")
                .about("Grow a fixed or dynamic virtual disk (shrinking is refused)")
                .arg(
                    Arg::new("size")
                        .value_name("SIZE")
                        .help("The new virtual disk size: bytes, or with K, M, G, T (a multiple of 512)")
                        .value_parser(super::size::parse)
                        .required(true),
                )
                .after_help(
                    "Examples:\n  img.vhd disk.vhd resize 20G\n\n\
                     Only growth is supported: a size at or below the current virtual size \
                     is refused (exit 1) before the image is changed. The size is rounded up \
                     to a whole CHS geometry, as `create` rounds it.",
                ),
        )
        .after_help(
            "Examples:\n  img.vhd disk.vhd info\n  \
             img.vhd disk.vhd get virtual_size --text\n  \
             img.vhd disk.vhd read -o disk.raw\n  \
             img.vhd disk.vhd read --offset 0 --length 512 | xxd",
        )
}

fn byte_count(id: &'static str, help: &'static str) -> Arg {
    Arg::new(id)
        .long(id)
        .value_name("BYTES")
        .help(help)
        .value_parser(super::size::parse)
}

fn key_command(name: &'static str, about: &'static str) -> Cmd {
    Cmd::new(name)
        .about(about)
        .arg(
            Arg::new("key")
                .value_name("KEY")
                .help(format!("One of: {} (or vhd.<field>)", KEYS.join(", "))),
        )
        .after_help(format!(
            "Examples:\n  img.vhd disk.vhd {name}\n  \
             img.vhd disk.vhd {name} virtual_size --text\n  \
             img.vhd disk.vhd {name} vhd.disk_type"
        ))
}

fn run(matches: &ArgMatches) -> Result<Outcome, CliError> {
    let image = Path::new(
        matches
            .get_one::<OsString>("image")
            .expect("clap requires the image"),
    );
    let (verb, sub) = matches.subcommand().expect("clap requires a verb");
    match verb {
        "info" | "get" => get(image, sub.get_one::<String>("key").map(String::as_str)),
        "read" => read(
            image,
            sub.get_one::<u64>("offset").copied(),
            sub.get_one::<u64>("length").copied(),
            sub.get_one::<OsString>("output").map(PathBuf::from),
        ),
        "write" => write(
            image,
            *sub.get_one::<u64>("offset")
                .expect("clap requires the offset"),
        ),
        "create" => create(
            image,
            *sub.get_one::<u64>("size").expect("clap requires the size"),
            sub.get_one::<String>("type")
                .expect("clap defaults the type"),
            sub.get_one::<OsString>("parent").map(PathBuf::from),
            sub.get_one::<u64>("block-size").copied(),
            sub.get_flag("force"),
        ),
        "set" => set(
            image,
            sub.get_one::<String>("key").expect("clap requires the key"),
            sub.get_one::<String>("value")
                .expect("clap requires the value"),
        ),
        "resize" => resize(
            image,
            *sub.get_one::<u64>("size").expect("clap requires the size"),
        ),
        other => unreachable!("clap knows no verb {other}"),
    }
}

fn vhd_error(image: &Path, e: img_vhd::Error) -> CliError {
    CliError::failed(format!("{}: {e}", image.display()))
}

/// Change one property from the documented allowlist.
fn set(image: &Path, key: &str, value: &str) -> Result<Outcome, CliError> {
    match key {
        "vhd.saved_state" => {
            let saved = match value {
                "true" => true,
                "false" => false,
                other => {
                    return Err(CliError::usage(format!(
                        "invalid value {other:?} for vhd.saved_state: expected true or false"
                    )));
                }
            };
            let mut r = VhdReader::open_rw(image).map_err(|e| vhd_error(image, e))?;
            r.set_saved_state(saved).map_err(|e| vhd_error(image, e))?;
            Ok(Outcome::report(Json::object([(key, Json::from(saved))])))
        }
        other => Err(CliError::usage(format!(
            "no settable key {other:?}; the keys are {}",
            SETTABLE.join(", ")
        ))),
    }
}

fn open(image: &Path) -> Result<VhdReader, CliError> {
    VhdReader::open(image).map_err(|e| vhd_error(image, e))
}

fn disk_type_name(t: DiskType) -> &'static str {
    match t {
        DiskType::Fixed => "fixed",
        DiskType::Dynamic => "dynamic",
        DiskType::Differencing => "differencing",
    }
}

fn be_u16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be_u32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// A four-character code (`qemu`, `vpc `, `Wi2k`) as text, its padding
/// dropped. Bytes that are not printable ASCII are shown as hex instead,
/// so the value is always valid JSON text and never silently lossy.
fn four_cc(bytes: &[u8]) -> String {
    if bytes
        .iter()
        .all(|b| b.is_ascii_graphic() || *b == b' ' || *b == 0)
    {
        String::from_utf8_lossy(bytes)
            .trim_end_matches([' ', '\0'])
            .to_string()
    } else {
        format!("0x{}", hex(bytes))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The standard 8-4-4-4-12 form of a 16-byte id, in the byte order it is
/// stored.
fn uuid_text(id: &[u8; 16]) -> String {
    let h = hex(id);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Seconds between the Unix epoch and the VHD epoch, 2000-01-01T00:00:00Z.
const VHD_EPOCH_UNIX: u64 = 946_684_800;

/// The envelope: the shared keys first, the format's own under `vhd`.
pub fn envelope(r: &VhdReader) -> Json {
    let f = r.footer();
    let b = r.footer_bytes();
    let dynamic = r.dynamic_header();
    let parent = dynamic.filter(|_| r.disk_type() == DiskType::Differencing);
    let creator_version = be_u32(b, at::CREATOR_VERSION);
    let version = f.file_format_version;
    Json::object([
        ("format", Json::from("vhd")),
        ("virtual_size", Json::from(r.virtual_size())),
        (
            "block_size",
            // A fixed image has no blocks: null, not a number a script
            // would do arithmetic with.
            dynamic.map_or(Json::Null, |d| Json::from(d.block_size)),
        ),
        ("backing", Json::from(parent.map(|h| h.parent_name.clone()))),
        // The format records no dirty state: a VHD has no journal, no
        // refcounts and no in-use flag.
        ("dirty", Json::from(false)),
        (
            "vhd",
            Json::object([
                ("disk_type", Json::from(disk_type_name(r.disk_type()))),
                ("original_size", Json::from(f.original_size)),
                ("current_size", Json::from(f.current_size)),
                (
                    "geometry",
                    Json::object([
                        ("cylinders", Json::from(be_u16(b, at::DISK_GEOMETRY))),
                        ("heads", Json::from(u16::from(b[at::DISK_GEOMETRY + 2]))),
                        (
                            "sectors_per_track",
                            Json::from(u16::from(b[at::DISK_GEOMETRY + 3])),
                        ),
                    ]),
                ),
                (
                    "creator",
                    Json::object([
                        (
                            "application",
                            Json::from(four_cc(
                                &b[at::CREATOR_APPLICATION..at::CREATOR_APPLICATION + 4],
                            )),
                        ),
                        (
                            "version",
                            Json::from(format!(
                                "{}.{}",
                                creator_version >> 16,
                                creator_version & 0xffff
                            )),
                        ),
                        (
                            "host_os",
                            Json::from(four_cc(&b[at::CREATOR_HOST_OS..at::CREATOR_HOST_OS + 4])),
                        ),
                    ]),
                ),
                (
                    "file_format_version",
                    Json::from(format!("{}.{}", version >> 16, version & 0xffff)),
                ),
                ("unique_id", Json::from(uuid_text(&f.unique_id))),
                (
                    "timestamp",
                    Json::from(u64::from(be_u32(b, at::TIMESTAMP)) + VHD_EPOCH_UNIX),
                ),
                ("saved_state", Json::from(b[at::SAVED_STATE] != 0)),
                (
                    "footer_recovered_from_mirror",
                    Json::from(r.footer_recovered_from_mirror()),
                ),
                (
                    "block_count",
                    dynamic.map_or(Json::Null, |d| Json::from(d.max_table_entries)),
                ),
                (
                    "parent",
                    parent.map_or(Json::Null, |h| {
                        Json::object([
                            ("name", Json::from(h.parent_name.as_str())),
                            ("unique_id", Json::from(uuid_text(&h.parent_unique_id))),
                        ])
                    }),
                ),
            ]),
        ),
    ])
}

fn get(image: &Path, key: Option<&str>) -> Result<Outcome, CliError> {
    let all = envelope(&open(image)?);
    let Some(key) = key else {
        return Ok(Outcome::report(all));
    };
    let mut value = Some(&all);
    for part in key.split('.') {
        value = value.and_then(|v| v.get(part));
    }
    let Some(value) = value else {
        return Err(CliError::usage(format!(
            "no key {key:?}; the keys are {} (and vhd.<field>)",
            KEYS.join(", ")
        )));
    };
    let text = value.to_text();
    Ok(Outcome::report(Json::object([(key, value.clone())])).with_text(text))
}

/// The range a `read` covers: `offset` (default 0) for `length` bytes
/// (default: to the end), refused whole if any of it is past the end, so
/// nothing is written for a range that cannot be served.
fn range(size: u64, offset: Option<u64>, length: Option<u64>) -> Result<(u64, u64), CliError> {
    let offset = offset.unwrap_or(0);
    if offset > size {
        return Err(CliError::failed(format!(
            "--offset {offset} is past the end of the {size}-byte virtual disk"
        )));
    }
    let length = length.unwrap_or(size - offset);
    if offset.checked_add(length).is_none_or(|end| end > size) {
        return Err(CliError::failed(format!(
            "{length} bytes at {offset} run past the end of the {size}-byte virtual disk"
        )));
    }
    Ok((offset, length))
}

/// Stream the guest's bytes. Each chunk is read before it is written, so
/// an image that turns out unreadable part-way stops with status 1; what
/// can be refused up front (no image, a range past the end, an output that
/// aliases the image) is refused before a byte is written. `-o FILE` stages
/// into a private temporary file beside FILE and persists it atomically, so
/// FILE is never left half written, and skips runs of zeros so a mostly
/// empty disk makes a sparse file.
fn read(
    image: &Path,
    offset: Option<u64>,
    length: Option<u64>,
    output: Option<PathBuf>,
) -> Result<Outcome, CliError> {
    let r = open(image)?;
    let (offset, length) = range(r.virtual_size(), offset, length)?;
    let mut buf = vec![0u8; CHUNK];
    match output {
        None => {
            let mut out = std::io::stdout().lock();
            let mut at = offset;
            let end = offset + length;
            while at < end {
                let n = CHUNK.min((end - at) as usize);
                r.read_at(at, &mut buf[..n])
                    .map_err(|e| vhd_error(image, e))?;
                if let Err(e) = out.write_all(&buf[..n]) {
                    // A closed pipe (`| head -c 512`) is the reader's
                    // choice, not a failure.
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        return Ok(Outcome::done());
                    }
                    return Err(CliError::failed(format!("write stdout: {e}")));
                }
                at += n as u64;
            }
            if let Err(e) = out.flush() {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(CliError::failed(format!("write stdout: {e}")));
                }
            }
        }
        Some(dest) => {
            // Replacing the image being read would destroy the source; any
            // spelling or symlink that resolves to the same file counts.
            if let (Ok(output), Ok(source)) = (
                same_file::Handle::from_path(&dest),
                same_file::Handle::from_path(image),
            ) {
                if output == source {
                    return Err(CliError::failed(format!(
                        "{}: output is the image being read",
                        dest.display()
                    )));
                }
            }
            let parent = dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let io = |e: std::io::Error| CliError::failed(format!("write {}: {e}", dest.display()));
            // An unpredictable name in the destination directory, created
            // with create_new at mode 0600, so a stale predictable path or
            // symlink cannot redirect or clobber the staging file.
            let mut temp = tempfile::Builder::new()
                .prefix(".img.vhd.")
                .tempfile_in(parent)
                .map_err(io)?;
            let copied = (|| -> Result<(), CliError> {
                let mut at = offset;
                let end = offset + length;
                while at < end {
                    let n = CHUNK.min((end - at) as usize);
                    r.read_at(at, &mut buf[..n])
                        .map_err(|e| vhd_error(image, e))?;
                    if buf[..n].iter().all(|b| *b == 0) {
                        temp.as_file_mut()
                            .seek(SeekFrom::Current(n as i64))
                            .map_err(io)?;
                    } else {
                        temp.as_file_mut().write_all(&buf[..n]).map_err(io)?;
                    }
                    at += n as u64;
                }
                // A trailing run of zeros was skipped, not written: the
                // length is set, not implied.
                temp.as_file_mut().set_len(length).map_err(io)?;
                temp.as_file().sync_all().map_err(io)
            })();
            if let Err(e) = copied {
                // Dropping the NamedTempFile removes the staging file.
                return Err(e);
            }
            temp.persist(&dest).map_err(|e| {
                CliError::failed(format!("rename to {}: {}", dest.display(), e.error))
            })?;
        }
    }
    Ok(Outcome::done())
}

/// The default dynamic block size, the one Hyper-V and qemu-img use.
const DEFAULT_BLOCK_SIZE: u64 = 2 * 1024 * 1024;

/// Stage nonseekable input before writing to the destination. An
/// oversized pipe or a read error must leave the image untouched.
fn spool_input(input: impl Read, room: u64) -> std::io::Result<(std::fs::File, u64)> {
    let mut spool = tempfile::tempfile()?;
    let count = std::io::copy(&mut input.take(room.saturating_add(1)), &mut spool)?;
    spool.rewind()?;
    Ok((spool, count))
}

/// Stdin as a regular file, when it is one.
#[cfg(unix)]
fn stdin_file() -> Option<std::fs::File> {
    use std::os::fd::AsFd;
    let fd = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
    let file = std::fs::File::from(fd);
    file.metadata().ok().filter(|m| m.is_file()).map(|_| file)
}

/// Elsewhere stdin is always read as a pipe. Measured on Windows: a pipe's
/// handle answers `metadata()` as a file of the bytes queued so far, so a
/// pipe was taken for a file and its length checked before it was full.
#[cfg(not(unix))]
fn stdin_file() -> Option<std::fs::File> {
    None
}

/// Whether stdin is the file at `image`: an image written from itself
/// grows as it is read, each block it allocates landing where the next
/// read comes from.
/// Asked of the operating system, so another name for the image is caught
/// too, on Windows as on Unix. Stdin that is no file is not the image.
fn stdin_is(image: &Path) -> bool {
    match (
        same_file::Handle::stdin(),
        same_file::Handle::from_path(image),
    ) {
        (Ok(input), Ok(image)) => input == image,
        _ => false,
    }
}

/// Write everything on stdin into the guest at `offset`.
///
/// Everything that can be refused is refused before the first byte is
/// written: a differencing image, input that would run past the end of the
/// virtual disk, and the image itself redirected onto stdin.
fn write(image: &Path, offset: u64) -> Result<Outcome, CliError> {
    let r = VhdReader::open_rw(image).map_err(|e| vhd_error(image, e))?;
    if !r.writable() {
        // The library says why; an empty write asks it without writing.
        return Err(match r.write_at(0, &[]) {
            Err(img_vhd::Error::ReadOnly(why)) => {
                CliError::not_implemented(format!("write: {}: {why}", image.display()))
            }
            Err(e) => vhd_error(image, e),
            Ok(()) => CliError::failed(format!("{}: not writable", image.display())),
        });
    }
    let size = r.virtual_size();
    if offset > size {
        return Err(CliError::failed(format!(
            "--offset {offset} is past the end of the {size}-byte virtual disk"
        )));
    }
    let room = size - offset;
    let too_long = |n: u64| {
        CliError::failed(format!(
            "{n} bytes at {offset} run past the end of the {size}-byte virtual disk"
        ))
    };
    let stdin_error = |e: std::io::Error| CliError::failed(format!("read stdin: {e}"));
    if stdin_is(image) {
        return Err(CliError::failed(format!(
            "{}: stdin is the image being written",
            image.display()
        )));
    }
    let (input, length) = match stdin_file() {
        Some(mut file) => {
            let len = file.metadata().map_err(stdin_error)?.len();
            let at = file.stream_position().map_err(stdin_error)?;
            let n = len.saturating_sub(at);
            if n > room {
                return Err(too_long(n));
            }
            (file, n)
        }
        None => {
            let (spool, length) = spool_input(std::io::stdin().lock(), room)
                .map_err(|e| CliError::failed(format!("stage stdin: {e}")))?;
            if length > room {
                return Err(CliError::failed(format!(
                    "stdin holds more than the {room} bytes from {offset} to the end of the \
                     {size}-byte virtual disk"
                )));
            }
            (spool, length)
        }
    };
    // Stream at most the length just checked, even if a redirected
    // regular file grows while the command is reading it.
    let mut input = input.take(length);
    let mut buf = vec![0u8; CHUNK];
    let mut at = offset;
    loop {
        let got = input.read(&mut buf).map_err(stdin_error)?;
        if got == 0 {
            break;
        }
        r.write_at(at, &buf[..got])
            .map_err(|e| vhd_error(image, e))?;
        at += got as u64;
    }
    let written = at - offset;
    r.flush_writes().map_err(|e| vhd_error(image, e))?;
    let report = Json::object([
        ("offset", Json::from(offset)),
        ("bytes", Json::from(written)),
    ]);
    Ok(Outcome::report(report).with_text(format!("wrote {written} bytes at {offset}")))
}

/// Create a new, empty image at `image` and report it.
fn create(
    image: &Path,
    size: u64,
    kind: &str,
    parent: Option<PathBuf>,
    block_size: Option<u64>,
    force: bool,
) -> Result<Outcome, CliError> {
    if size == 0 || !size.is_multiple_of(512) {
        return Err(CliError::usage(format!(
            "SIZE {size} is not a positive multiple of 512"
        )));
    }
    if kind == "fixed" && block_size.is_some() {
        return Err(CliError::usage(
            "--block-size is for a dynamic image; a fixed one has no blocks",
        ));
    }
    if kind == "differencing" && parent.is_none() {
        return Err(CliError::usage(
            "--parent is required for a differencing image",
        ));
    }
    if kind != "differencing" && parent.is_some() {
        return Err(CliError::usage("--parent is for a differencing image"));
    }
    let block_size = block_size.unwrap_or(DEFAULT_BLOCK_SIZE);
    let block_size = u32::try_from(block_size)
        .ok()
        .filter(|b| b.is_power_of_two() && *b >= 512)
        .ok_or_else(|| {
            CliError::usage(format!(
                "--block-size {block_size} is not a power of two from 512 to 2 GiB"
            ))
        })?;
    let existed = image.exists();
    if existed && !force {
        return Err(CliError::failed(format!(
            "{} already exists; pass --force to replace it",
            image.display()
        )));
    }
    let made = match kind {
        "fixed" => VhdReader::create_fixed(image, size),
        "dynamic" => VhdReader::create_dynamic(image, size, block_size),
        "differencing" => {
            VhdReader::create_differencing(image, parent.expect("checked above"), size, block_size)
        }
        other => unreachable!("clap knows no type {other}"),
    };
    let r = match made {
        Ok(r) => r,
        Err(e) => {
            // Nothing half made is left behind where there was nothing.
            if !existed {
                let _ = std::fs::remove_file(image);
            }
            return Err(vhd_error(image, e));
        }
    };
    let created = r.virtual_size();
    let mut text = format!(
        "created {} VHD {}: {created} bytes virtual",
        disk_type_name(r.disk_type()),
        image.display()
    );
    if created != size {
        text.push_str(&format!(
            " (asked for {size}; rounded up to a whole CHS geometry)"
        ));
    }
    Ok(Outcome::report(envelope(&r)).with_text(text))
}

/// Grow the image at `image` to `size` and report the resulting image.
fn resize(image: &Path, size: u64) -> Result<Outcome, CliError> {
    if size == 0 || !size.is_multiple_of(512) {
        return Err(CliError::usage(format!(
            "SIZE {size} is not a positive multiple of 512"
        )));
    }
    let r = VhdReader::resize(image, size).map_err(|e| vhd_error(image, e))?;
    let resized = r.virtual_size();
    let mut text = format!("resized {}: {resized} bytes virtual", image.display());
    if resized != size {
        text.push_str(&format!(
            " (asked for {size}; rounded up to a whole CHS geometry)"
        ));
    }
    Ok(Outcome::report(envelope(&r)).with_text(text))
}

#[cfg(test)]
mod tests {
    #[test]
    fn pipe_staging_reads_in_chunks_and_stops_one_byte_past_capacity() {
        struct CountReads {
            remaining: u64,
            largest_request: usize,
        }

        impl std::io::Read for CountReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.largest_request = self.largest_request.max(buf.len());
                let count = self.remaining.min(buf.len() as u64) as usize;
                self.remaining -= count as u64;
                buf[..count].fill(0x5a);
                Ok(count)
            }
        }

        let room = 8 * super::CHUNK as u64;
        let mut reader = CountReads {
            remaining: room + 9,
            largest_request: 0,
        };
        let (mut staged, length) = super::spool_input(&mut reader, room).unwrap();
        assert_eq!(length, room + 1);
        assert_eq!(reader.remaining, 8);
        assert!(reader.largest_request <= super::CHUNK);
        assert_eq!(staged.metadata().unwrap().len(), length);
        let mut first = [0; 1];
        std::io::Read::read_exact(&mut staged, &mut first).unwrap();
        assert_eq!(first, [0x5a]);
    }

    use super::*;

    #[test]
    fn a_range_defaults_to_the_whole_disk_and_refuses_the_far_side() {
        assert_eq!(range(1000, None, None).ok(), Some((0, 1000)));
        assert_eq!(range(1000, Some(10), None).ok(), Some((10, 990)));
        assert_eq!(range(1000, None, Some(10)).ok(), Some((0, 10)));
        assert_eq!(range(1000, Some(1000), None).ok(), Some((1000, 0)));
        assert!(range(1000, Some(1001), None).is_err());
        assert!(range(1000, Some(990), Some(11)).is_err());
        assert!(range(1000, Some(u64::MAX), Some(2)).is_err());
    }

    #[test]
    fn identifiers_read_the_way_the_format_writes_them() {
        assert_eq!(four_cc(b"vpc "), "vpc");
        assert_eq!(four_cc(b"Wi2k"), "Wi2k");
        assert_eq!(four_cc(b"\x01\x02ab"), "0x01026162");
        assert_eq!(
            uuid_text(&[
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ]),
            "00112233-4455-6677-8899-aabbccddeeff"
        );
    }
}
