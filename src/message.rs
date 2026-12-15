use std::io::{self, Read, Write};

use crate::{
    frame,
    frame::{Decoder, Encoder, FrameError},
};

/// Changes whenever the two ends of an older and a newer wye could not work
/// together.
pub const VERSION: u8 = 1;

const HELLO: u8 = b'h';
const INPUT: u8 = b'i';
const OUTPUT: u8 = b'o';
const RESIZE: u8 = b'r';
const ENDED: u8 = b'e';
const DETACHED: u8 = b'd';
const KICKED: u8 = b'k';
const LEAVE: u8 = b'l';

const TYPE: u8 = b't';
const WATCH: u8 = b'w';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Type,
    Watch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

/// What the serving end says first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hello {
    pub session: u32,
    pub mode: Mode,
}

/// What goes through an attached session. The serving end sends the hello,
/// output, and the end; the attached end sends input, its size, and that it
/// leaves for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Hello(Hello),
    Input(Vec<u8>),
    Output(Vec<u8>),
    Resize(Size),
    Ended,
    Detached,
    Kicked,
    Leave,
}

#[derive(Debug, thiserror::Error)]
pub enum MessageError {
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("malformed message from the session")]
    Malformed,
    #[error("the other end speaks wye attach version {0}, this is version {VERSION}")]
    Incompatible(u8),
}

impl Message {
    /// Whether the serving end sends nothing after this.
    #[must_use]
    pub const fn is_last(&self) -> bool {
        matches!(self, Self::Ended | Self::Detached | Self::Kicked)
    }

    pub fn write_to(&self, stream: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Hello(hello) => frame::write(stream, HELLO, &hello.encode()),
            Self::Input(bytes) => frame::write(stream, INPUT, bytes),
            Self::Output(bytes) => frame::write(stream, OUTPUT, bytes),
            Self::Resize(size) => {
                let body = Encoder::default()
                    .u32(u32::from(size.cols))
                    .u32(u32::from(size.rows))
                    .finish();

                frame::write(stream, RESIZE, &body)
            }
            Self::Ended => frame::write(stream, ENDED, &[]),
            Self::Detached => frame::write(stream, DETACHED, &[]),
            Self::Kicked => frame::write(stream, KICKED, &[]),
            Self::Leave => frame::write(stream, LEAVE, &[]),
        }
    }

    pub fn read_from(stream: &mut impl Read) -> Result<Self, MessageError> {
        let (kind, body) = frame::read(stream)?;

        match kind {
            HELLO => Hello::decode(&body).map(Self::Hello),
            INPUT => Ok(Self::Input(body)),
            OUTPUT => Ok(Self::Output(body)),
            RESIZE => decode_size(&body).map(Self::Resize),
            ENDED => Ok(Self::Ended),
            DETACHED => Ok(Self::Detached),
            KICKED => Ok(Self::Kicked),
            LEAVE => Ok(Self::Leave),
            _ => Err(MessageError::Malformed),
        }
    }
}

impl Mode {
    #[must_use]
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Type => TYPE,
            Self::Watch => WATCH,
        }
    }

    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            TYPE => Some(Self::Type),
            WATCH => Some(Self::Watch),
            _ => None,
        }
    }
}

impl Hello {
    /// Version, mode, then the session number.
    fn encode(self) -> Vec<u8> {
        Encoder::default()
            .u8(VERSION)
            .u8(self.mode.to_byte())
            .u32(self.session)
            .finish()
    }

    fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let mut decoder = Decoder::new(body);
        let version = decoder.u8()?;
        if version != VERSION {
            return Err(MessageError::Incompatible(version));
        }
        let mode = Mode::from_byte(decoder.u8()?).ok_or(MessageError::Malformed)?;
        let session = decoder.u32()?;

        Ok(Self { session, mode })
    }
}

fn decode_size(body: &[u8]) -> Result<Size, MessageError> {
    let mut decoder = Decoder::new(body);
    let mut dimension = || {
        let value = decoder.u32()?;

        u16::try_from(value).map_err(|_| MessageError::Malformed)
    };

    Ok(Size {
        cols: dimension()?,
        rows: dimension()?,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn round_trip(message: &Message) -> Message {
        let mut stream = Vec::new();
        message.write_to(&mut stream).unwrap();

        Message::read_from(&mut Cursor::new(stream)).unwrap()
    }

    #[test]
    fn every_message_round_trips() {
        let messages = [
            Message::Hello(Hello {
                session: 3,
                mode: Mode::Watch,
            }),
            Message::Hello(Hello {
                session: 1,
                mode: Mode::Type,
            }),
            Message::Input(b"ls -l\n".to_vec()),
            Message::Output(vec![0, 0xff, 0x1b]),
            Message::Resize(Size {
                cols: 120,
                rows: 40,
            }),
            Message::Ended,
            Message::Detached,
            Message::Kicked,
            Message::Leave,
        ];
        for message in &messages {
            assert_eq!(&round_trip(message), message);
        }
    }

    #[test]
    fn another_version_is_named() {
        let mut stream = Vec::new();
        frame::write(&mut stream, HELLO, &[VERSION + 1, TYPE, 0, 0, 0, 1]).unwrap();
        assert!(matches!(
            Message::read_from(&mut Cursor::new(stream)),
            Err(MessageError::Incompatible(version)) if version == VERSION + 1
        ));
    }

    #[test]
    fn nonsense_is_malformed() {
        for (kind, body) in [
            (b'?', &b""[..]),
            (HELLO, &[VERSION, b'x', 0, 0, 0, 1]),
            (RESIZE, &[0, 1, 0, 0, 0, 0, 0, 1]),
        ] {
            let mut stream = Vec::new();
            frame::write(&mut stream, kind, body).unwrap();
            assert!(matches!(
                Message::read_from(&mut Cursor::new(stream)),
                Err(MessageError::Malformed)
            ));
        }
    }
}
