pub const CODE_LEN: usize = 32;
const ENCODED_LEN: usize = (CODE_LEN * 4).div_ceil(3);
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const GROUP_BYTES: usize = 3;
const GROUP_CHARS: usize = 4;
const SEXTET_MASK: u32 = 0b11_1111;

pub type Code = [u8; CODE_LEN];

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    #[error("the code has the wrong length")]
    WrongLength,
    #[error("the code is not valid base64")]
    NotBase64,
    #[error("expected host:port:code")]
    NotATarget,
    #[error("{0:?} is not a port number")]
    NotAPort(String),
}

/// What `lofuse connect` takes: `host:port:code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub code: Code,
}

#[must_use]
pub fn generate() -> Code {
    let mut code = [0; CODE_LEN];
    getrandom::fill(&mut code).expect("the operating system provides random bytes");

    code
}

/// Base64url without padding, the form a code takes on the command line.
#[must_use]
pub fn encode(code: &Code) -> String {
    let mut text = String::with_capacity(ENCODED_LEN);
    for bytes in code.chunks(GROUP_BYTES) {
        encode_group(bytes, &mut text);
    }

    text
}

fn encode_group(bytes: &[u8], text: &mut String) {
    let group = bytes.iter().enumerate().fold(0, |group, (index, &byte)| {
        group | (u32::from(byte) << (16 - 8 * index))
    });
    for index in 0..=bytes.len() {
        let sextet = (group >> (18 - 6 * index)) & SEXTET_MASK;
        text.push(char::from(ALPHABET[sextet as usize]));
    }
}

pub fn decode(text: &str) -> Result<Code, CodeError> {
    if text.len() != ENCODED_LEN {
        return Err(CodeError::WrongLength);
    }
    let mut code = [0; CODE_LEN];
    for (chars, bytes) in text
        .as_bytes()
        .chunks(GROUP_CHARS)
        .zip(code.chunks_mut(GROUP_BYTES))
    {
        decode_group(chars, bytes)?;
    }

    Ok(code)
}

fn decode_group(chars: &[u8], bytes: &mut [u8]) -> Result<(), CodeError> {
    let mut group = 0;
    for (index, &char) in chars.iter().enumerate() {
        group |= sextet(char)? << (18 - 6 * index);
    }
    // Bits past the last byte must be zero, so that each code has exactly one
    // text form.
    if group & (0xFF_FFFF >> (8 * bytes.len())) != 0 {
        return Err(CodeError::NotBase64);
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = (group >> (16 - 8 * index)) as u8;
    }

    Ok(())
}

fn sextet(char: u8) -> Result<u32, CodeError> {
    let position = ALPHABET.iter().position(|&known| known == char);

    position
        .map(|sextet| sextet as u32)
        .ok_or(CodeError::NotBase64)
}

/// The code is split off at the last colon and the port at the one before it.
pub fn parse_target(text: &str) -> Result<Target, CodeError> {
    let (address, code) = text.rsplit_once(':').ok_or(CodeError::NotATarget)?;
    let (host, port) = address.rsplit_once(':').ok_or(CodeError::NotATarget)?;
    if host.is_empty() {
        return Err(CodeError::NotATarget);
    }

    Ok(Target {
        host: host.to_owned(),
        port: parse_port(port)?,
        code: decode(code)?,
    })
}

fn parse_port(text: &str) -> Result<u16, CodeError> {
    match text.parse() {
        Ok(0) | Err(_) => Err(CodeError::NotAPort(text.to_owned())),
        Ok(port) => Ok(port),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const README_CODE: &str = "1BabIkn2-fBGdMVbroY3Ay9naOqeFVRBE_llcONR54o";

    fn counting() -> Code {
        core::array::from_fn(|index| index as u8)
    }

    #[test]
    fn encodes_as_unpadded_base64url() {
        assert_eq!(
            encode(&counting()),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
        assert_eq!(encode(&[0xFF; CODE_LEN]), format!("{}8", "_".repeat(42)));
    }

    #[test]
    fn decoding_reverses_encoding() {
        assert_eq!(decode(&encode(&counting())), Ok(counting()));
        let code = generate();
        assert_eq!(decode(&encode(&code)), Ok(code));
        assert_eq!(encode(&decode(README_CODE).unwrap()), README_CODE);
    }

    #[test]
    fn decode_rejects_other_lengths() {
        assert_eq!(decode(""), Err(CodeError::WrongLength));
        assert_eq!(
            decode(README_CODE.get(1..).unwrap()),
            Err(CodeError::WrongLength)
        );
        assert_eq!(
            decode(&format!("{README_CODE}=")),
            Err(CodeError::WrongLength)
        );
    }

    #[test]
    fn decode_rejects_characters_outside_the_alphabet() {
        let standard_alphabet = README_CODE.replace('-', "+");
        assert_eq!(decode(&standard_alphabet), Err(CodeError::NotBase64));
        let non_ascii = format!("\u{e9}{}", README_CODE.get(2..).unwrap());
        assert_eq!(decode(&non_ascii), Err(CodeError::NotBase64));
    }

    #[test]
    fn decode_rejects_a_second_spelling_of_the_same_code() {
        let spelling = format!("{}9", "_".repeat(42));
        assert_eq!(decode(&spelling), Err(CodeError::NotBase64));
    }

    #[test]
    fn parses_a_target() {
        let target = parse_target(&format!("10.77.0.2:50093:{README_CODE}")).unwrap();
        assert_eq!(target.host, "10.77.0.2");
        assert_eq!(target.port, 50093);
        assert_eq!(target.code, decode(README_CODE).unwrap());
    }

    #[test]
    fn rejects_malformed_targets() {
        assert_eq!(parse_target(README_CODE), Err(CodeError::NotATarget));
        assert_eq!(
            parse_target(&format!("50093:{README_CODE}")),
            Err(CodeError::NotATarget)
        );
        assert_eq!(
            parse_target(&format!(":50093:{README_CODE}")),
            Err(CodeError::NotATarget)
        );
        assert_eq!(
            parse_target("host:50093:short"),
            Err(CodeError::WrongLength)
        );
    }

    #[test]
    fn rejects_ports_out_of_range() {
        for port in ["", "0", "65536", "-1", "port"] {
            assert_eq!(
                parse_target(&format!("host:{port}:{README_CODE}")),
                Err(CodeError::NotAPort(port.to_owned()))
            );
        }
    }
}
