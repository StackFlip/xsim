//! Standard input for `simctl spawn`.
//!
//! On a Mac the program gets the caller's standard input itself, so what it does not read stays
//! there: `while read line; do xcrun simctl spawn …; done < list` works. A guest must not get a file
//! or terminal of the host, so it reads a named pipe instead. This module fills that pipe, counts what
//! the program really took, and leaves the rest to the caller. A terminal or socket cannot give
//! anything back, so there the rest is lost, as with `ssh`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, mkfifoat, open};
use rustix::io::{Errno, ioctl_fionread};
use rustix::pipe::{SpliceFlags, tee};

/// An empty pipe takes this much at once.
const CHUNK: usize = 64 * 1024;
const FIRST_WAIT: Duration = Duration::from_millis(1);
const LONGEST_WAIT: Duration = Duration::from_millis(50);

pub(crate) fn create_pipe(path: &Path) -> io::Result<()> {
    mkfifoat(CWD, path, Mode::from_raw_mode(0o644)).map_err(io::Error::from)
}

/// Copies `input` to a program that reads the pipe, until [`Feed::finish`].
pub(crate) struct Feed {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<io::Result<()>>,
}

impl Feed {
    pub(crate) fn start(input: OwnedFd, pipe: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&stop);
        let thread = thread::spawn(move || copy(&mut File::from(input), &pipe, &seen));
        Self { stop, thread }
    }

    /// Call this after the program ended. What it did not read is there for the caller again.
    pub(crate) fn finish(self) {
        self.stop.store(true, Ordering::Release);
        drop(self.thread.join());
    }
}

fn copy(input: &mut File, pipe: &Path, stop: &AtomicBool) -> io::Result<()> {
    let Some(mut pipe) = open_for_reader(pipe, stop)? else {
        return Ok(());
    };
    let kind = FileType::from_raw_mode(fstat(&*input)?.st_mode);
    let mut buffer = vec![0; CHUNK];
    while !stop.load(Ordering::Acquire) {
        let given = match kind {
            // Copies without taking anything out of `input`.
            FileType::Fifo => match tee(&*input, &pipe, CHUNK, SpliceFlags::NONBLOCK) {
                Ok(given) => given,
                Err(Errno::AGAIN | Errno::INTR) => {
                    wait_for_input(input)?;
                    continue;
                }
                Err(err) => return Err(err.into()),
            },
            FileType::RegularFile => give(input, &mut pipe, &mut buffer)?,
            _ if !in_foreground(input) => {
                thread::sleep(LONGEST_WAIT);
                continue;
            }
            _ if !wait_for_input(input)? => continue,
            _ => give(input, &mut pipe, &mut buffer)?,
        };
        if given == 0 {
            break; // the end of the input: closing the pipe tells the program
        }
        settle(input, &pipe, kind, given, stop)?;
    }
    Ok(())
}

/// Opens the pipe when the program has opened it. An image without support for this never does.
fn open_for_reader(pipe: &Path, stop: &AtomicBool) -> io::Result<Option<File>> {
    let flags = OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    while !stop.load(Ordering::Acquire) {
        match open(pipe, flags, Mode::empty()) {
            Ok(file) => return Ok(Some(File::from(file))),
            Err(Errno::NXIO | Errno::INTR) => thread::sleep(FIRST_WAIT * 5),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

fn give(input: &mut File, pipe: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    let read = input.read(buffer)?;
    let mut rest = buffer.get(..read).unwrap_or_default();
    while !rest.is_empty() {
        match pipe.write(rest) {
            Ok(written) => rest = rest.get(written..).unwrap_or_default(),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                give_back(input, rest.len());
                let given = read.saturating_sub(rest.len());
                // The pipe is full or the program closed it. Go on with what it has.
                return if given > 0 { Ok(given) } else { Err(err) };
            }
        }
    }
    Ok(read)
}

/// Waits until the program has read the `left` bytes in the pipe, or has ended.
fn settle(
    input: &mut File,
    pipe: &File,
    kind: FileType,
    mut left: usize,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut wait = FIRST_WAIT;
    while left > 0 {
        // Look at this first: after the end of the program, the count no longer changes.
        let ended = stop.load(Ordering::Acquire);
        let unread = usize::try_from(ioctl_fionread(pipe)?).unwrap_or(usize::MAX);
        if let Some(taken) = left.checked_sub(unread).filter(|taken| *taken > 0) {
            if kind == FileType::Fifo {
                let size = u64::try_from(taken).unwrap_or(u64::MAX);
                io::copy(&mut (&*input).take(size), &mut io::sink())?;
            }
            left = unread;
            wait = FIRST_WAIT;
        } else if ended {
            if kind == FileType::RegularFile {
                give_back(input, left);
            }
            break;
        } else {
            thread::sleep(wait);
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }
    Ok(())
}

/// Moves the position in a regular file, which the caller shares, back. Other inputs refuse this.
fn give_back(input: &mut File, bytes: usize) {
    if let Ok(bytes) = i64::try_from(bytes) {
        drop(input.seek(SeekFrom::Current(-bytes)));
    }
}

/// Reading a terminal from the background would stop `simctl`.
fn in_foreground(input: &File) -> bool {
    rustix::termios::tcgetpgrp(input).map_or(true, |group| group == rustix::process::getpgrp())
}

fn wait_for_input(input: &impl AsFd) -> io::Result<bool> {
    let timeout = Timespec::try_from(LONGEST_WAIT).map_err(io::Error::other)?;
    match poll(&mut [PollFd::new(input, PollFlags::IN)], Some(&timeout)) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::INTR) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use super::*;

    fn folder(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!(
            "/tmp/xsim-input-{tag}-{}",
            crate::dev_ops::nonce_tag()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Runs `script` with the pipe as its input, fed from `input`. Returns its output.
    fn run(dir: &Path, script: &str, input: OwnedFd) -> Vec<u8> {
        let pipe = dir.join("pipe");
        create_pipe(&pipe).unwrap();
        let child = Command::new("bash")
            .args(["-c", &format!("exec <\"$1\"; {script}"), "test"])
            .arg(&pipe)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let feed = Feed::start(input, pipe.clone());
        let output = child.wait_with_output().unwrap();
        feed.finish();
        fs::remove_file(pipe).unwrap();
        output.stdout
    }

    #[test]
    fn a_program_gets_a_large_file_and_its_end() {
        let dir = folder("large");
        let data: Vec<u8> = (0..1_000_003_u32).flat_map(u32::to_le_bytes).collect();
        fs::write(dir.join("data"), &data).unwrap();
        let file = File::open(dir.join("data")).unwrap();
        assert!(run(&dir, "cat", file.into()) == data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_keeps_what_the_program_did_not_read() {
        let dir = folder("file");
        fs::write(dir.join("list"), "one\ntwo\nthree\n").unwrap();
        let list = File::open(dir.join("list")).unwrap();
        let shared = || list.try_clone().unwrap().into();
        assert_eq!(run(&dir, "true", shared()), b"");
        assert_eq!(run(&dir, "read -r a; echo $a", shared()), b"one\n");
        assert_eq!(
            run(&dir, "sleep 0.2; read -r a; echo $a", shared()),
            b"two\n"
        );
        assert_eq!(run(&dir, "cat", shared()), b"three\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pipe_keeps_what_the_program_did_not_read() {
        let dir = folder("pipe");
        let (mut reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"one\ntwo\nthree\n").unwrap();
        let shared = || reader.try_clone().unwrap().into();
        assert_eq!(run(&dir, "read -r a; echo $a", shared()), b"one\n");
        assert_eq!(run(&dir, "true", shared()), b"");
        assert_eq!(run(&dir, "read -r a; echo $a", shared()), b"two\n");
        drop(writer);
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "three\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn input_arrives_while_the_program_runs() {
        let dir = folder("live");
        let (reader, mut writer) = io::pipe().unwrap();
        let late = thread::spawn(move || {
            for line in ["one\n", "two\n"] {
                thread::sleep(Duration::from_millis(120));
                writer.write_all(line.as_bytes()).unwrap();
            }
        });
        assert_eq!(
            run(&dir, "cat; echo end", reader.into()),
            b"one\ntwo\nend\n"
        );
        late.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_image_that_never_opens_the_pipe_does_not_block() {
        let dir = folder("old");
        let pipe = dir.join("pipe");
        create_pipe(&pipe).unwrap();
        let (mut reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"kept").unwrap();
        drop(writer);
        let started = Instant::now();
        Feed::start(reader.try_clone().unwrap().into(), pipe).finish();
        assert!(started.elapsed() < Duration::from_secs(5));
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "kept");
        fs::remove_dir_all(dir).unwrap();
    }
}
