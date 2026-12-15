use std::{
    ffi::OsStr,
    io,
    io::{PipeReader, PipeWriter, Read, Write},
    net::Shutdown,
    os::{fd::AsFd, unix::net::UnixStream},
    process::{Child, Command, Stdio},
};

use crate::{
    channel::{Channel, Closer},
    client::Ends,
    sys,
};

const SHELL: &str = "/bin/sh";

/// The two ends of an attached session, over the server's socket, a
/// channel or a command's pipes.
pub struct Transport {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub cut: Cut,
}

/// Cuts the transport when dropped, so that a reader blocked on it wakes up.
pub enum Cut {
    Socket(UnixStream),
    Channel(Closer),
    Command { child: Child, wake: PipeWriter },
}

/// Reads until something is written to `wake`.
struct Wakeable<R> {
    inner: R,
    wake: PipeReader,
}

impl Transport {
    pub fn local(ends: Ends) -> io::Result<Self> {
        let cut = Cut::Socket(ends.writer.try_clone()?);

        Ok(Self {
            reader: Box::new(ends.reader),
            writer: Box::new(ends.writer),
            cut,
        })
    }

    #[must_use]
    pub fn channel(channel: Channel) -> Self {
        let Channel {
            reader,
            writer,
            closer,
        } = channel;

        Self {
            reader: Box::new(reader),
            writer: Box::new(writer),
            cut: Cut::Channel(closer),
        }
    }

    /// Runs `command` with `sh -c` and talks to its standard input and
    /// output. Its standard error is this program's.
    pub fn command(command: &OsStr) -> io::Result<Self> {
        let mut child = Command::new(SHELL)
            .arg("-c")
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        let (wake_reader, wake) = io::pipe()?;

        Ok(Self {
            reader: Box::new(Wakeable {
                inner: stdout,
                wake: wake_reader,
            }),
            writer: Box::new(stdin),
            cut: Cut::Command { child, wake },
        })
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        match self {
            Self::Socket(stream) => drop(stream.shutdown(Shutdown::Both)),
            Self::Channel(closer) => closer.close(),
            Self::Command { child, wake } => {
                drop(wake.write_all(&[0]));
                drop(child.kill());
                drop(child.wait());
            }
        }
    }
}

/// Whatever the command started may hold its output open after it was
/// killed, so a read does not wait for the end of the output alone.
impl<R: Read + AsFd> Read for Wakeable<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let ready = sys::wait_readable(&[self.inner.as_fd(), self.wake.as_fd()], None)?;
            if ready[1] {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if ready[0] {
                return self.inner.read(buf);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use super::*;

    #[test]
    fn a_command_is_talked_to_on_its_pipes() {
        let mut transport =
            Transport::command(OsStr::new("read line; echo \"got $line\"")).unwrap();
        transport.writer.write_all(b"this\n").unwrap();
        let mut answer = String::new();
        transport.reader.read_to_string(&mut answer).unwrap();
        assert_eq!(answer, "got this\n");
    }

    #[test]
    fn cutting_wakes_a_reader_whose_pipe_stays_open() {
        let transport = Transport::command(OsStr::new("sleep 2 & sleep 2")).unwrap();
        let Transport {
            mut reader, cut, ..
        } = transport;
        let reading = thread::spawn(move || reader.read(&mut [0u8; 16]));
        thread::sleep(Duration::from_millis(50));
        drop(cut);
        assert!(reading.join().unwrap().is_err());
    }
}
