use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

/// Reads newline-delimited output from a child process pipe, decoding each
/// line with `String::from_utf8_lossy` instead of `AsyncBufReadExt::lines()`.
///
/// `.lines()` returns an `Err` and silently stops reading the moment it hits
/// a single invalid UTF-8 byte. On Windows this bites hard: `powershell.exe`
/// writes redirected stdout/stderr using the OS's *console codepage*, which
/// on a zh-CN system is GBK, not UTF-8 — so any error message containing
/// Chinese text (e.g. a localized "无法连接到远程服务器" network exception)
/// corrupts the stream and the reader silently gives up on the rest,
/// swallowing exactly the line that would have explained the failure. This
/// lossy reader keeps going regardless of encoding.
pub async fn read_lines_lossy<R, F>(reader: R, mut on_line: F)
where
    R: AsyncRead + Unpin,
    F: FnMut(String),
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
                    buf.pop();
                }
                on_line(String::from_utf8_lossy(&buf).into_owned());
            }
            Err(_) => break,
        }
    }
}
