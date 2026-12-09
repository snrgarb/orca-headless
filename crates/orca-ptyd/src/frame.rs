//! Bounded newline framing shared by the daemon and the client.
//!
//! The protocol is one JSON object per line, but a line must never be allowed
//! to grow without bound: an unauthenticated peer could otherwise make the
//! daemon (or a client) buffer gigabytes before a newline arrives. [`read_frame`]
//! reads at most `limit` bytes looking for the newline and reports an
//! [`Frame::Oversized`] frame instead of growing the buffer past the cap.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// One frame read from a newline-delimited stream.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// A complete line, including the trailing newline when it was present.
    Line(Vec<u8>),
    /// The peer sent more than the cap without a newline; the caller should
    /// answer with `bad_request` when it can and close the connection.
    Oversized,
    /// The peer closed the stream cleanly.
    Eof,
}

/// Read one newline-terminated frame of at most `limit` bytes.
///
/// The read is bounded with [`AsyncReadExt::take`], so the buffer never exceeds
/// `limit` bytes even when the peer never sends a newline.
pub async fn read_frame<R>(reader: &mut R, limit: usize) -> io::Result<Frame>
where
    R: AsyncBufRead + Unpin,
{
    let limit = limit.max(1);
    let mut line = Vec::new();
    let read = {
        let mut bounded = (&mut *reader).take(limit as u64);
        bounded.read_until(b'\n', &mut line).await?
    };
    if read == 0 {
        return Ok(Frame::Eof);
    }
    if line.last() == Some(&b'\n') || read < limit {
        // A short frame that hit EOF without a newline is still a line; the
        // JSON parser will reject it if it is truncated.
        Ok(Frame::Line(line))
    } else {
        Ok(Frame::Oversized)
    }
}

#[cfg(test)]
mod tests {
    use super::{read_frame, Frame};
    use std::io;

    use tokio::io::BufReader;

    #[tokio::test]
    async fn reads_lines_and_reports_oversized_frames() {
        let data = b"one\ntwo\n".to_vec();
        let mut reader = BufReader::new(io::Cursor::new(data));
        assert_eq!(
            read_frame(&mut reader, 8).await.expect("first frame"),
            Frame::Line(b"one\n".to_vec())
        );
        assert_eq!(
            read_frame(&mut reader, 8).await.expect("second frame"),
            Frame::Line(b"two\n".to_vec())
        );
        assert_eq!(read_frame(&mut reader, 8).await.expect("eof"), Frame::Eof);
    }

    #[tokio::test]
    async fn a_frame_at_the_limit_still_fits() {
        let data = b"1234567\n".to_vec();
        let mut reader = BufReader::new(io::Cursor::new(data));
        assert_eq!(
            read_frame(&mut reader, 8).await.expect("frame"),
            Frame::Line(b"1234567\n".to_vec())
        );
    }

    #[tokio::test]
    async fn a_frame_over_the_limit_is_oversized() {
        let data = b"12345678".to_vec();
        let mut reader = BufReader::new(io::Cursor::new(data));
        assert_eq!(
            read_frame(&mut reader, 8).await.expect("frame"),
            Frame::Oversized
        );
    }
}
