//! stdin lines in, stdout events out.

use crate::session::{Deps, Msg, Session};
use pancracio_voice_core::protocol::{parse_line, to_line, Request};
use std::io::{self, BufRead, Write};
use std::sync::mpsc;

/// Longest accepted request line; real ones are under 100 bytes.
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    Text(String),
    /// The line exceeded the cap (it is skipped up to its newline); the total length seen.
    TooLong(usize),
    Eof,
}

/// `read_line` with a cap, since `parse_line` has none and a hostile peer could grow the buffer.
pub fn read_line_capped<R: BufRead>(r: &mut R, max: usize) -> io::Result<Line> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let avail = r.fill_buf()?;
        if avail.is_empty() {
            return Ok(if total == 0 {
                Line::Eof
            } else if total > max {
                Line::TooLong(total)
            } else {
                Line::Text(String::from_utf8_lossy(&buf).into_owned())
            });
        }
        let (chunk, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (avail.len(), false),
        };
        total += chunk;
        if total <= max {
            buf.extend_from_slice(&avail[..chunk]);
        } else {
            buf = Vec::new();
        }
        r.consume(chunk);
        if done {
            return Ok(if total > max {
                Line::TooLong(total)
            } else {
                Line::Text(String::from_utf8_lossy(&buf).into_owned())
            });
        }
    }
}

/// Reads requests from `input` until EOF and writes events to `output`. Returns after EOF.
pub fn serve<R, W>(mut input: R, mut output: W, deps: Deps) -> io::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let (out_tx, out_rx) = mpsc::channel();
    let writer = std::thread::spawn(move || -> io::Result<()> {
        for ev in out_rx {
            output.write_all(to_line(&ev).as_bytes())?;
            output.flush()?;
        }
        Ok(())
    });
    let reader_tx = tx.clone();
    std::thread::spawn(move || loop {
        let msg = match read_line_capped(&mut input, MAX_LINE) {
            Ok(Line::Text(l)) => match parse_line::<Request>(&l) {
                Ok(r) => Msg::Request(r),
                Err(_) => Msg::Bad { len: l.len() },
            },
            Ok(Line::TooLong(len)) => Msg::Bad { len },
            Ok(Line::Eof) | Err(_) => Msg::Eof,
        };
        let end = matches!(msg, Msg::Eof);
        if reader_tx.send(msg).is_err() || end {
            break;
        }
    });
    Session::new(deps, tx, out_tx).run(&rx);
    writer
        .join()
        .map_err(|_| io::Error::other("writer panicked"))?
}
