use core::str;

use crate::Error;
use crate::util::{after_quoted_string, is_token, trim_ows};

/// Max number of bytes before the first `;` of a chunk-size line, or of the whole line when
/// it has no `;`: the chunk size and the spaces and tabs after it.
const MAX_SIZE_LEN: usize = 20;

/// Max length of a chunk-size line, with chunk extensions and without the CRLF.
const MAX_SIZE_LINE_LEN: usize = 256;

/// Max length of a line of the trailer section, without the CRLF.
const MAX_TRAILER_LINE_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dechunker {
    Size,
    Chunk(usize),
    CrLf,
    Ending,
    Trailer,
    Ended,
}

#[derive(Debug)]
struct Pos {
    index_in: usize,
    index_out: usize,
}

impl Dechunker {
    pub fn new() -> Self {
        Dechunker::Size
    }

    pub fn parse_input(&mut self, src: &[u8], dst: &mut [u8]) -> Result<(usize, usize), Error> {
        let mut pos = Pos {
            index_in: 0,
            index_out: 0,
        };

        loop {
            let more = match self {
                Dechunker::Size => self.read_size(src, &mut pos)?,
                Dechunker::Chunk(_) => self.read_data(src, dst, &mut pos)?,
                Dechunker::CrLf => self.expect_crlf(src, &mut pos)?,
                Dechunker::Ending => self.trailer_or_ended(src, &mut pos)?,
                Dechunker::Trailer => self.trailer(src, &mut pos)?,
                Dechunker::Ended => false,
            };

            if !more {
                break;
            }
        }

        Ok((pos.index_in, pos.index_out))
    }

    pub fn is_on_chunk_boundary(&self) -> bool {
        *self == Self::Size
    }

    #[cfg(test)]
    fn left(&self) -> usize {
        if let Self::Chunk(l) = self { *l } else { 0 }
    }

    pub fn is_ended(&self) -> bool {
        matches!(self, Self::Ended)
    }

    #[cfg(feature = "client")]
    pub fn is_ending(&self) -> bool {
        matches!(self, Self::Ending)
    }

    fn read_size(&mut self, src: &[u8], pos: &mut Pos) -> Result<bool, Error> {
        let src = &src[pos.index_in..];

        let (line, complete) = next_line(src)?;

        // The size ends where a chunk extension starts.
        let len_end = line.iter().position(|c| *c == b';').unwrap_or(line.len());

        // More input cannot make a line shorter, so do not wait for the CRLF.
        if len_end > MAX_SIZE_LEN || line.len() > MAX_SIZE_LINE_LEN {
            return Err(Error::ChunkExpectedCrLf);
        }

        if !complete {
            return Ok(false);
        }

        let (size, ext) = line.split_at(len_end);

        // RFC 9112 section 7.1.1 permits spaces and tabs after the size only before a `;`.
        // They are accepted before the CRLF also, because real senders pad the size.
        let len_str = str::from_utf8(size)
            .ok()
            .filter(|s| s.is_ascii())
            .ok_or(Error::ChunkLenNotAscii)?
            .trim_end_matches([' ', '\t']);

        // `from_str_radix` also accepts a leading `+`.
        if !len_str.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::ChunkLenNotANumber);
        }

        let len = usize::from_str_radix(len_str, 16).map_err(|_| Error::ChunkLenNotANumber)?;

        if !valid_chunk_ext(ext) {
            return Err(Error::ChunkBadExtension);
        }

        pos.index_in += line.len() + 2;
        *self = if len == 0 {
            Self::Ending
        } else {
            Self::Chunk(len)
        };

        Ok(true)
    }

    fn read_data(&mut self, src: &[u8], dst: &mut [u8], pos: &mut Pos) -> Result<bool, Error> {
        let src = &src[pos.index_in..];
        let dst = &mut dst[pos.index_out..];

        let left = match self {
            Self::Chunk(v) => v,
            _ => unreachable!(),
        };

        // Read the smallest amount of input/output or length left of chunk.
        let to_read = src.len().min(dst.len()).min(*left);

        dst[..to_read].copy_from_slice(&src[..to_read]);
        pos.index_in += to_read;
        pos.index_out += to_read;
        *left -= to_read;

        if *left == 0 {
            *self = Self::CrLf;
        }

        Ok(to_read > 0)
    }

    fn expect_crlf(&mut self, src: &[u8], pos: &mut Pos) -> Result<bool, Error> {
        let src = &src[pos.index_in..];

        match src {
            [b'\r', b'\n', ..] => {
                pos.index_in += 2;
                *self = Self::Size;

                Ok(false)
            }
            // The CRLF is not complete yet.
            [] | [b'\r'] => Ok(false),
            // Only a CRLF can follow the data of a chunk.
            _ => Err(Error::ChunkExpectedCrLf),
        }
    }

    fn trailer_or_ended(&mut self, src: &[u8], pos: &mut Pos) -> Result<bool, Error> {
        let src = &src[pos.index_in..];

        let Some(line) = trailer_line(src)? else {
            return Ok(false);
        };

        if line.is_empty() {
            pos.index_in += 2;
            *self = Self::Ended;
        } else {
            *self = Self::Trailer;
        }

        Ok(true)
    }

    fn trailer(&mut self, src: &[u8], pos: &mut Pos) -> Result<bool, Error> {
        let src = &src[pos.index_in..];

        let Some(line) = trailer_line(src)? else {
            return Ok(false);
        };

        if !valid_trailer_field(line) {
            return Err(Error::ChunkBadTrailer);
        }

        // advance the trailer, and 2 for the crlf.
        pos.index_in += line.len() + 2;
        *self = Self::Ending;

        Ok(true)
    }
}

/// The part of the next line that is in `src`, without its line end, and whether the line
/// end is in `src` also. The line ends at the first CR or LF. Only a CRLF is a line end.
fn next_line(src: &[u8]) -> Result<(&[u8], bool), Error> {
    match src.iter().position(|c| matches!(c, b'\r' | b'\n')) {
        None => Ok((src, false)),
        Some(i) => match &src[i..] {
            [b'\r', b'\n', ..] => Ok((&src[..i], true)),
            // The LF can come with the next input.
            [b'\r'] => Ok((&src[..i], false)),
            _ => Err(Error::ChunkExpectedCrLf),
        },
    }
}

/// The next line of the trailer section, or `None` when its line end is not in `src`.
fn trailer_line(src: &[u8]) -> Result<Option<&[u8]>, Error> {
    let (line, complete) = next_line(src)?;

    // More input cannot make a line shorter, so do not wait for the CRLF.
    if line.len() > MAX_TRAILER_LINE_LEN {
        return Err(Error::ChunkExpectedCrLf);
    }

    Ok(complete.then_some(line))
}

/// Whether `line` is a field line of a trailer section (RFC 9112 section 5):
/// `field-name ":" OWS field-value OWS`. No whitespace can come before the `:`.
fn valid_trailer_field(line: &[u8]) -> bool {
    let name_len = line.iter().take_while(|b| is_token(**b)).count();
    let Some(value) = line[name_len..].strip_prefix(b":") else {
        return false;
    };

    name_len > 0
        && value
            .iter()
            .all(|b| matches!(b, b'\t' | b' ' | 0x21..=0x7e | 0x80..=0xff))
}

/// Whether `ext` is the chunk extensions of a chunk-size line (RFC 9112 section 7.1.1):
/// `*( BWS ";" BWS chunk-ext-name [ BWS "=" BWS chunk-ext-val ] )`. Spaces and tabs can also
/// come before the end of the line.
fn valid_chunk_ext(mut ext: &[u8]) -> bool {
    loop {
        ext = trim_ows(ext);
        if ext.is_empty() {
            return true;
        }
        let Some(rest) = ext.strip_prefix(b";") else {
            return false;
        };
        ext = trim_ows(rest);
        let len = ext.iter().take_while(|b| is_token(**b)).count();
        if len == 0 {
            return false;
        }
        ext = trim_ows(&ext[len..]);
        // A name with no value is a complete extension.
        let Some(rest) = ext.strip_prefix(b"=") else {
            continue;
        };
        ext = trim_ows(rest);
        if let Some(rest) = ext.strip_prefix(b"\"") {
            let Some(rest) = after_quoted_string(rest) else {
                return false;
            };
            ext = rest;
            continue;
        }
        let len = ext.iter().take_while(|b| is_token(**b)).count();
        if len == 0 {
            return false;
        }
        ext = &ext[len..];
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_dechunk_size() -> Result<(), Error> {
        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(b"", &mut b)?, (0, 0));
        assert_eq!(d.parse_input(b"2", &mut b)?, (0, 0));
        assert_eq!(d.parse_input(b"2\r", &mut b)?, (0, 0));
        assert_eq!(d.left(), 0);
        assert_eq!(d.parse_input(b"2\r\n", &mut b)?, (3, 0));
        assert_eq!(d.left(), 2);
        Ok(())
    }

    #[test]
    fn test_dechunk_size_meta() -> Result<(), Error> {
        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(b"2;meta\r", &mut b)?, (0, 0));
        assert_eq!(d.parse_input(b"2;meta\r\n", &mut b)?, (8, 0));
        Ok(())
    }

    #[test]
    fn test_dechunk_size_not_meta() -> Result<(), Error> {
        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(b"9\r\nnot meta;\r\n", &mut b)?, (14, 9));
        assert_eq!(String::from_utf8_lossy(&b[..9]), "not meta;");
        Ok(())
    }

    #[test]
    #[cfg(feature = "client")]
    fn test_dechunk_data() -> Result<(), Error> {
        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(b"2\r\nOK", &mut b)?, (5, 2));
        assert_eq!(&b[..2], b"OK");
        assert_eq!(d.left(), 0);
        assert_eq!(d.parse_input(b"\r\n", &mut b)?, (2, 0));
        assert_eq!(d.left(), 0);
        assert!(!d.is_ended());
        assert!(!d.is_ending());
        assert_eq!(d.parse_input(b"0\r\n", &mut b)?, (3, 0));
        assert!(!d.is_ended());
        assert!(d.is_ending());
        assert_eq!(d.parse_input(b"\r\n", &mut b)?, (2, 0));
        assert!(d.is_ended());
        assert!(!d.is_ending());
        Ok(())
    }

    #[test]
    fn test_dechunk_size_without_end_is_rejected() {
        let mut b = [0; 1024];
        assert_eq!(
            Dechunker::new().parse_input(&[b'0'; 20], &mut b),
            Ok((0, 0))
        );
        assert_eq!(
            Dechunker::new().parse_input(&[b'0'; 21], &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
    }

    #[test]
    fn test_dechunk_signed_chunk_extension_is_accepted() -> Result<(), Error> {
        // The shape of a chunk-size line in the AWS SigV4 streaming format.
        let mut line = b"400;chunk-signature=".to_vec();
        line.extend_from_slice(&[b'a'; 64]);
        line.extend_from_slice(b"\r\n");

        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(&line, &mut b)?, (86, 0));
        assert_eq!(d.left(), 0x400);
        Ok(())
    }

    #[test]
    fn test_dechunk_long_chunk_extension_is_accepted() -> Result<(), Error> {
        let mut line = b"5;".to_vec();
        line.resize(256, b'x');
        line.push(b'\r');

        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(&line, &mut b)?, (0, 0));
        line.push(b'\n');
        assert_eq!(d.parse_input(&line, &mut b)?, (258, 0));
        assert_eq!(d.left(), 5);
        Ok(())
    }

    #[test]
    fn test_dechunk_chunk_extension_over_the_limit_is_rejected() {
        let mut line = b"5;".to_vec();
        line.resize(257, b'x');

        let mut b = [0; 1024];
        assert_eq!(
            Dechunker::new().parse_input(&line, &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
        line.extend_from_slice(b"\r\n");
        assert_eq!(
            Dechunker::new().parse_input(&line, &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
    }

    #[test]
    fn test_dechunk_size_must_be_hex_digits() {
        let inputs: [&[u8]; 5] = [b"+5\r\n", b" 5\r\n", b"5\x0c\r\n", b"+5;x\r\n", b"\r\n"];
        for input in inputs {
            let mut b = [0; 1024];
            assert_eq!(
                Dechunker::new().parse_input(input, &mut b),
                Err(Error::ChunkLenNotANumber),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn test_dechunk_size_must_be_ascii() {
        let inputs: [&[u8]; 2] = [b"5\xa0\r\n", "5\u{a0}\r\n".as_bytes()];
        for input in inputs {
            let mut b = [0; 1024];
            assert_eq!(
                Dechunker::new().parse_input(input, &mut b),
                Err(Error::ChunkLenNotAscii),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn test_dechunk_spaces_and_tabs_after_size_are_accepted() -> Result<(), Error> {
        let mut b = [0; 1024];

        let mut d = Dechunker::new();
        assert_eq!(d.parse_input(b"5 \t\r\n", &mut b)?, (5, 0));
        assert_eq!(d.left(), 5);

        let mut d = Dechunker::new();
        assert_eq!(d.parse_input(b"5 ;x\r\n", &mut b)?, (6, 0));
        assert_eq!(d.left(), 5);
        Ok(())
    }

    #[test]
    fn test_dechunk_valid_chunk_extensions_are_accepted() -> Result<(), Error> {
        let inputs: [&[u8]; 6] = [
            b"5;a\r\n",
            b"5;a=b\r\n",
            b"5;a;b=c\r\n",
            b"5 ; a = b ; c \r\n",
            b"5;a=\"b c;d\\\"e\"\r\n",
            b"5;a=\"\"\r\n",
        ];
        for input in inputs {
            let mut d = Dechunker::new();
            let mut b = [0; 1024];
            assert_eq!(
                d.parse_input(input, &mut b)?,
                (input.len(), 0),
                "input: {input:?}"
            );
            assert_eq!(d.left(), 5);
        }
        Ok(())
    }

    #[test]
    fn test_dechunk_bad_chunk_extensions_are_rejected() {
        let inputs: [&[u8]; 10] = [
            b"5;\r\n",
            b"5;;a\r\n",
            b"5;a=\r\n",
            b"5;a b\r\n",
            b"5;a=b=c\r\n",
            b"5;a@b\r\n",
            b"5;a\x00b\r\n",
            b"5;a=\"b\r\n",
            b"5;a=\"b\x00\"\r\n",
            b"5;a=\"b\"c\r\n",
        ];
        for input in inputs {
            let mut b = [0; 1024];
            assert_eq!(
                Dechunker::new().parse_input(input, &mut b),
                Err(Error::ChunkBadExtension),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn test_dechunk_bare_cr_or_lf_in_size_line_is_rejected() {
        let inputs: [&[u8]; 4] = [b"5\n", b"5;a\nb\r\n", b"5\rX", b"5;a\rb\r\n"];
        for input in inputs {
            let mut b = [0; 1024];
            assert_eq!(
                Dechunker::new().parse_input(input, &mut b),
                Err(Error::ChunkExpectedCrLf),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn test_dechunk_size_over_the_limit_with_extension_is_rejected() {
        let mut b = [0; 1024];
        assert_eq!(
            Dechunker::new().parse_input(b"000000000000000000005;x\r\n", &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
    }

    #[test]
    fn test_dechunk_longest_size_line_is_accepted() -> Result<(), Error> {
        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(b"00000000000000000005\r", &mut b)?, (0, 0));
        assert_eq!(d.parse_input(b"00000000000000000005\r\n", &mut b)?, (22, 0));
        assert_eq!(d.left(), 5);
        Ok(())
    }

    #[test]
    fn test_dechunk_bytes_after_chunk_data_are_rejected() {
        let mut b = [0; 1024];
        assert_eq!(
            Dechunker::new().parse_input(b"2\r\nOKX", &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
        assert_eq!(
            Dechunker::new().parse_input(b"2\r\nOK\rX", &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
    }

    #[test]
    fn test_dechunk_partial_crlf_after_chunk_data_waits() -> Result<(), Error> {
        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(b"2\r\nOK\r", &mut b)?, (5, 2));
        assert_eq!(d.parse_input(b"\r", &mut b)?, (0, 0));
        assert_eq!(d.parse_input(b"\r\n", &mut b)?, (2, 0));
        assert!(d.is_on_chunk_boundary());
        Ok(())
    }

    #[test]
    fn test_dechunk_trailer_fields_are_accepted() -> Result<(), Error> {
        let inputs: [&[u8]; 4] = [
            b"0\r\nx-a: b\r\n\r\n",
            b"0\r\nx-a:\r\n\r\n",
            b"0\r\nx-a: b c\t\r\n\r\n",
            b"0\r\nx-a: b\r\ny: \xa0\r\n\r\n",
        ];
        for input in inputs {
            let mut d = Dechunker::new();
            let mut b = [0; 1024];
            assert_eq!(
                d.parse_input(input, &mut b)?,
                (input.len(), 0),
                "input: {input:?}"
            );
            assert!(d.is_ended());
        }
        Ok(())
    }

    #[test]
    fn test_dechunk_bad_trailer_fields_are_rejected() {
        let inputs: [&[u8]; 6] = [
            b"0\r\nnot a field\r\n\r\n",
            b"0\r\n: v\r\n\r\n",
            b"0\r\nx : v\r\n\r\n",
            b"0\r\n x: v\r\n\r\n",
            b"0\r\nx: a\x00b\r\n\r\n",
            b"0\r\nx: a\x7fb\r\n\r\n",
        ];
        for input in inputs {
            let mut b = [0; 1024];
            assert_eq!(
                Dechunker::new().parse_input(input, &mut b),
                Err(Error::ChunkBadTrailer),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn test_dechunk_bare_cr_or_lf_in_trailer_section_is_rejected() {
        let inputs: [&[u8]; 4] = [
            b"0\r\n\nx: a\r\n\r\n",
            b"0\r\nx: a\ny: b\r\n\r\n",
            b"0\r\nx: a\ry",
            b"0\r\n\rx",
        ];
        for input in inputs {
            let mut b = [0; 1024];
            assert_eq!(
                Dechunker::new().parse_input(input, &mut b),
                Err(Error::ChunkExpectedCrLf),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn test_dechunk_longest_trailer_line_is_accepted() -> Result<(), Error> {
        let mut input = b"0\r\nx: ".to_vec();
        input.resize(3 + 4096, b'a');
        input.push(b'\r');

        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        assert_eq!(d.parse_input(&input, &mut b)?, (3, 0));
        input.extend_from_slice(b"\n\r\n");
        assert_eq!(d.parse_input(&input[3..], &mut b)?, (4096 + 4, 0));
        assert!(d.is_ended());
        Ok(())
    }

    #[test]
    fn test_dechunk_trailer_line_over_the_limit_is_rejected() {
        let mut input = b"0\r\nx: ".to_vec();
        input.resize(3 + 4097, b'a');

        let mut b = [0; 1024];
        assert_eq!(
            Dechunker::new().parse_input(&input, &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
        input.extend_from_slice(b"\r\n\r\n");
        assert_eq!(
            Dechunker::new().parse_input(&input, &mut b),
            Err(Error::ChunkExpectedCrLf)
        );
    }

    #[test]
    fn test_dechunk_one_chunk_at_a_time() -> Result<(), Error> {
        let mut d = Dechunker::new();
        let mut b = [0; 1024];
        const DATA: &[u8] = b"4\r\ndata\r\n4\r\nmoar\r\n";
        assert_eq!(d.parse_input(DATA, &mut b)?, (9, 4));

        // Stop reading on every chunk boundary.
        assert!(d.is_on_chunk_boundary());

        assert_eq!(String::from_utf8_lossy(&b[..4]), "data");
        Ok(())
    }
}
