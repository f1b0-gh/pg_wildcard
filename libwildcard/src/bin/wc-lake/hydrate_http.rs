// SPDX-License-Identifier: Apache-2.0
//! Bounded curl transport for explicit operator-supplied source URLs.
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::ops::Range;
use std::process::{Command, Stdio};

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid source HTTP range response",
    )
}
pub(super) fn read(url: &str, size: u64, range: Range<u64>, to: &mut [u8]) -> io::Result<()> {
    let allowed = url.starts_with("https://")
        || url
            .strip_prefix("http://")
            .and_then(|p| p.split('/').next())
            .and_then(|a| a.parse::<SocketAddr>().ok())
            .is_some_and(|a| a.ip().is_loopback());
    if !allowed
        || url.len() > 16 << 10
        || url
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b'"' | b'\\'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected HTTPS or an explicit loopback HTTP address",
        ));
    }
    let last = range
        .end
        .checked_sub(1)
        .filter(|n| *n >= range.start)
        .ok_or_else(invalid)?;
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--fail",
            "--globoff",
            "--proto",
            "=https,http",
            "--connect-timeout",
            "5",
            "--max-time",
            "30",
            "--range",
            &format!("{}-{last}", range.start),
            "--max-filesize",
            &to.len().to_string(),
            "--write-out",
            "\n%{http_code}\n%header{content-range}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        writeln!(child.stdin.take().ok_or_else(invalid)?, "url = \"{url}\"")?;
        let mut output = child.stdout.take().ok_or_else(invalid)?;
        output.read_exact(to)?;
        let mut trailer = Vec::new();
        output.take(256).read_to_end(&mut trailer)?;
        let expected = format!("\n206\nbytes {}-{last}/{size}", range.start);
        if trailer != expected.as_bytes()
            && !(range.start == 0 && range.end == size && trailer == b"\n200\n")
        {
            return Err(invalid());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err(invalid());
    }
    Ok(())
}
