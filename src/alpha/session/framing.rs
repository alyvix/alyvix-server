// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The framing of the session protocol: a `Content-Length` header, an empty line, the body.
//!
//! The other side is the process of a run, which is treated as one that can be taken over: the
//! limits here are the ones of the protocol and are checked before memory is taken.

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The largest body of the protocol.
pub const MAX_MESSAGE_BYTES: u64 = 64 * 1024 * 1024;
/// The longest header line of the protocol, with its end of line.
const MAX_HEADER_LINE_BYTES: u64 = 256;
const CONTENT_LENGTH: &str = "content-length";

#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("the stream ended inside a message")]
    Truncated,
    #[error("a header line is longer than {MAX_HEADER_LINE_BYTES} bytes or is not text")]
    BadHeader,
    #[error("a message has no valid Content-Length header")]
    NoLength,
    #[error("a message of {0} bytes is larger than the protocol allows")]
    TooLarge(u64),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub async fn write_message(writer: &mut (impl AsyncWrite + Unpin), body: &[u8]) -> std::io::Result<()> {
    writer.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

/// The body of the next message; `None` when the stream ended where a message would start.
pub async fn read_message(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Vec<u8>>, FramingError> {
    read_message_within(reader, MAX_MESSAGE_BYTES).await
}

/// The same, for a stream whose messages are smaller than the protocol allows.
pub async fn read_message_within(reader: &mut (impl AsyncBufRead + Unpin), max_bytes: u64) -> Result<Option<Vec<u8>>, FramingError> {
    let mut length = None;
    let mut first = true;
    loop {
        let mut line = Vec::new();
        (&mut *reader).take(MAX_HEADER_LINE_BYTES).read_until(b'\n', &mut line).await?;
        if line.is_empty() {
            return if first { Ok(None) } else { Err(FramingError::Truncated) };
        }
        first = false;
        if line.last() != Some(&b'\n') {
            // The line was cut by the limit, or by the end of the stream.
            return Err(if line.len() as u64 == MAX_HEADER_LINE_BYTES { FramingError::BadHeader } else { FramingError::Truncated });
        }
        let line = std::str::from_utf8(&line).map_err(|_| FramingError::BadHeader)?.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case(CONTENT_LENGTH)
        {
            length = Some(value.trim().parse::<u64>().map_err(|_| FramingError::NoLength)?);
        }
    }
    let length = length.ok_or(FramingError::NoLength)?;
    if length > max_bytes {
        return Err(FramingError::TooLarge(length));
    }
    // The buffer grows with the bytes that arrive: a header alone takes no memory.
    let mut body = Vec::new();
    (&mut *reader).take(length).read_to_end(&mut body).await?;
    if body.len() as u64 != length {
        return Err(FramingError::Truncated);
    }
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    async fn read_all(bytes: &[u8]) -> Result<Vec<Vec<u8>>, FramingError> {
        let mut reader = BufReader::new(bytes);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).await? {
            messages.push(message);
        }
        Ok(messages)
    }

    #[tokio::test]
    async fn what_is_written_is_read_back() {
        let mut stream = Vec::new();
        write_message(&mut stream, b"{\"a\":1}").await.unwrap();
        write_message(&mut stream, b"").await.unwrap();
        write_message(&mut stream, "{\"è\":2}".as_bytes()).await.unwrap();
        let messages = read_all(&stream).await.unwrap();
        assert_eq!(messages, [b"{\"a\":1}".to_vec(), Vec::new(), "{\"è\":2}".as_bytes().to_vec()]);
    }

    #[tokio::test]
    async fn other_headers_and_other_letter_cases_are_accepted() {
        let stream = b"Content-Type: application/json\r\ncontent-length: 2\r\n\r\n{}";
        assert_eq!(read_all(stream).await.unwrap(), [b"{}".to_vec()]);
    }

    #[tokio::test]
    async fn a_stream_that_ends_inside_a_message_is_an_error() {
        assert!(matches!(read_all(b"Content-Length: 5\r\n\r\n{}").await, Err(FramingError::Truncated)));
        assert!(matches!(read_all(b"Content-Length: 5\r\n").await, Err(FramingError::Truncated)));
        assert!(matches!(read_all(b"Content-Len").await, Err(FramingError::Truncated)));
    }

    #[tokio::test]
    async fn a_message_without_a_length_is_refused() {
        assert!(matches!(read_all(b"\r\n{}").await, Err(FramingError::NoLength)));
        assert!(matches!(read_all(b"Content-Length: many\r\n\r\n").await, Err(FramingError::NoLength)));
        assert!(matches!(read_all(b"Content-Length: -1\r\n\r\n").await, Err(FramingError::NoLength)));
    }

    #[tokio::test]
    async fn the_limits_are_checked_before_the_body_is_read() {
        let large = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE_BYTES + 1);
        assert!(matches!(read_all(large.as_bytes()).await, Err(FramingError::TooLarge(_))));
        // A header line with no end takes at most 256 bytes.
        let endless = vec![b'x'; 10_000];
        assert!(matches!(read_all(&endless).await, Err(FramingError::BadHeader)));
        let mut not_text = vec![0xff, 0xfe];
        not_text.extend_from_slice(b"\r\n\r\n");
        assert!(matches!(read_all(&not_text).await, Err(FramingError::BadHeader)));
    }
}
