//! Screenshots and screen recordings of a booted simulator (`simctl io screenshot|recordVideo`).
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::execute::{SimctlOutcome, push_fmt};
use crate::ns_error::{NsError, no_such_folder};
use crate::screen_mask::{self, Cut, Mask};
use crate::session::{unix_http_get, unix_http_post};
use crate::{IoAction, SimctlParseError};

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
const PACKET_MAGIC: [u8; 4] = *b"XSF0";
const PACKET_HEADER_LEN: usize = 25;
const PACKET_CODEC_H264: u8 = 1;
const MAX_PACKET_BYTES: usize = 16 * 1024 * 1024;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
/// How often a wait looks whether the recording should end.
const READ_TICK: Duration = Duration::from_millis(100);
const HEAD_WAIT: Duration = Duration::from_secs(5);
/// A packet that has begun arrives within this time.
const PACKET_WAIT: Duration = Duration::from_secs(5);
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(10);
/// How long the end of a recording waits for a picture of the final screen.
const LAST_FRAME_WAIT: Duration = Duration::from_secs(1);

/// How `io recordVideo` encodes the movie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MovieCodec {
    #[default]
    Hevc,
    H264,
}

/// Image types of `io screenshot --type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageType {
    #[default]
    Png,
    Tiff,
    Bmp,
    Gif,
    Jpeg,
}

impl ImageType {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "png" => Self::Png,
            "tiff" => Self::Tiff,
            "bmp" => Self::Bmp,
            "gif" => Self::Gif,
            "jpeg" => Self::Jpeg,
            _ => return None,
        })
    }

    /// The type that the name of a file asks for.
    fn from_file_name(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_lowercase();
        match extension.as_str() {
            "jpg" => Some(Self::Jpeg),
            "tif" => Some(Self::Tiff),
            other => Self::parse(other),
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Tiff => "TIFF",
            Self::Bmp => "BMP",
            Self::Gif => "GIF",
            Self::Jpeg => "JPEG",
        }
    }

    /// Arguments that make `ffmpeg` write this type.
    const fn ffmpeg_args(self) -> &'static [&'static str] {
        match self {
            Self::Png => &["-c:v", "png", "-f", "image2pipe"],
            Self::Tiff => &["-c:v", "tiff", "-f", "image2pipe"],
            Self::Bmp => &["-c:v", "bmp", "-f", "image2pipe"],
            Self::Jpeg => &["-c:v", "mjpeg", "-q:v", "2", "-f", "image2pipe"],
            Self::Gif => &[
                "-filter_complex",
                "split[a][b];[a]palettegen[p];[b][p]paletteuse",
                "-f",
                "gif",
            ],
        }
    }
}

/// Parse the arguments after `io <device> screenshot`.
pub(crate) fn parse_screenshot(args: &[String]) -> Result<IoAction, SimctlParseError> {
    let (mut image_type, mut mask) = (None, Mask::default());
    let (mut path, mut display_named, mut other_display) = (None, false, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if let Some(name) = option_value(arg, "--type", &mut args)? {
            image_type = Some(ImageType::parse(name).ok_or_else(|| {
                let types = "PNG, BMP, TIFF, JPEG";
                let reason = format!("Invalid file type: {name}. Supported types: {types}");
                SimctlParseError::Refused {
                    subcommand: "io",
                    reason,
                }
            })?);
        } else if arg.starts_with("--display")
            && is_shared_option(arg, &mut mask, &mut other_display, &mut args)?
        {
            display_named = true;
        } else if !is_shared_option(arg, &mut mask, &mut other_display, &mut args)? {
            take_path(&mut path, arg)?;
        }
    }
    let output_path = path.ok_or_else(|| missing("path"))?;
    if let Some(name) = other_display {
        let note = extension_note(image_type, &output_path);
        return Ok(IoAction::NoSuchDisplay { name, note });
    }
    Ok(IoAction::Screenshot {
        output_path,
        image_type,
        mask,
        display_named,
    })
}

/// Parse the arguments after `io <device> recordVideo`.
pub(crate) fn parse_record_video(args: &[String]) -> Result<IoAction, SimctlParseError> {
    let (mut force, mut duration_secs, mut path) = (false, None, None);
    let mut chosen = MovieCodec::default();
    let (mut mask, mut display_named, mut other_display) = (Mask::default(), false, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "-f" || arg == "--force" {
            force = true;
        } else if let Some(codec) = option_value(arg, "--codec", &mut args)? {
            chosen = match codec {
                "h264" => MovieCodec::H264,
                "hevc" => MovieCodec::Hevc,
                _ => return Err(unknown(arg, codec)),
            };
        } else if let Some(raw) = option_value(arg, "--duration", &mut args)? {
            let secs = raw.parse::<u64>().ok();
            let secs = secs.filter(|secs| (1..=3600).contains(secs));
            duration_secs = Some(secs.ok_or_else(|| unknown(arg, raw))?);
        } else if arg.starts_with("--display")
            && is_shared_option(arg, &mut mask, &mut other_display, &mut args)?
        {
            display_named = true;
        } else if !is_shared_option(arg, &mut mask, &mut other_display, &mut args)? {
            take_path(&mut path, arg)?;
        }
    }
    let output_path = path.ok_or_else(|| missing("path"))?;
    if let Some(name) = other_display {
        let note = String::new();
        return Ok(IoAction::NoSuchDisplay { name, note });
    }
    Ok(IoAction::RecordVideo {
        output_path,
        force,
        codec: chosen,
        duration_secs,
        mask,
        display_named,
    })
}

/// The value of `name` when `arg` is that option, as `--name=value` or `--name value`.
fn option_value<'a>(
    arg: &'a str,
    name: &'static str,
    rest: &mut std::slice::Iter<'a, String>,
) -> Result<Option<&'a str>, SimctlParseError> {
    let Some(tail) = arg.strip_prefix(name) else {
        return Ok(None);
    };
    if let Some(value) = tail.strip_prefix('=') {
        return Ok(Some(value));
    }
    if !tail.is_empty() {
        return Ok(None);
    }
    let value = rest.next().ok_or_else(|| missing("option value"))?;
    Ok(Some(value))
}

/// Take `--display` and `--mask`. A simulator here has one display. `other_display` keeps the name of another one.
fn is_shared_option<'a>(
    arg: &'a str,
    mask: &mut Mask,
    other_display: &mut Option<String>,
    rest: &mut std::slice::Iter<'a, String>,
) -> Result<bool, SimctlParseError> {
    if let Some(name) = option_value(arg, "--mask", rest)? {
        *mask = Mask::parse(name).ok_or_else(|| unknown(arg, name))?;
        return Ok(true);
    }
    match option_value(arg, "--display", rest)? {
        // The names that `io enumerate` prints, and Apple's older one.
        Some("internal" | "1" | "LCD" | "PurpleMain") => Ok(true),
        Some(other) => {
            *other_display = Some(other.to_owned());
            Ok(true)
        }
        None => Ok(false),
    }
}

fn take_path(path: &mut Option<PathBuf>, arg: &str) -> Result<(), SimctlParseError> {
    if path.is_some() || (arg.starts_with('-') && arg != "-") {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "io",
            flag: arg.to_owned(),
        });
    }
    *path = Some(PathBuf::from(arg));
    Ok(())
}

const fn missing(arg: &'static str) -> SimctlParseError {
    SimctlParseError::MissingArg {
        subcommand: "io",
        arg,
    }
}

fn unknown(option: &str, value: &str) -> SimctlParseError {
    let name = option.split('=').next().unwrap_or(option);
    SimctlParseError::UnknownFlag {
        subcommand: "io",
        flag: format!("{name}={value}"),
    }
}

/// The UUID of the screen of a simulator.
pub(crate) fn display_uuid(udid: &str) -> String {
    crate::store::named_uuid(&["display", udid])
}

pub(crate) fn default_display_note(display: &str) -> String {
    format!(
        "Note: No display specified. Defaulting to display: {display} (screenID: 1, name: LCD)\n"
    )
}

/// Apple's tool names every extension, also one that is no image type. Such a file becomes a PNG.
fn extension_note(chosen: Option<ImageType>, path: &Path) -> String {
    let known = ImageType::from_file_name(path).map(|kind| kind.name().to_owned());
    let other = || Some(path.extension()?.to_str()?.to_uppercase());
    match known.or_else(other).filter(|_| chosen.is_none()) {
        Some(name) => format!("Detected file type from extension: {name}\n"),
        None => String::new(),
    }
}

/// Save the screen to `path`. Apple's help promises standard output for `-`, but a Mac writes a file with that
/// name. `/dev/stdout` reaches standard output. The options are the type of the
/// image, if the caller chose one, what happens with the corners, and the UUID of the display to tell about.
#[must_use]
pub fn screenshot(
    socket: &Path,
    path: &Path,
    (chosen, cut, display): (Option<ImageType>, impl Into<Cut>, Option<&str>),
) -> SimctlOutcome {
    let from_name = ImageType::from_file_name(path);
    let image_type = chosen.or(from_name).unwrap_or_default();
    let mut notes = extension_note(chosen, path);
    if let Some(display) = display {
        notes.push_str(&default_display_note(display));
    }
    let image = match screenshot_image(socket, image_type, cut.into()) {
        Ok(image) => image,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    match write_whole(path, &image) {
        Ok(()) => {
            let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
            push_fmt(
                &mut notes,
                format_args!("Wrote screenshot to: {}\n", path.display()),
            );
            SimctlOutcome::ok_text(String::new()).with_warnings(&notes)
        }
        // As on a Mac, no folder is created.
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let file = path.file_name().unwrap_or_default().display();
            no_such_folder(&file.to_string()).with_warnings(&notes)
        }
        Err(err) => SimctlOutcome::err(1, format!("write `{}` failed: {err}", path.display())),
    }
}

fn screenshot_image(socket: &Path, image_type: ImageType, mut cut: Cut) -> Result<Vec<u8>, String> {
    let (code, png) = unix_http_get(socket, "/screenshot.png")?;
    if code != 200 {
        let text = String::from_utf8_lossy(&png);
        return Err(format!("screenshot HTTP {code}: {text}"));
    }
    if !png.starts_with(&PNG_MAGIC) {
        return Err("invalid PNG header returned from /screenshot.png".to_owned());
    }
    // JPEG has no transparency.
    if image_type == ImageType::Jpeg && cut.mask == Mask::Alpha {
        cut.mask = Mask::Black;
    }
    let png = screen_mask::apply(png, cut)?;
    if image_type == ImageType::Png {
        return Ok(png);
    }
    convert(png, image_type)
}

fn convert(png: Vec<u8>, image_type: ImageType) -> Result<Vec<u8>, String> {
    let mut child = ffmpeg()
        .args(["-f", "png_pipe", "-i", "pipe:0"])
        .args(image_type.ffmpeg_args())
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| format!("ffmpeg, which converts the image, did not start: {err}"))?;
    let stdin = child.stdin.take();
    // ffmpeg can write before it has read everything, so both ends move at the same time.
    let writer = thread::spawn(move || stdin.map(|mut pipe| pipe.write_all(&png)));
    let output = child
        .wait_with_output()
        .map_err(|err| format!("read the image from ffmpeg: {err}"))?;
    drop(writer.join());
    if !output.status.success() || output.stdout.is_empty() {
        let text = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffmpeg could not convert the image: {}",
            text.trim()
        ));
    }
    Ok(output.stdout)
}

fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // It can be a file too, after `>` or `>>`, and then the bytes go where the shell wants them.
    if is_standard_output(path) {
        let mut out = io::stdout().lock();
        return out.write_all(bytes).and_then(|()| out.flush());
    }
    // A link stays, and the file that it names gets the bytes.
    let target = fs::canonicalize(path);
    let path = target.as_deref().unwrap_or(path);
    // A pipe or a terminal takes the bytes. A file is replaced in one step.
    if fs::metadata(path).is_ok_and(|there| !there.is_file()) {
        return fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .write_all(bytes);
    }
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".tmp.{}", process::id()));
    let partial = PathBuf::from(name);
    fs::write(&partial, bytes)?;
    fs::rename(&partial, path).inspect_err(|_| drop(fs::remove_file(&partial)))
}

fn is_standard_output(path: &Path) -> bool {
    ["/dev/stdout", "/dev/fd/1", "/proc/self/fd/1"]
        .iter()
        .any(|name| path == Path::new(name))
}

fn create_parent(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), fs::create_dir_all)
}

/// `ffmpeg` in its own process group: Ctrl-C in a terminal goes to the whole group, and ffmpeg must live on
/// to finish the file.
fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);
    command
}

/// When a recording ends, who hears that it began, and what it does with the corners of the screen.
struct Control<'a> {
    cut: Cut,
    /// `None` keeps the simulator's own H.264.
    hevc: Option<Encoder>,
    duration: Option<Duration>,
    stop: &'a dyn Fn() -> bool,
    started: &'a dyn Fn(),
}

/// Record the screen to `path`. With `interactive`, Ctrl-C or a termination signal ends the recording.
pub(crate) fn record_video(
    socket: &Path,
    path: &Path,
    force: bool,
    (codec, duration, cut): (MovieCodec, Option<Duration>, impl Into<Cut>),
    interactive: bool,
) -> SimctlOutcome {
    if !interactive && duration.is_none() {
        return SimctlOutcome::err(1, "recordVideo needs --duration here: nothing can end it");
    }
    let signalled = Arc::new(AtomicBool::new(false));
    if interactive && let Err(err) = watch_signals(&signalled) {
        return SimctlOutcome::err(1, format!("cannot watch for Ctrl-C: {err}"));
    }
    let say = |text: &str| {
        if interactive {
            drop(io::stderr().write_all(text.as_bytes()));
        }
    };
    if path.exists() && !force {
        return NsError::posix(17).outcome(&[
            "Error: cannot save recorded video output into a file that already exists (use -f to override).",
            "File exists",
        ]);
    }
    let hevc = match codec {
        MovieCodec::Hevc => hevc_encoder(),
        MovieCodec::H264 => None,
    };
    if codec == MovieCodec::Hevc && hevc.is_none() {
        say("Note: no graphics card here encodes HEVC, so the movie is H.264.\n");
    }
    let control = Control {
        cut: cut.into(),
        hevc,
        duration,
        stop: &|| signalled.load(Ordering::Relaxed),
        started: &|| say("Recording started\n"),
    };
    match record(socket, path, &control) {
        Ok(()) => {
            let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
            SimctlOutcome::ok_text(format!(
                "Recording completed. Writing to disk.\n\nWrote video to: {}\n",
                path.display()
            ))
        }
        Err(err) => SimctlOutcome::err(1, err),
    }
}

/// Raise `flag` on the first signal. A second one ends the program as usual.
pub(crate) fn watch_signals(flag: &Arc<AtomicBool>) -> io::Result<()> {
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register_conditional_default(signal, Arc::clone(flag))?;
        signal_hook::flag::register(signal, Arc::clone(flag))?;
    }
    Ok(())
}

fn record(socket: &Path, path: &Path, control: &Control<'_>) -> Result<(), String> {
    let mut packets = Packets::connect(socket)?;
    let first = packets.first(control)?;
    // Programs that start a recording wait for the file, and ffmpeg creates it only after some frames.
    create_parent(path)
        .and_then(|()| File::create(path))
        .map_err(|err| format!("create `{}`: {err}", path.display()))?;
    (control.started)();
    let corners = Corners::new(path, control.cut, packets.size)?;
    let mut movie = Movie::start(path, corners.as_ref(), control.hevc.as_ref())?;
    let streamed = movie.begin(&first).and_then(|()| {
        let begin = Instant::now();
        follow(&mut packets, &mut movie, begin, socket, control)
    });
    let finished = movie.finish();
    streamed.and(finished).inspect_err(|_| {
        drop(fs::remove_file(path));
    })
}

/// Add frames until the recording ends, then one more with the final screen: a still screen sends nothing,
/// and the movie would otherwise end with the last change.
fn follow(
    packets: &mut Packets,
    movie: &mut Movie,
    begin: Instant,
    socket: &Path,
    control: &Control<'_>,
) -> Result<(), String> {
    let mut ending: Option<Instant> = None;
    loop {
        let over = control.duration.is_some_and(|len| begin.elapsed() >= len);
        if ending.is_none() && (over || (control.stop)()) {
            ending = Some(Instant::now() + LAST_FRAME_WAIT);
            if unix_http_post(socket, "/control/keyframe", b"").is_err() {
                return Ok(()); // The simulator is gone, with everything until now recorded.
            }
        }
        if ending.is_some_and(|limit| Instant::now() >= limit) {
            return Ok(());
        }
        match packets.next()? {
            Next::Nothing => {}
            Next::End => return Ok(()),
            Next::Frame(frame) => {
                let whole = nal_units(&frame)?
                    .iter()
                    .any(|unit| nal_type(unit) == NAL_IDR);
                movie.frame(&frame, whole, begin.elapsed())?;
                if ending.is_some() && whole {
                    return Ok(());
                }
            }
        }
    }
}

enum Next {
    /// One picture, as H.264 units that each follow their length.
    Frame(Vec<u8>),
    Nothing,
    End,
}

/// The simulator's stream of H.264 pictures.
struct Packets {
    stream: BufReader<UnixStream>,
    /// Width and height of the last picture.
    size: (u32, u32),
}

impl Packets {
    fn connect(socket: &Path) -> Result<Self, String> {
        let open = || -> io::Result<UnixStream> {
            let mut stream = UnixStream::connect(socket)?;
            stream.set_read_timeout(Some(READ_TICK))?;
            stream.set_write_timeout(Some(HEAD_WAIT))?;
            stream.write_all(
                b"GET /stream.xsf0?codec=h264 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )?;
            Ok(stream)
        };
        let stream = open().map_err(|err| format!("connect `{}`: {err}", socket.display()))?;
        let mut packets = Self {
            stream: BufReader::new(stream),
            size: (0, 0),
        };
        packets.read_head()?;
        Ok(packets)
    }

    fn read_head(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + HEAD_WAIT;
        let mut head = Vec::with_capacity(256);
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0_u8; 1];
            if head.len() >= 8192 || self.fill(&mut byte, deadline)? != byte.len() {
                return Err("the video stream did not answer".to_owned());
            }
            head.extend_from_slice(&byte);
        }
        let text = String::from_utf8_lossy(&head);
        let status = text.split_whitespace().nth(1).unwrap_or_default();
        if status != "200" {
            return Err(format!("the video stream answered HTTP {status}"));
        }
        Ok(())
    }

    fn first(&mut self, control: &Control<'_>) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + FIRST_FRAME_WAIT;
        while Instant::now() < deadline && !(control.stop)() {
            match self.next()? {
                Next::Frame(frame) => return Ok(frame),
                Next::Nothing => {}
                Next::End => break,
            }
        }
        Err("the simulator sent no picture".to_owned())
    }

    fn next(&mut self) -> Result<Next, String> {
        let mut header = [0_u8; PACKET_HEADER_LEN];
        let (begin, rest) = header.split_at_mut(1);
        match self.stream.read(begin) {
            Ok(0) => return Ok(Next::End),
            Ok(_) => {}
            Err(err) if is_wait(&err) => return Ok(Next::Nothing),
            Err(err) => return Err(format!("read the video stream: {err}")),
        }
        let deadline = Instant::now() + PACKET_WAIT;
        if self.fill(rest, deadline)? != rest.len() {
            return Ok(Next::End);
        }
        let (size, len) = packet_shape(&header)?;
        self.size = size;
        let mut frame = vec![0_u8; len];
        if self.fill(&mut frame, deadline)? != frame.len() {
            return Ok(Next::End);
        }
        Ok(Next::Frame(frame))
    }

    /// Fill `buf`, and return how much of it was there before the stream ended.
    fn fill(&mut self, buf: &mut [u8], deadline: Instant) -> Result<usize, String> {
        let mut filled = 0;
        while let Some(rest) = buf.get_mut(filled..).filter(|rest| !rest.is_empty()) {
            match self.stream.read(rest) {
                Ok(0) => break,
                Ok(count) => filled += count,
                Err(err) if is_wait(&err) && Instant::now() < deadline => {}
                Err(err) => return Err(format!("read the video stream: {err}")),
            }
        }
        Ok(filled)
    }
}

fn is_wait(err: &io::Error) -> bool {
    use ErrorKind::{Interrupted, TimedOut, WouldBlock};
    matches!(err.kind(), WouldBlock | TimedOut | Interrupted)
}

/// Width and height of the picture in a packet, and its length in bytes.
fn packet_shape(header: &[u8; PACKET_HEADER_LEN]) -> Result<((u32, u32), usize), String> {
    let field = |at: usize| {
        let bytes = header.get(at..).and_then(|tail| tail.first_chunk());
        bytes.map_or(0, |bytes| u32::from_be_bytes(*bytes))
    };
    if !header.starts_with(&PACKET_MAGIC) || header.get(4) != Some(&PACKET_CODEC_H264) {
        return Err("the video stream sent something other than H.264".to_owned());
    }
    let len = usize::try_from(field(21)).unwrap_or(usize::MAX);
    let size = (field(5), field(9));
    if size.0 == 0 || size.1 == 0 || !(1..=MAX_PACKET_BYTES).contains(&len) {
        return Err("the video stream sent a picture without a valid size".to_owned());
    }
    Ok((size, len))
}

/// Split a picture into its H.264 units. A big-endian 32-bit length precedes each.
fn nal_units(frame: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut units = Vec::new();
    let mut rest = frame;
    while !rest.is_empty() {
        let unit = rest.split_first_chunk().and_then(|(len, tail)| {
            let len = usize::try_from(u32::from_be_bytes(*len)).ok()?;
            (len > 0).then(|| tail.split_at_checked(len))?
        });
        let Some((unit, tail)) = unit else {
            return Err("the video stream sent an incomplete picture".to_owned());
        };
        units.push(unit);
        rest = tail;
    }
    Ok(units)
}

fn nal_type(unit: &[u8]) -> u8 {
    unit.first().map_or(0, |first| first & 0x1f)
}

/// A movie that `ffmpeg` writes, from pictures with their times.
///
/// The pictures go to `ffmpeg` as FLV, the simplest container that has a time for each: the simulator sends a
/// picture only when its screen changes.
struct Movie {
    ffmpeg: Child,
    pipe: ChildStdin,
    last_ms: u32,
}

/// A part of the graphics card that encodes HEVC while the simulator runs, as on a Mac. The processor is too slow
/// for that: it takes several times as long as the recording.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Encoder {
    /// Options of `ffmpeg` that come before its input.
    device: Vec<OsString>,
    filter: &'static str,
    options: &'static [&'static str],
}

fn hevc_encoder() -> Option<Encoder> {
    let nvidia = Encoder {
        device: Vec::new(),
        filter: "format=yuv420p",
        options: &["-c:v", "hevc_nvenc", "-preset", "p4", "-cq", "22"],
    };
    let mut cards: Vec<_> = fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b"renderD"))
        .map(|entry| entry.path())
        .collect();
    cards.sort();
    let others = cards.into_iter().map(|card| Encoder {
        device: vec!["-vaapi_device".into(), card.into()],
        filter: "format=nv12,hwupload",
        options: &["-c:v", "hevc_vaapi", "-qp", "22"],
    });
    std::iter::once(nvidia).chain(others).find(Encoder::works)
}

impl Encoder {
    /// Whether a short test movie can be encoded.
    fn works(&self) -> bool {
        ffmpeg()
            .args(&self.device)
            .args(["-f", "lavfi", "-i", "color=s=256x256:d=0.1"])
            .args(["-vf", self.filter])
            .args(self.options)
            .args(["-f", "null", "-"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// A picture file with the corners of the screen, which `ffmpeg` lays over a movie. It is there only as long as this.
struct Corners(PathBuf);

impl Corners {
    fn new(movie: &Path, cut: impl Into<Cut>, size: (u32, u32)) -> Result<Option<Self>, String> {
        let cut = cut.into();
        // A movie has no transparency, so `alpha` is black there, as Apple's help says.
        if cut.mask == Mask::Ignored {
            return Ok(None);
        }
        let Some(image) = screen_mask::overlay(size, cut)? else {
            return Ok(None);
        };
        let mut name = movie.as_os_str().to_owned();
        name.push(format!(".corners.{}.png", process::id()));
        let corners = Self(PathBuf::from(name));
        fs::write(&corners.0, image).map_err(|err| format!("write the corners: {err}"))?;
        Ok(Some(corners))
    }
}

impl Drop for Corners {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.0));
    }
}

impl Movie {
    fn start(
        path: &Path,
        corners: Option<&Corners>,
        hevc: Option<&Encoder>,
    ) -> Result<Self, String> {
        let mut command = ffmpeg();
        command.args(hevc.map_or(&[][..], |encoder| &encoder.device));
        command.args(["-f", "flv", "-i", "pipe:0"]);
        let format = hevc.map_or("format=yuv420p", |encoder| encoder.filter);
        if let Some(corners) = corners {
            command.arg("-i").arg(&corners.0).arg("-filter_complex");
            command.arg(format!("[0:v][1:v]overlay=format=auto,{format}"));
        } else if hevc.is_some() {
            command.args(["-vf", format]);
        }
        if let Some(encoder) = hevc {
            command.args(encoder.options).args(["-tag:v", "hvc1"]);
        } else {
            let keep = if corners.is_some() { "h264" } else { "copy" };
            command.args(["-c:v", keep]);
        }
        if hevc.is_some() || corners.is_some() {
            command.args(["-fps_mode", "passthrough"]);
        }
        let mut ffmpeg = command
            // Apple's tool writes a QuickTime movie under every name, also `.mp4`.
            .args(["-movflags", "+faststart", "-f", "mov"])
            .arg(path)
            .spawn()
            .map_err(|err| format!("ffmpeg, which writes the movie, did not start: {err}"))?;
        let pipe = ffmpeg.stdin.take().ok_or("ffmpeg has no input")?;
        Ok(Self {
            ffmpeg,
            pipe,
            last_ms: 0,
        })
    }

    fn begin(&mut self, first: &[u8]) -> Result<(), String> {
        let units = nal_units(first)?;
        let find = |kind| units.iter().copied().find(|unit| nal_type(unit) == kind);
        let (Some(sps), Some(pps)) = (find(NAL_SPS), find(NAL_PPS)) else {
            return Err("the first picture does not describe the video".to_owned());
        };
        let config = decoder_config(sps, pps).ok_or("the video has an unusable description")?;
        self.send(b"FLV\x01\x01\0\0\0\x09\0\0\0\0")?;
        self.tag(0x17, 0, &config, 0)?;
        self.tag(0x17, 1, first, 0)
    }

    fn frame(&mut self, frame: &[u8], whole: bool, at: Duration) -> Result<(), String> {
        let now = u32::try_from(at.as_millis()).unwrap_or(u32::MAX);
        self.last_ms = now.max(self.last_ms.saturating_add(1));
        self.tag(if whole { 0x17 } else { 0x27 }, 1, frame, self.last_ms)
    }

    /// Write one FLV video tag, followed by its length.
    fn tag(&mut self, kind: u8, packet: u8, body: &[u8], ms: u32) -> Result<(), String> {
        let len = u32::try_from(body.len())
            .unwrap_or(u32::MAX)
            .saturating_add(5);
        let [_, len_bytes @ ..] = len.to_be_bytes();
        let [ms_high, ms_bytes @ ..] = ms.to_be_bytes();
        let mut head = vec![9];
        head.extend(len_bytes);
        head.extend(ms_bytes);
        head.extend([ms_high, 0, 0, 0, kind, packet, 0, 0, 0]);
        self.send(&head)?;
        self.send(body)?;
        self.send(&len.saturating_add(11).to_be_bytes())
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        let sent = self.pipe.write_all(bytes);
        sent.map_err(|err| format!("ffmpeg stopped while it wrote the movie: {err}"))
    }

    fn finish(self) -> Result<(), String> {
        drop(self.pipe);
        let output = self
            .ffmpeg
            .wait_with_output()
            .map_err(|err| format!("wait for ffmpeg: {err}"))?;
        if output.status.success() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&output.stderr);
        Err(format!("ffmpeg could not write the movie: {}", text.trim()))
    }
}

/// The `AVCDecoderConfigurationRecord` of ISO/IEC 14496-15, for units with 4-byte lengths.
fn decoder_config(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let [_, profile, compat, level, ..] = *sps else {
        return None;
    };
    let mut out = vec![1, profile, compat, level, 0xff, 0xe1];
    out.extend(u16::try_from(sps.len()).ok()?.to_be_bytes());
    out.extend(sps);
    out.push(1);
    out.extend(u16::try_from(pps.len()).ok()?.to_be_bytes());
    out.extend(pps);
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use xsim_serve::encode::H264StreamEncoder;
    use xsim_serve::frame_store::{FrameTransport, RawFrame};
    use xsim_serve::ingest::XSIM_FRAME_BGRA;
    use xsim_serve::{FrameHeader, VideoCodec};

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn a_picture_goes_through_a_link_to_the_file_that_it_names() {
        let folder = PathBuf::from(format!("/tmp/xsim-link-{}", process::id()));
        fs::create_dir_all(&folder).unwrap();
        let (file, link) = (folder.join("real.png"), folder.join("link.png"));
        fs::write(&file, b"old").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        write_whole(&link, b"new").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn standard_output_is_known_by_its_names() {
        assert!(is_standard_output(Path::new("/dev/stdout")));
        assert!(is_standard_output(Path::new("/dev/fd/1")));
        // A Mac writes a file with this name.
        assert!(!is_standard_output(Path::new("-")));
        assert!(!is_standard_output(Path::new("/dev/stderr")));
    }

    #[test]
    fn screenshot_takes_apples_options() {
        for (list, image_type, mask) in [
            (&["a.png"][..], None, Mask::Ignored),
            (
                &["--type", "jpeg", "a.png"],
                Some(ImageType::Jpeg),
                Mask::Ignored,
            ),
            (
                &["--type=tiff", "--display=internal", "a.png"],
                Some(ImageType::Tiff),
                Mask::Ignored,
            ),
            (
                &["a.png", "--mask", "ignored", "--type=gif"],
                Some(ImageType::Gif),
                Mask::Ignored,
            ),
            (&["--mask=alpha", "a.png"], None, Mask::Alpha),
            (&["--mask", "black", "a.png"], None, Mask::Black),
        ] {
            let expected = IoAction::Screenshot {
                output_path: "a.png".into(),
                image_type,
                mask,
                display_named: list.contains(&"--display=internal"),
            };
            assert_eq!(parse_screenshot(&args(list)), Ok(expected), "{list:?}");
        }
        for bad in [
            &[][..],
            &["--type"],
            &["--type=webp", "a.png"],
            &["--mask=round", "a.png"],
            &["--mask"],
            &["--typed=png", "a.png"],
            &["-x"],
            &["a.png", "b.png"],
        ] {
            assert!(parse_screenshot(&args(bad)).is_err(), "{bad:?}");
        }
        for (list, note) in [
            (
                &["--display=external", "a.png"][..],
                "Detected file type from extension: PNG\n",
            ),
            (
                &["--display", "external", "a.txt"],
                "Detected file type from extension: TXT\n",
            ),
            (&["--display=external", "a"], ""),
            (&["--display=external", "--type=png", "a.png"], ""),
        ] {
            let expected = IoAction::NoSuchDisplay {
                name: "external".to_owned(),
                note: note.to_owned(),
            };
            assert_eq!(parse_screenshot(&args(list)), Ok(expected), "{list:?}");
        }
    }

    #[test]
    fn the_name_of_a_file_chooses_the_image_type() {
        for (name, expected) in [
            ("a.png", Some(ImageType::Png)),
            ("a.JPG", Some(ImageType::Jpeg)),
            ("/b.tiff/c.tif", Some(ImageType::Tiff)),
            ("/b.tiff/c", None),
            ("-", None),
            ("a.txt", None),
        ] {
            assert_eq!(ImageType::from_file_name(name.as_ref()), expected, "{name}");
        }
    }

    #[test]
    fn record_video_takes_apples_options() {
        let expected = IoAction::RecordVideo {
            output_path: "a.mov".into(),
            force: true,
            codec: MovieCodec::Hevc,
            duration_secs: Some(3),
            mask: Mask::Black,
            display_named: false,
        };
        for list in [
            &["-f", "--duration=3", "--mask=black", "a.mov"][..],
            &[
                "--force",
                "--codec",
                "hevc",
                "--mask",
                "black",
                "--duration",
                "3",
                "a.mov",
            ],
        ] {
            assert_eq!(parse_record_video(&args(list)), Ok(expected.clone()));
        }
        for (list, expected) in [
            (&["--codec=h264", "a.mov"][..], MovieCodec::H264),
            (&["--codec", "h264", "a.mov"], MovieCodec::H264),
            (&["a.mov"], MovieCodec::Hevc),
        ] {
            let parsed = parse_record_video(&args(list));
            assert!(
                matches!(parsed, Ok(IoAction::RecordVideo { codec, .. }) if codec == expected),
                "{list:?}"
            );
        }
        for bad in [
            &[][..],
            &["--codec=vp9", "a.mov"],
            &["--duration=0", "a.mov"],
            &["--duration=3601", "a.mov"],
            &["--mask=round", "a.mov"],
        ] {
            assert!(parse_record_video(&args(bad)).is_err(), "{bad:?}");
        }
        for (display, known) in [("internal", true), ("LCD", true), ("TVOut", false)] {
            let named = parse_record_video(&args(&["--display", display, "a.mov"]));
            assert_eq!(
                matches!(
                    named,
                    Ok(IoAction::RecordVideo {
                        display_named: true,
                        ..
                    })
                ),
                known,
                "{display}"
            );
        }
    }

    #[test]
    fn a_picture_splits_into_its_units() {
        let frame = [0, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 1, 0x65];
        assert_eq!(nal_units(&frame), Ok(vec![&[0x67, 0x42][..], &[0x65]]));
        for bad in [&[0, 0, 0][..], &[0, 0, 0, 0], &[0, 0, 0, 5, 0x65, 0x88]] {
            assert!(nal_units(bad).is_err(), "{bad:?}");
        }
    }

    fn picture(encoder: &mut H264StreamEncoder, seq: u64) -> Vec<u8> {
        sized_picture(encoder, seq, (64, 64))
    }

    fn sized_picture(
        encoder: &mut H264StreamEncoder,
        seq: u64,
        (width, height): (u32, u32),
    ) -> Vec<u8> {
        let bytes = usize::try_from(width * height * 4).unwrap();
        let frame = RawFrame {
            seq,
            width,
            height,
            bytes_per_row: width * 4,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(vec![0x80_u8; bytes]),
        };
        let units = encoder.encode_frame_with_idr(&frame, true).unwrap();
        let header = FrameHeader {
            codec: VideoCodec::AvccH264,
            width,
            height,
            seq,
            payload_len: u32::try_from(units.len()).unwrap(),
        };
        [&header.encode().unwrap()[..], &units].concat()
    }

    fn accept(listener: &UnixListener) -> UnixStream {
        let (mut conn, _) = listener.accept().unwrap();
        assert!(conn.read(&mut [0_u8; 512]).unwrap() > 0);
        conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        conn
    }

    /// The length of a movie in seconds, from its `mvhd` box.
    fn movie_secs(path: &Path) -> f64 {
        let movie = fs::read(path).unwrap();
        let at = movie.windows(4).position(|tag| tag == b"mvhd").unwrap();
        let field = |skip: usize| {
            let bytes = movie.get(at + skip..at + skip + 4).unwrap();
            f64::from(u32::from_be_bytes(bytes.try_into().unwrap()))
        };
        field(20) / field(16)
    }

    #[test]
    fn a_movie_of_a_still_screen_is_as_long_as_the_recording() {
        let root = PathBuf::from(format!("/tmp/xsim-capture-{}", process::id()));
        fs::create_dir_all(&root).unwrap();
        let socket = root.join("serve.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        // The screen changes once, at the start. The second connection asks for the final picture.
        let server = thread::spawn(move || {
            let mut encoder = H264StreamEncoder::new(PathBuf::from("ffmpeg"));
            for _ in 0..2 {
                let mut video = accept(&listener);
                video.write_all(&picture(&mut encoder, 1)).unwrap();
                drop(accept(&listener));
                video.write_all(&picture(&mut encoder, 2)).unwrap();
            }
        });
        let path = root.join("new/clip.mov");
        let begin = Instant::now();
        let control = Control {
            cut: Mask::Ignored.into(),
            hevc: None,
            duration: None,
            stop: &|| begin.elapsed() > Duration::from_secs(1),
            started: &|| assert!(path.exists(), "programs wait for the file"),
        };
        assert_eq!(record(&socket, &path, &control), Ok(()));
        let secs = movie_secs(&path);
        assert!((0.7..2.5).contains(&secs), "{secs}");

        let second = Some(Duration::from_secs(1));
        let again = record_video(
            &socket,
            &path,
            false,
            (MovieCodec::H264, second, Mask::Ignored),
            false,
        );
        assert_eq!(again.exit_code, 17);
        assert!(again.stderr.contains("use -f"), "{}", again.stderr);
        let outcome = record_video(
            &socket,
            &path,
            true,
            (MovieCodec::H264, second, Mask::Ignored),
            false,
        );
        assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
        assert_eq!(
            outcome.stdout,
            format!(
                "Recording completed. Writing to disk.\n\nWrote video to: {}\n",
                path.display()
            )
        );
        assert!((0.7..2.5).contains(&movie_secs(&path)));
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_movie_can_have_the_corners_of_the_screen() {
        let size = (828, 1792);
        let root = PathBuf::from(format!("/tmp/xsim-corners-{}", process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("clip.mp4");
        let corners = Corners::new(&path, Mask::Black, size).unwrap().unwrap();
        let mut encoder = H264StreamEncoder::new(PathBuf::from("ffmpeg"));
        let mut movie = Movie::start(&path, Some(&corners), None).unwrap();
        let mut next = |seq| sized_picture(&mut encoder, seq, size).split_off(PACKET_HEADER_LEN);
        movie.begin(&next(1)).unwrap();
        movie
            .frame(&next(2), true, Duration::from_millis(1500))
            .unwrap();
        movie.finish().unwrap();
        drop(corners);
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            1,
            "only the movie stays"
        );
        assert!((1.4..2.5).contains(&movie_secs(&path)), "the times stay");
        let kind = fs::read(&path).unwrap().get(4..12).unwrap().to_vec();
        assert_eq!(kind, b"ftypqt  ", "a QuickTime movie, as on a Mac");

        let mut first = ffmpeg();
        first.arg("-i").arg(&path).args(["-frames:v", "1"]);
        first.args(ImageType::Png.ffmpeg_args()).arg("pipe:1");
        let png = first.stdout(Stdio::piped()).output().unwrap().stdout;
        let image = crate::a11y_ocr::decode_png_rgba(&png).unwrap();
        assert_eq!((image.width, image.height), size);
        let red = |x: usize, y: usize| image.pixels.get((y * 828 + x) * 4).copied().unwrap();
        for (x, y) in [(2, 2), (825, 2), (2, 1789), (825, 1789)] {
            assert!(red(x, y) < 8, "{x} {y}: {}", red(x, y));
        }
        assert!(red(414, 896).abs_diff(0x80) < 8, "{}", red(414, 896));
        assert_eq!(
            Corners::new(&path, Mask::Black, (750, 1334)).map(|c| c.is_none()),
            Ok(true)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hevc_movie_has_the_name_that_quicktime_plays() {
        let root = PathBuf::from(format!("/tmp/xsim-hevc-{}", process::id()));
        fs::create_dir_all(&root).unwrap();
        // The processor encodes here, as a graphics card is not always there.
        let software = Encoder {
            device: Vec::new(),
            filter: "format=yuv420p",
            options: &["-c:v", "libx265", "-preset", "ultrafast"],
        };
        let size = (828, 1792);
        let mut encoder = H264StreamEncoder::new(PathBuf::from("ffmpeg"));
        let mut next = |seq| sized_picture(&mut encoder, seq, size).split_off(PACKET_HEADER_LEN);
        for mask in [Mask::Ignored, Mask::Black] {
            let path = root.join("clip.mov");
            let corners = Corners::new(&path, mask, size).unwrap();
            let mut movie = Movie::start(&path, corners.as_ref(), Some(&software)).unwrap();
            movie.begin(&next(1)).unwrap();
            movie
                .frame(&next(2), true, Duration::from_millis(1500))
                .unwrap();
            movie.finish().unwrap();
            let bytes = fs::read(&path).unwrap();
            assert!(bytes.windows(4).any(|tag| tag == b"hvc1"), "{mask:?}");
            assert!((1.4..2.5).contains(&movie_secs(&path)), "{mask:?}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_recording_that_nothing_can_end_is_refused() {
        let outcome = record_video(
            Path::new("/none"),
            Path::new("a.mov"),
            false,
            (MovieCodec::Hevc, None, Mask::Ignored),
            false,
        );
        assert_eq!(outcome.exit_code, 1);
        assert!(outcome.stderr.contains("--duration"), "{}", outcome.stderr);
    }

    #[test]
    fn a_screenshot_is_converted() {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 2, 2);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0x40; 16]).unwrap();
        writer.finish().unwrap();
        for (image_type, magic) in [
            (ImageType::Jpeg, &b"\xff\xd8"[..]),
            (ImageType::Tiff, b"II*"),
            (ImageType::Bmp, b"BM"),
            (ImageType::Gif, b"GIF8"),
        ] {
            let image = convert(png.clone(), image_type).unwrap();
            assert!(image.starts_with(magic), "{image_type:?}");
        }
        assert!(convert(b"no image".to_vec(), ImageType::Bmp).is_err());
    }
}
