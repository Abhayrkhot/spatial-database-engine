//! A minimal keep-alive HTTP/1.1 client: one TCP connection, requests sent back to back from the
//! calling task. Load generators run one of these per simulated client.
//!
//! It writes prebuilt request bytes and parses responses with `httparse` in place, with no
//! connection task, channel or per-request allocation beyond the response body. A general
//! client (hyper's connection API, used before) costs several task wake-ups per request, and on
//! this machine that made the load generator, not the server, the limit near 300K req/s.

use bytes::{Buf, Bytes, BytesMut};
use hyper::{Method, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `http://host:port` or `host:port` to `host:port`.
pub fn authority(base: &str) -> String {
    base.trim_start_matches("http://").trim_end_matches('/').to_owned()
}

/// A complete request, serialized once and sent many times.
#[derive(Clone, Debug)]
pub struct RawRequest(Bytes);

impl RawRequest {
    pub fn new(host: &str, method: &Method, path: &str, body: Option<&[u8]>, headers: &[(&str, &str)]) -> Self {
        let mut b = Vec::with_capacity(128 + path.len() + body.map_or(0, <[u8]>::len));
        b.extend_from_slice(method.as_str().as_bytes());
        b.push(b' ');
        b.extend_from_slice(path.as_bytes());
        b.extend_from_slice(b" HTTP/1.1\r\nhost: ");
        b.extend_from_slice(host.as_bytes());
        b.extend_from_slice(b"\r\n");
        for (k, v) in headers {
            b.extend_from_slice(k.as_bytes());
            b.extend_from_slice(b": ");
            b.extend_from_slice(v.as_bytes());
            b.extend_from_slice(b"\r\n");
        }
        match body {
            Some(body) => {
                b.extend_from_slice(b"content-type: application/json\r\ncontent-length: ");
                b.extend_from_slice(body.len().to_string().as_bytes());
                b.extend_from_slice(b"\r\n\r\n");
                b.extend_from_slice(body);
            }
            None if *method == Method::GET || *method == Method::HEAD => b.extend_from_slice(b"\r\n"),
            None => b.extend_from_slice(b"content-length: 0\r\n\r\n"),
        }
        RawRequest(Bytes::from(b))
    }
}

pub struct Conn {
    stream: TcpStream,
    host: String,
    buf: BytesMut,
}

impl Conn {
    pub async fn connect(base: &str) -> anyhow::Result<Conn> {
        let host = authority(base);
        let stream = TcpStream::connect(&host).await?;
        stream.set_nodelay(true)?;
        Ok(Conn { stream, host, buf: BytesMut::with_capacity(16 << 10) })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Sends one request and reads the whole response.
    pub async fn send(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Bytes>,
        headers: &[(&str, &str)],
    ) -> anyhow::Result<(StatusCode, Bytes)> {
        let req = RawRequest::new(&self.host, &method, path, body.as_deref(), headers);
        self.send_raw(&req, method == Method::HEAD).await
    }

    /// Sends a prebuilt request and reads the whole response.
    pub async fn send_raw(&mut self, req: &RawRequest, head: bool) -> anyhow::Result<(StatusCode, Bytes)> {
        self.stream.write_all(&req.0).await?;
        self.read_response(head).await
    }

    async fn fill(&mut self) -> anyhow::Result<()> {
        if self.buf.capacity() - self.buf.len() < 4096 {
            self.buf.reserve(16 << 10);
        }
        if self.stream.read_buf(&mut self.buf).await? == 0 {
            anyhow::bail!("connection closed by the server");
        }
        Ok(())
    }

    async fn read_response(&mut self, head: bool) -> anyhow::Result<(StatusCode, Bytes)> {
        let (status, header_len, framing) = loop {
            let mut headers = [httparse::EMPTY_HEADER; 32];
            let mut resp = httparse::Response::new(&mut headers);
            match resp.parse(&self.buf)? {
                httparse::Status::Complete(n) => {
                    let code = resp.code.unwrap_or(0);
                    let mut framing = Framing::Eof;
                    for h in resp.headers.iter() {
                        if h.name.eq_ignore_ascii_case("content-length") {
                            framing = Framing::Length(std::str::from_utf8(h.value)?.trim().parse()?);
                        } else if h.name.eq_ignore_ascii_case("transfer-encoding")
                            && h.value.eq_ignore_ascii_case(b"chunked")
                        {
                            framing = Framing::Chunked;
                        }
                    }
                    if head || code == 204 || code == 304 || (100..200).contains(&code) {
                        framing = Framing::Length(0);
                    }
                    break (StatusCode::from_u16(code)?, n, framing);
                }
                httparse::Status::Partial => self.fill().await?,
            }
        };
        self.buf.advance(header_len);
        let body = match framing {
            Framing::Length(len) => {
                while self.buf.len() < len {
                    self.fill().await?;
                }
                self.buf.split_to(len).freeze()
            }
            Framing::Chunked => self.read_chunked().await?,
            Framing::Eof => anyhow::bail!("response without content-length or chunked encoding"),
        };
        Ok((status, body))
    }

    async fn read_chunked(&mut self) -> anyhow::Result<Bytes> {
        let mut body = BytesMut::new();
        loop {
            let line_end = loop {
                if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                    break i;
                }
                self.fill().await?;
            };
            let size_str = std::str::from_utf8(&self.buf[..line_end])?;
            let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)?;
            self.buf.advance(line_end + 2);
            if size == 0 {
                // Trailers (none expected) end with an empty line.
                loop {
                    if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                        self.buf.advance(i + 2);
                        if i == 0 {
                            return Ok(body.freeze());
                        }
                    } else {
                        self.fill().await?;
                    }
                }
            }
            while self.buf.len() < size + 2 {
                self.fill().await?;
            }
            body.extend_from_slice(&self.buf[..size]);
            self.buf.advance(size + 2);
        }
    }
}

enum Framing {
    Length(usize),
    Chunked,
    Eof,
}
