// SPDX-License-Identifier: GPL-2.0
//! Ask a service one protocol-level question (used by the tests).
//!
//!   nixamura probe <host> <port> <probe>
//!
//! Succeeds and prints a one-line summary if the service answered. A bare
//! TCP connect is not enough: QEMU's port forwarding accepts the connection
//! before it knows whether anything listens in the guest.
//!
//! Probes:
//!   http:<path>         any HTTP status line
//!   banner:<text>       the server speaks first and says <text>
//!   send:<text>:<want>  send <text> (with \r \n escapes), expect <want>
//!   dns:<name>          a DNS reply over TCP, any rcode
//!   mqtt                MQTT CONNECT, expect CONNACK
//!   ntp                 an NTP reply over UDP
//!   smb                 SMB2 NEGOTIATE, expect the server's dialect
//!   tls                 a TLS ClientHello, expect a TLS record back

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

fn tcp(host: &str, port: u16, payload: &[u8], minimum: usize) -> std::io::Result<Vec<u8>> {
    let addr = (host, port).to_socket_addrs()?.next().ok_or(std::io::ErrorKind::AddrNotAvailable)?;
    let mut sock = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    sock.set_read_timeout(Some(TIMEOUT))?;
    sock.set_write_timeout(Some(TIMEOUT))?;
    sock.write_all(payload)?;
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    while data.len() < minimum.max(1) {
        let n = sock.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
    }
    Ok(data)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn run(host: &str, port: u16, probe: &str) -> std::io::Result<Result<String, String>> {
    let (kind, rest) = probe.split_once(':').unwrap_or((probe, ""));
    let head = |d: &[u8], n: usize| text(&d[..d.len().min(n)]);
    let verdict = |ok: bool, shown: String| if ok { Ok(shown) } else { Err(shown) };
    Ok(match kind {
        "http" => {
            let data = tcp(host, port, format!("GET {rest} HTTP/1.0\r\nHost: {host}\r\n\r\n").as_bytes(), 12)?;
            let line = data.split(|b| *b == b'\r').next().unwrap_or(&[]);
            verdict(data.starts_with(b"HTTP/"), text(line))
        }
        "banner" => {
            let data = tcp(host, port, b"", 1)?;
            verdict(contains(&data, rest.as_bytes()), head(&data, 60))
        }
        "send" => {
            let (send, want) = rest.rsplit_once(':').unwrap_or(("", rest));
            let payload = send.replace("\\r", "\r").replace("\\n", "\n");
            let data = tcp(host, port, payload.as_bytes(), 1)?;
            verdict(contains(&data, want.as_bytes()), head(&data, 60))
        }
        "dns" => {
            let mut query = vec![0x4e, 0x58, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
            for part in rest.split('.') {
                query.push(part.len() as u8);
                query.extend_from_slice(part.as_bytes());
            }
            query.extend_from_slice(&[0, 0, 1, 0, 1]);
            let mut framed = (query.len() as u16).to_be_bytes().to_vec();
            framed.extend_from_slice(&query);
            let data = tcp(host, port, &framed, 14)?;
            if data.len() >= 14 && data[2..4] == [0x4e, 0x58] && data[4] & 0x80 != 0 {
                Ok(format!("rcode {}, {} bytes", data[5] & 15, data.len() - 2))
            } else {
                Err(format!("{:02x?}", &data[..data.len().min(20)]))
            }
        }
        "mqtt" => {
            let mut connect = vec![0x10, 16, 0, 4];
            connect.extend_from_slice(b"MQTT");
            connect.extend_from_slice(&[4, 2, 0, 60, 0, 4]);
            connect.extend_from_slice(b"nxmt");
            let data = tcp(host, port, &connect, 4)?;
            let shown: String = data.iter().take(4).map(|b| format!("{b:02x}")).collect();
            verdict(data.starts_with(&[0x20, 0x02]), shown)
        }
        "smb" => {
            // The header, then a NEGOTIATE that offers SMB 2.0.2 and 2.1.
            let mut request = vec![0, 0, 0, 104, 0xfe, b'S', b'M', b'B', 64, 0];
            request.resize(4 + 64, 0);
            request[4 + 14] = 1; // credits asked for
            request.extend_from_slice(&[36, 0, 2, 0, 1, 0]);
            request.resize(4 + 64 + 36, 0);
            request.extend_from_slice(&[0x02, 0x02, 0x10, 0x02]);
            let data = tcp(host, port, &request, 4 + 64 + 6)?;
            // The same header back, status 0, and the dialect it chose.
            if data.len() >= 74 && data[4..8] == [0xfe, b'S', b'M', b'B'] && data[12..16] == [0; 4] {
                Ok(format!("SMB dialect {:x}.{:x}.{:x}", data[73], data[72] >> 4, data[72] & 15))
            } else {
                Err(format!("{:02x?}", &data[..data.len().min(20)]))
            }
        }
        "tls" => {
            // TLS 1.2, six common suites, and the extensions a server needs
            // to pick one: curves, point formats, signature algorithms
            // (without those OpenSSL 3 finds no signature to offer, and
            // murmur closes without an alert). A server that wants more
            // answers with an alert, which is a TLS record too.
            let mut hello = vec![3, 3];
            hello.extend_from_slice(&[0x4e; 32]);
            hello.extend_from_slice(&[0, 0, 12, 0xc0, 0x2b, 0xc0, 0x2c, 0xc0, 0x2f, 0xc0, 0x30, 0x00, 0x9c, 0x00, 0x2f, 1, 0]);
            hello.extend_from_slice(&[0, 34]);
            hello.extend_from_slice(&[0, 0x0a, 0, 6, 0, 4, 0, 0x1d, 0, 0x17]);
            hello.extend_from_slice(&[0, 0x0b, 0, 2, 1, 0]);
            hello.extend_from_slice(&[0, 0x0d, 0, 14, 0, 12, 4, 3, 8, 4, 4, 1, 5, 3, 8, 5, 5, 1]);
            let mut record = vec![0x16, 3, 1, 0, hello.len() as u8 + 4, 1, 0, 0, hello.len() as u8];
            record.extend_from_slice(&hello);
            let data = tcp(host, port, &record, 5)?;
            let kind = match data.first() {
                Some(0x16) => "handshake",
                Some(0x15) => "alert",
                _ => "",
            };
            if !kind.is_empty() && data.len() >= 5 && data[1] == 3 {
                Ok(format!("TLS {kind} record, version 3.{}", data[2]))
            } else {
                Err(format!("{:02x?}", &data[..data.len().min(20)]))
            }
        }
        "ntp" => {
            let sock = UdpSocket::bind("0.0.0.0:0")?;
            sock.set_read_timeout(Some(TIMEOUT))?;
            let mut request = [0u8; 48];
            request[0] = 0x23;
            sock.send_to(&request, (host, port))?;
            let mut data = [0u8; 512];
            let (n, _) = sock.recv_from(&mut data)?;
            if n >= 48 && data[0] & 7 == 4 {
                Ok(format!("stratum {}", data[1]))
            } else {
                Err(format!("{:02x?}", &data[..n.min(8)]))
            }
        }
        _ => return Ok(Err(format!("unknown probe '{probe}'"))),
    })
}

pub fn main(args: &[String]) -> Result<(), String> {
    let [host, port, probe] = args else {
        return Err("usage: nixamura probe <host> <port> <probe>".into());
    };
    let port: u16 = port.parse().map_err(|_| format!("bad port {port}"))?;
    match run(host, port, probe) {
        Ok(Ok(shown)) => {
            println!("{shown}");
            Ok(())
        }
        Ok(Err(shown)) => Err(format!("unexpected answer: {shown}")),
        Err(error) => Err(format!("no answer: {error}")),
    }
}
