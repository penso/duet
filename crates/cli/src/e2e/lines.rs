//! Newline-delimited JSON-RPC over the tunnel, as MCP's stdio transport
//! frames it, with a bound on each line so a peer cannot grow memory.

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// Longest message either side accepts.
pub(crate) const MAX_LINE: usize = duet_protocol::wire::MAX_FRAME_BYTES;

/// The next line, without its newline; `None` at the end of the stream.
/// A line over [`MAX_LINE`] is an error: the stream cannot be trusted to
/// resynchronize after it.
pub(crate) async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let limit = u64::try_from(MAX_LINE + 1).unwrap_or(u64::MAX);
    let read = (&mut *reader)
        .take(limit)
        .read_until(b'\n', &mut line)
        .await?;
    if read == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    } else if line.len() > MAX_LINE {
        return Err(std::io::Error::other("message too long"));
    }
    Ok(Some(line))
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    #[tokio::test]
    async fn lines_are_split_and_bounded() -> std::io::Result<()> {
        let mut reader = BufReader::new(&b"{\"a\":1}\n{\"b\":2}"[..]);
        assert_eq!(read_line(&mut reader).await?, Some(b"{\"a\":1}".to_vec()));
        assert_eq!(read_line(&mut reader).await?, Some(b"{\"b\":2}".to_vec()));
        assert_eq!(read_line(&mut reader).await?, None);
        let long = vec![b'x'; MAX_LINE + 10];
        let mut reader = BufReader::new(&long[..]);
        assert!(read_line(&mut reader).await.is_err());
        Ok(())
    }
}
