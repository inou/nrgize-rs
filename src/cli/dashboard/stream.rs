//! Keep the newest lines in memory and never print directly to the terminal.
use crate::cli::{audit::display_safe, logs};
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read},
    process::{Child, Stdio},
    sync::{Arc, Mutex},
};

#[derive(Clone, PartialEq)]
pub struct Target {
    pub host: String,
    pub service: String,
    pub runtime: String,
}

const LINES: usize = 100;
const BYTES: u64 = 4096;
type Buffer = Arc<Mutex<VecDeque<String>>>;

pub struct LogStream {
    pub target: Target,
    child: Child,
    buffer: Buffer,
    view: View,
}

#[derive(Default)]
pub struct View {
    pub lines: VecDeque<String>,
    pub status: String,
    pub changed: bool,
}

fn drain(stream: impl Read, buffer: Buffer) {
    let mut reader = BufReader::new(stream);
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        // Split even newline-free output into bounded chunks.
        match reader.by_ref().take(BYTES).read_until(b'\n', &mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = display_safe(String::from_utf8_lossy(&chunk).trim_end());
                let mut lines = buffer.lock().unwrap();
                if lines.len() == LINES {
                    lines.pop_front();
                }
                lines.push_back(text);
            }
        }
    }
}

impl LogStream {
    pub fn open(target: Target) -> io::Result<Self> {
        if target.host.starts_with('-') {
            return Err(io::Error::other("Invalid SSH host"));
        }
        let cmd = logs::build_remote_cmd(
            &target.runtime,
            &format!("{}-web", target.service),
            true,
            LINES as u32,
        );
        let child = logs::ssh_stream_command(&target.host, &cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stream = Self {
            target,
            child,
            buffer: Buffer::default(),
            view: View::default(),
        };
        let stdout = stream.child.stdout.take().unwrap();
        let stderr = stream.child.stderr.take().unwrap();
        let out = stream.buffer.clone();
        let err = stream.buffer.clone();
        std::thread::Builder::new().spawn(move || drain(stdout, out))?;
        std::thread::Builder::new().spawn(move || drain(stderr, err))?;
        Ok(stream)
    }

    pub fn poll(&mut self) -> io::Result<&View> {
        let status = match self.child.try_wait()? {
            Some(code) => format!("Log stream ended ({code}). Press l to close."),
            None => "Following container logs".to_string(),
        };
        let mut buf = self.buffer.lock().unwrap();
        self.view.changed = !buf.is_empty() || self.view.status != status;
        self.view.status = status;
        self.view.lines.append(&mut buf);
        while self.view.lines.len() > LINES {
            self.view.lines.pop_front();
        }
        Ok(&self.view)
    }
}

impl Drop for LogStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_and_terminal_safe_even_without_newlines() {
        let buffer = Buffer::default();
        drain("x".repeat(1_000_000).as_bytes(), buffer.clone());
        drain(b"last\x1b[2J\n".as_slice(), buffer.clone());
        let lines = buffer.lock().unwrap();
        assert_eq!(lines.len(), LINES);
        assert!(lines
            .iter()
            .all(|l| l.len() <= BYTES as usize && !l.contains('\x1b')));
        assert!(lines.back().unwrap().starts_with("last"));
    }
}
