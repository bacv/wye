use std::io::{self, Read, Write};

/// Larger than any message wye sends, so a length beyond it means the stream
/// is not speaking wye.
const MAX_LEN: u32 = 1024 * 1024;
const HEADER_LEN: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("a frame of {0} bytes is too long")]
    TooLong(u32),
    #[error("a frame ended early")]
    Cut,
}

/// Builds the body of a frame from numbers and byte strings.
#[derive(Default)]
pub struct Encoder(Vec<u8>);

/// Takes apart what an [`Encoder`] built, in the same order.
pub struct Decoder<'a>(&'a [u8]);

/// A frame is a kind byte, a big-endian length and that many bytes.
pub fn write(stream: &mut impl Write, kind: u8, bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len())
        .ok()
        .filter(|len| *len <= MAX_LEN)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut frame = Vec::with_capacity(HEADER_LEN + bytes.len());
    frame.push(kind);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(bytes);

    stream.write_all(&frame)
}

pub fn read(stream: &mut impl Read) -> Result<(u8, Vec<u8>), FrameError> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header)?;
    let [kind, len @ ..] = header;
    let len = u32::from_be_bytes(len);
    if len > MAX_LEN {
        return Err(FrameError::TooLong(len));
    }
    let mut bytes = vec![0u8; len as usize];
    stream.read_exact(&mut bytes)?;

    Ok((kind, bytes))
}

impl Encoder {
    #[must_use]
    pub fn u8(mut self, value: u8) -> Self {
        self.0.push(value);

        self
    }

    #[must_use]
    pub fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());

        self
    }

    #[must_use]
    pub fn u64(mut self, value: u64) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());

        self
    }

    /// A length, then the bytes.
    #[must_use]
    pub fn bytes(self, bytes: &[u8]) -> Self {
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        let mut encoder = self.u32(len);
        encoder.0.extend_from_slice(bytes);

        encoder
    }

    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

impl<'a> Decoder<'a> {
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub fn u8(&mut self) -> Result<u8, FrameError> {
        let (&first, rest) = self.0.split_first().ok_or(FrameError::Cut)?;
        self.0 = rest;

        Ok(first)
    }

    pub fn u32(&mut self) -> Result<u32, FrameError> {
        Ok(u32::from_be_bytes(self.chunk()?))
    }

    pub fn u64(&mut self) -> Result<u64, FrameError> {
        Ok(u64::from_be_bytes(self.chunk()?))
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], FrameError> {
        let len = self.u32()? as usize;
        let bytes = self.0.get(..len).ok_or(FrameError::Cut)?;
        self.0 = &self.0[len..];

        Ok(bytes)
    }

    /// Whether everything was taken.
    #[must_use]
    pub const fn is_done(&self) -> bool {
        self.0.is_empty()
    }

    fn chunk<const N: usize>(&mut self) -> Result<[u8; N], FrameError> {
        let (&chunk, rest) = self.0.split_first_chunk().ok_or(FrameError::Cut)?;
        self.0 = rest;

        Ok(chunk)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut stream = Vec::new();
        write(&mut stream, b'x', b"hello").unwrap();
        write(&mut stream, b'y', b"").unwrap();
        let mut stream = Cursor::new(stream);
        assert_eq!(read(&mut stream).unwrap(), (b'x', b"hello".to_vec()));
        assert_eq!(read(&mut stream).unwrap(), (b'y', Vec::new()));
        assert!(matches!(read(&mut stream), Err(FrameError::Io(_))));
    }

    #[test]
    fn oversized_frames_are_refused() {
        let mut header = vec![b'x'];
        header.extend_from_slice(&(MAX_LEN + 1).to_be_bytes());
        assert!(matches!(
            read(&mut Cursor::new(header)),
            Err(FrameError::TooLong(_))
        ));
        let too_long = vec![0u8; MAX_LEN as usize + 1];
        assert!(write(&mut Vec::new(), b'x', &too_long).is_err());
    }

    #[test]
    fn fields_come_back_in_order() {
        let body = Encoder::default()
            .u8(7)
            .u32(70_000)
            .bytes(b"dir")
            .u64(1 << 40)
            .finish();
        let mut decoder = Decoder::new(&body);
        assert_eq!(decoder.u8().unwrap(), 7);
        assert_eq!(decoder.u32().unwrap(), 70_000);
        assert_eq!(decoder.bytes().unwrap(), b"dir");
        assert_eq!(decoder.u64().unwrap(), 1 << 40);
        assert!(decoder.is_done());
        assert!(matches!(decoder.u8(), Err(FrameError::Cut)));
    }

    #[test]
    fn a_cut_field_is_noticed() {
        let body = Encoder::default().bytes(b"long").finish();
        assert!(matches!(
            Decoder::new(&body[..6]).bytes(),
            Err(FrameError::Cut)
        ));
    }
}
