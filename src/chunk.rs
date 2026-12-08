use core::str;

use crate::Error;
use crate::util::find_crlf;

/// Max number of bytes before the first `;` of a chunk-size line: the chunk size and any
/// whitespace around it.
const MAX_SIZE_LEN: usize = 20;

/// Max length of a chunk-size line, with chunk extensions and without the CRLF.
const MAX_SIZE_LINE_LEN: usize = 256;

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

        let line_end = find_crlf(src);

        // Without a CRLF, a CR as the last byte can be the start of the CRLF, so it is not
        // part of the line.
        let line = match line_end {
            Some(i) => &src[..i],
            None => src.strip_suffix(b"\r").unwrap_or(src),
        };

        // The size ends where a chunk extension starts.
        let len_end = line.iter().position(|c| *c == b';').unwrap_or(line.len());

        // More input cannot make a line shorter, so do not wait for the CRLF.
        if len_end > MAX_SIZE_LEN || line.len() > MAX_SIZE_LINE_LEN {
            return Err(Error::ChunkExpectedCrLf);
        }

        let Some(i) = line_end else {
            return Ok(false);
        };

        let len_str = str::from_utf8(&src[..len_end])
            .map_err(|_| Error::ChunkLenNotAscii)?
            .trim();

        let len = usize::from_str_radix(len_str, 16).map_err(|_| Error::ChunkLenNotANumber)?;

        pos.index_in += i + 2;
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

        let i = match find_crlf(src) {
            Some(v) => v,
            None => return Ok(false),
        };

        if i == 0 {
            pos.index_in += 2;
            *self = Self::Ended;
        } else {
            // Non-crlf before
            *self = Self::Trailer;
        }

        Ok(true)
    }

    fn trailer(&mut self, src: &[u8], pos: &mut Pos) -> Result<bool, Error> {
        let src = &src[pos.index_in..];

        let i = match find_crlf(src) {
            Some(v) => v,
            None => return Ok(false),
        };
        assert!(i > 0);

        // advance the trailer, and 2 for the crlf.
        pos.index_in += i + 2;
        *self = Self::Ending;

        Ok(true)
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
