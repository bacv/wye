use std::{
    io::{self, Read, Write},
    ops::Range,
    sync::Arc,
};

use snow::{Builder, HandshakeState, StatelessTransportState};

use crate::code::Code;

pub const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";

pub const FIRST_MESSAGE_LEN: usize = EPHEMERAL_KEY_LEN + TAG_LEN;

/// How much longer the answer is than the payload it carries.
pub const ANSWER_OVERHEAD: usize = EPHEMERAL_KEY_LEN + TAG_LEN;

pub const TAG_LEN: usize = 16;

const EPHEMERAL_KEY_LEN: usize = 32;

const MAX_MESSAGE_LEN: usize = 65535;

const MAX_CHUNK_LEN: usize = MAX_MESSAGE_LEN - TAG_LEN;

const LENGTH_PREFIX_LEN: usize = 2;

const PSK_LOCATION: u8 = 0;

/// Binds the handshake to this protocol. It carries no version on purpose: a
/// peer of another version still completes the handshake and can then tell
/// from the application's hello that the host is incompatible, instead of
/// being refused.
const PROLOGUE: &[u8] = b"noise-code-channel";

pub type FirstMessage = [u8; FIRST_MESSAGE_LEN];

#[derive(Debug, thiserror::Error)]
pub enum SecureError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("noise: {0}")]
    Noise(#[from] snow::Error),
}

/// The transport keys of an established channel.
#[derive(Clone)]
pub struct Keys(Arc<StatelessTransportState>);

/// The host's side of a handshake whose first message matched a code.
pub struct Matched(HandshakeState);

/// The joining side of a handshake whose first message is sent.
pub struct Initiator(HandshakeState);

/// Decrypts the peer's transport messages into a byte stream.
pub struct SecureReader<R> {
    keys: Keys,
    inner: R,
    nonce: u64,
    message: Vec<u8>,
    plaintext: Vec<u8>,
    unread: Range<usize>,
    /// Once a message is lost or forged the stream cannot be resynchronised.
    failure: Option<io::ErrorKind>,
}

/// Encrypts a byte stream into transport messages. Each `write` is sent at
/// once.
pub struct SecureWriter<W> {
    keys: Keys,
    inner: W,
    nonce: u64,
    frames: Vec<u8>,
    /// After a failed write the peer may hold part of a message.
    failure: Option<io::ErrorKind>,
}

impl From<SecureError> for io::Error {
    fn from(err: SecureError) -> Self {
        match err {
            SecureError::Io(err) => err,
            SecureError::Noise(err) => Self::new(io::ErrorKind::InvalidData, err),
        }
    }
}

impl Keys {
    fn established(handshake: HandshakeState) -> Result<Self, snow::Error> {
        let transport = handshake.into_stateless_transport_mode()?;

        Ok(Self(Arc::new(transport)))
    }

    /// Encrypts one packet; `nonce` must never repeat with these keys.
    pub fn seal(&self, nonce: u64, plaintext: &[u8], out: &mut [u8]) -> Result<usize, snow::Error> {
        self.0.write_message(nonce, plaintext, out)
    }

    pub fn open(&self, nonce: u64, sealed: &[u8], out: &mut [u8]) -> Result<usize, snow::Error> {
        self.0.read_message(nonce, sealed, out)
    }

    pub fn reader<R: Read>(&self, inner: R) -> SecureReader<R> {
        SecureReader {
            keys: self.clone(),
            inner,
            nonce: 0,
            message: vec![0; MAX_MESSAGE_LEN],
            plaintext: vec![0; MAX_CHUNK_LEN],
            unread: 0..0,
            failure: None,
        }
    }

    pub fn writer<W: Write>(&self, inner: W) -> SecureWriter<W> {
        SecureWriter {
            keys: self.clone(),
            inner,
            nonce: 0,
            frames: Vec::new(),
            failure: None,
        }
    }
}

/// Starts a handshake as the joining peer.
pub fn start(code: &Code) -> Result<(Initiator, FirstMessage), snow::Error> {
    let mut handshake = builder(code)?.build_initiator()?;
    let mut first = [0; FIRST_MESSAGE_LEN];
    handshake.write_message(&[], &mut first)?;

    Ok((Initiator(handshake), first))
}

/// Connects as the joining peer. Returns the keys and the host's hello.
pub fn initiate<S: Read + Write>(
    stream: &mut S,
    code: &Code,
) -> Result<(Keys, Vec<u8>), SecureError> {
    let (initiator, first) = start(code)?;
    send_frame(stream, &first)?;
    let mut answer = vec![0; read_length(stream)?];
    stream.read_exact(&mut answer)?;

    Ok(initiator.finish(&answer)?)
}

/// Reads a joining peer's first message, or `None` if it is not one.
pub fn read_first(stream: &mut impl Read) -> io::Result<Option<FirstMessage>> {
    if read_length(stream)? != FIRST_MESSAGE_LEN {
        return Ok(None);
    }
    let mut first = [0; FIRST_MESSAGE_LEN];
    stream.read_exact(&mut first)?;

    Ok(Some(first))
}

/// Whether the first message was made with this code.
#[must_use]
pub fn matches(code: &Code, first: &FirstMessage) -> Option<Matched> {
    let mut handshake = builder(code).and_then(Builder::build_responder).ok()?;
    handshake.read_message(first, &mut []).ok()?;

    Some(Matched(handshake))
}

/// Makes the answer that carries `payload` and completes the handshake.
pub fn answer(matched: Matched, payload: &[u8]) -> Result<(Keys, Vec<u8>), snow::Error> {
    let Matched(mut handshake) = matched;
    let mut message = vec![0; ANSWER_OVERHEAD + payload.len()];
    let len = handshake.write_message(payload, &mut message)?;
    message.truncate(len);

    Ok((Keys::established(handshake)?, message))
}

/// Answers the peer with the hello, which completes the handshake.
pub fn accept(
    stream: &mut impl Write,
    matched: Matched,
    hello: &[u8],
) -> Result<Keys, SecureError> {
    let (keys, message) = answer(matched, hello)?;
    send_frame(stream, &message)?;

    Ok(keys)
}

fn builder(code: &Code) -> Result<Builder<'_>, snow::Error> {
    Builder::new(NOISE_PARAMS.parse()?)
        .prologue(PROLOGUE)?
        .psk(PSK_LOCATION, code)
}

fn send_frame(stream: &mut impl Write, message: &[u8]) -> Result<(), SecureError> {
    let mut frame = Vec::with_capacity(LENGTH_PREFIX_LEN + message.len());
    frame.extend_from_slice(&length_prefix(message.len()));
    frame.extend_from_slice(message);
    stream.write_all(&frame)?;
    stream.flush()?;

    Ok(())
}

/// Snow never makes a message longer than `MAX_MESSAGE_LEN`, so the length
/// always fits.
const fn length_prefix(len: usize) -> [u8; LENGTH_PREFIX_LEN] {
    (len as u16).to_be_bytes()
}

fn read_length(stream: &mut impl Read) -> io::Result<usize> {
    let mut prefix = [0; LENGTH_PREFIX_LEN];
    stream.read_exact(&mut prefix)?;

    Ok(usize::from(u16::from_be_bytes(prefix)))
}

/// Like `read_length`, but `None` if the stream ends before the prefix.
fn read_length_or_end(stream: &mut impl Read) -> io::Result<Option<usize>> {
    let mut prefix = [0; LENGTH_PREFIX_LEN];
    if read_retrying(stream, &mut prefix[..1])? == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut prefix[1..])?;

    Ok(Some(usize::from(u16::from_be_bytes(prefix))))
}

fn read_retrying(stream: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match stream.read(buf) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

impl Initiator {
    /// Reads the host's answer. Returns the keys and the payload it carried.
    pub fn finish(self, answer: &[u8]) -> Result<(Keys, Vec<u8>), snow::Error> {
        let Self(mut handshake) = self;
        let mut payload = vec![0; answer.len()];
        let len = handshake.read_message(answer, &mut payload)?;
        payload.truncate(len);

        Ok((Keys::established(handshake)?, payload))
    }
}

impl<R: Read> SecureReader<R> {
    /// Reads messages until one has plaintext. Returns 0 only where the
    /// stream ends between messages.
    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, SecureError> {
        loop {
            let Some(len) = read_length_or_end(&mut self.inner)? else {
                return Ok(0);
            };
            self.inner.read_exact(&mut self.message[..len])?;
            let opened = self.open(len, buf)?;
            if opened > 0 {
                return Ok(opened);
            }
        }
    }

    /// Decrypts straight into `buf` when the whole plaintext fits there.
    fn open(&mut self, len: usize, buf: &mut [u8]) -> Result<usize, snow::Error> {
        let message = &self.message[..len];
        let opened = if buf.len() >= len.saturating_sub(TAG_LEN) {
            self.keys.0.read_message(self.nonce, message, buf)?
        } else {
            let plaintext_len =
                self.keys
                    .0
                    .read_message(self.nonce, message, &mut self.plaintext)?;
            self.unread = 0..plaintext_len;
            self.copy_unread(buf)
        };
        // Snow refuses the nonce `u64::MAX`, so this cannot overflow.
        self.nonce += 1;

        Ok(opened)
    }

    fn copy_unread(&mut self, buf: &mut [u8]) -> usize {
        let unread = &self.plaintext[self.unread.clone()];
        let copied = unread.len().min(buf.len());
        buf[..copied].copy_from_slice(&unread[..copied]);
        self.unread.start += copied;

        copied
    }
}

impl<R: Read> Read for SecureReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(kind) = self.failure {
            return Err(kind.into());
        }
        if !self.unread.is_empty() || buf.is_empty() {
            return Ok(self.copy_unread(buf));
        }

        self.receive(buf)
            .map_err(io::Error::from)
            .inspect_err(|err| self.failure = Some(err.kind()))
    }
}

impl<W: Write> SecureWriter<W> {
    fn send(&mut self, plaintext: &[u8]) -> Result<(), SecureError> {
        self.frames.clear();
        for chunk in plaintext.chunks(MAX_CHUNK_LEN) {
            self.seal(chunk)?;
        }
        self.inner.write_all(&self.frames)?;

        Ok(())
    }

    fn seal(&mut self, chunk: &[u8]) -> Result<(), snow::Error> {
        let start = self.frames.len();
        let body = start + LENGTH_PREFIX_LEN;
        self.frames.resize(body + chunk.len() + TAG_LEN, 0);
        let len = self
            .keys
            .0
            .write_message(self.nonce, chunk, &mut self.frames[body..])?;
        self.frames[start..body].copy_from_slice(&length_prefix(len));
        // Snow refuses the nonce `u64::MAX`, so this cannot overflow.
        self.nonce += 1;

        Ok(())
    }
}

impl<W: Write> Write for SecureWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(kind) = self.failure {
            return Err(kind.into());
        }
        self.send(buf)
            .map_err(io::Error::from)
            .inspect_err(|err| self.failure = Some(err.kind()))?;

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, os::unix::net::UnixStream, thread};

    use super::*;

    const CODE: Code = [5; 32];

    fn connected_keys() -> (Keys, Keys) {
        let (mut joiner, mut host) = UnixStream::pair().unwrap();
        let joining = thread::spawn(move || initiate(&mut joiner, &CODE).unwrap());
        let first = read_first(&mut host).unwrap().unwrap();
        let host_keys = accept(&mut host, matches(&CODE, &first).unwrap(), b"hello").unwrap();
        let (joiner_keys, hello) = joining.join().unwrap();
        assert_eq!(hello, b"hello");

        (joiner_keys, host_keys)
    }

    fn sealed(keys: &Keys, writes: &[&[u8]]) -> Vec<u8> {
        let mut sent = Vec::new();
        let mut writer = keys.writer(&mut sent);
        for bytes in writes {
            assert_eq!(writer.write(bytes).unwrap(), bytes.len());
        }

        sent
    }

    #[test]
    fn only_the_right_code_matches() {
        let mut sent = Vec::new();
        drop(initiate(&mut Cursor::new(&mut sent), &CODE));
        let first = read_first(&mut &sent[..]).unwrap().unwrap();
        assert!(matches(&CODE, &first).is_some());
        let mut other = CODE;
        other[31] ^= 1;
        assert!(matches(&other, &first).is_none());
        assert!(matches(&CODE, &first).is_some());
    }

    #[test]
    fn anything_but_a_first_message_is_ignored() {
        let mut junk = &b"GET / HTTP/1.0\r\n\r\n"[..];
        assert_eq!(read_first(&mut junk).unwrap(), None);
    }

    #[test]
    fn large_writes_are_split_and_reassembled() {
        let (joiner, host) = connected_keys();
        let data: Vec<u8> = (0..200_000u32).map(|index| index as u8).collect();
        let sent = sealed(&joiner, &[&data, b"", b"tail"]);
        assert_eq!(
            sent.len(),
            data.len() + 4 + 5 * (LENGTH_PREFIX_LEN + TAG_LEN)
        );

        let mut received = Vec::new();
        host.reader(&sent[..]).read_to_end(&mut received).unwrap();
        assert_eq!(received[..data.len()], data[..]);
        assert_eq!(&received[data.len()..], b"tail");
    }

    #[test]
    fn small_reads_take_a_message_in_parts() {
        let (joiner, host) = connected_keys();
        let sent = sealed(&host, &[b"abc", b"de"]);
        let mut reader = joiner.reader(&sent[..]);
        let mut part = [0; 2];
        for expected in [2, 1, 2, 0] {
            assert_eq!(reader.read(&mut part).unwrap(), expected);
        }
    }

    #[test]
    fn a_forged_message_ends_the_stream() {
        let (joiner, host) = connected_keys();
        let mut sent = sealed(&joiner, &[b"first", b"second"]);
        sent[LENGTH_PREFIX_LEN] ^= 1;
        let mut reader = host.reader(&sent[..]);
        let mut buf = [0; 16];
        assert_eq!(
            reader.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(
            reader.read(&mut buf).is_err(),
            "the next message is not read"
        );
    }

    #[test]
    fn a_replayed_message_is_refused() {
        let (joiner, host) = connected_keys();
        let once = sealed(&joiner, &[b"pay"]);
        let twice = [once.clone(), once].concat();
        let mut reader = host.reader(&twice[..]);
        let mut buf = [0; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 3);
        assert!(reader.read(&mut buf).is_err());
    }

    #[test]
    fn a_cut_message_is_an_error_not_the_end() {
        let (joiner, host) = connected_keys();
        let sent = sealed(&joiner, &[b"whole"]);
        let mut buf = [0; 16];
        assert_eq!(host.reader(&sent[..0]).read(&mut buf).unwrap(), 0);
        for cut in [1, sent.len() - 1] {
            let err = host.reader(&sent[..cut]).read(&mut buf).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn a_host_without_an_answer_refuses_the_join() {
        let mut stream = Cursor::new(Vec::new());
        let Err(SecureError::Io(err)) = initiate(&mut stream, &CODE) else {
            panic!("the join succeeded without an answer");
        };
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_datagram_handshake_agrees_on_keys() {
        let (initiator, first) = start(&CODE).unwrap();
        let (host_keys, answer_message) =
            answer(matches(&CODE, &first).unwrap(), b"hello").unwrap();
        assert_eq!(answer_message.len(), ANSWER_OVERHEAD + b"hello".len());
        let (keys, hello) = initiator.finish(&answer_message).unwrap();
        assert_eq!(hello, b"hello");
        let mut sealed = [0; 64];
        let len = keys.seal(7, b"ping", &mut sealed).unwrap();
        assert_eq!(len, b"ping".len() + TAG_LEN);
        let mut opened = [0; 64];
        assert_eq!(host_keys.open(7, &sealed[..len], &mut opened).unwrap(), 4);
        assert_eq!(&opened[..4], b"ping");
        assert!(host_keys.open(8, &sealed[..len], &mut opened).is_err());
        sealed[0] ^= 1;
        assert!(host_keys.open(7, &sealed[..len], &mut opened).is_err());
    }

    #[test]
    fn an_answer_from_another_code_is_refused() {
        let (initiator, first) = start(&CODE).unwrap();
        let (other_initiator, other_first) = start(&[6; 32]).unwrap();
        drop(other_initiator);
        let (_, wrong) = answer(matches(&[6; 32], &other_first).unwrap(), b"").unwrap();
        assert!(matches(&[6; 32], &first).is_none());
        assert!(initiator.finish(&wrong).is_err());
    }
}
