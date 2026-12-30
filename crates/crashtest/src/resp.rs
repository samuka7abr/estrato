//! The few lines of RESP2 the server target needs.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, bail};
use bytes::Bytes;
use estrato_engine::Op;

#[derive(Debug)]
pub struct Client {
    stream: BufReader<TcpStream>,
    request: Vec<u8>,
}

impl Client {
    pub fn connect(addr: SocketAddr) -> io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        Ok(Self {
            stream: BufReader::new(stream),
            request: Vec::new(),
        })
    }

    /// Sends a write and waits for the answer: `None` if the server
    /// acknowledged it, the error line if it refused.
    pub fn write(&mut self, op: &Op) -> anyhow::Result<Option<String>> {
        let reply = match op {
            Op::Put { key, value } => self.call(&[b"SET", key, value])?,
            Op::Delete { key } => self.call(&[b"DEL", key])?,
        };
        let acknowledged = reply.starts_with('+') || reply.starts_with(':');
        Ok((!acknowledged).then_some(reply))
    }

    pub fn get(&mut self, key: &[u8]) -> anyhow::Result<Option<Bytes>> {
        let reply = self.call(&[b"GET", key])?;
        let Some(len) = reply.strip_prefix('$') else {
            bail!("unexpected reply to GET: {reply}");
        };
        if len == "-1" {
            return Ok(None);
        }
        let len: usize = len.parse().context("length of a bulk reply")?;
        let mut value = vec![0; len + 2];
        self.stream.read_exact(&mut value)?;
        value.truncate(len);
        Ok(Some(value.into()))
    }

    /// Sends one command and reads the first line of the reply.
    fn call(&mut self, args: &[&[u8]]) -> anyhow::Result<String> {
        self.request.clear();
        write!(self.request, "*{}\r\n", args.len())?;
        for arg in args {
            write!(self.request, "${}\r\n", arg.len())?;
            self.request.extend_from_slice(arg);
            self.request.extend_from_slice(b"\r\n");
        }
        self.stream.get_mut().write_all(&self.request)?;
        let mut line = String::new();
        self.stream.read_line(&mut line)?;
        let Some(line) = line.strip_suffix("\r\n") else {
            bail!("connection closed");
        };
        Ok(line.to_owned())
    }
}
