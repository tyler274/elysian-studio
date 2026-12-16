//! Implicit FTPS (TCP/990) matching ClusterM `obn::ftps` printer quirks:
//! PASV IP rewrite, delayed data-channel TLS after `150`, PROT P.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, StreamOwned};
use thiserror::Error;

use crate::mqtt::LAN_MQTT_USER;
use crate::tls::{lan_client_config, server_name, TlsError};

pub const LAN_FTPS_PORT: u16 = 990;

#[derive(Debug, Error)]
pub enum FtpsError {
    #[error("ftps: {0}")]
    Message(String),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

struct Control {
    tls: StreamOwned<ClientConnection, TcpStream>,
    buf: Vec<u8>,
}

impl Control {
    fn cmd(&mut self, line: &str) -> Result<(u16, String), FtpsError> {
        self.tls.write_all(line.as_bytes())?;
        self.tls.write_all(b"\r\n")?;
        self.tls.flush()?;
        self.read_reply()
    }

    fn read_line(&mut self) -> Result<String, FtpsError> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line = self.buf.drain(..=i).collect::<Vec<_>>();
                if line.ends_with(b"\n") {
                    line.pop();
                }
                if line.ends_with(b"\r") {
                    line.pop();
                }
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            let mut tmp = [0u8; 1024];
            let n = self.tls.read(&mut tmp)?;
            if n == 0 {
                return Err(FtpsError::Message("control closed".into()));
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }

    fn read_reply(&mut self) -> Result<(u16, String), FtpsError> {
        let first = self.read_line()?;
        if first.len() < 4 || !first.as_bytes()[..3].iter().all(u8::is_ascii_digit) {
            return Err(FtpsError::Message(format!("bad ftp reply: {first}")));
        }
        let code: u16 = first[..3]
            .parse()
            .map_err(|_| FtpsError::Message(format!("bad ftp code: {first}")))?;
        let mut body = vec![strip_code(&first)];
        if first.as_bytes()[3] == b'-' {
            loop {
                let line = self.read_line()?;
                let done = line.len() >= 4
                    && line.as_bytes()[..3].iter().all(u8::is_ascii_digit)
                    && line.as_bytes()[3] == b' '
                    && line[..3] == first[..3];
                body.push(strip_code(&line));
                if done {
                    break;
                }
            }
        }
        Ok((code, body.join("\n")))
    }
}

fn strip_code(line: &str) -> String {
    if line.len() >= 4 && line.as_bytes()[..3].iter().all(u8::is_ascii_digit) {
        line[4..].to_string()
    } else {
        line.to_string()
    }
}

/// Parsed FTPS `LIST` directory entry (OBN `ftps_parse.hpp` / `ftps_parse_test.cpp`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FtpsEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
}

fn parse_strict_u8(raw: &str) -> Option<u8> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 3 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Reject leading-zero octal-like forms such as "0255" (allow "0" itself).
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u8>().ok()
}

/// Parse `227 Entering Passive Mode (h1,h2,h3,h4,p1,p2)` strictly (OBN `ftps_parse_test.cpp`).
///
/// Rejects out-of-range octets, negative values, octal-like leading zeros, wrong tuple length,
/// reversed parentheses, and port `0`.
pub fn parse_pasv_reply(body: &str) -> Option<([u8; 4], u16)> {
    let start = body.find('(')?;
    let end = body[start + 1..].find(')')? + start + 1;
    let inner = &body[start + 1..end];
    let parts: Vec<&str> = inner.split(',').collect();
    if parts.len() != 6 {
        return None;
    }
    let h = [
        parse_strict_u8(parts[0])?,
        parse_strict_u8(parts[1])?,
        parse_strict_u8(parts[2])?,
        parse_strict_u8(parts[3])?,
    ];
    let p1 = u16::from(parse_strict_u8(parts[4])?);
    let p2 = u16::from(parse_strict_u8(parts[5])?);
    let port = p1 * 256 + p2;
    if port == 0 {
        return None;
    }
    Some((h, port))
}

/// Parse `227 Entering Passive Mode (h1,h2,h3,h4,p1,p2)` and return the data port.
pub fn parse_pasv_port(body: &str) -> Option<u16> {
    parse_pasv_reply(body).map(|(_, port)| port)
}

fn month_from_abbr(m: &str) -> Option<u32> {
    match m {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Howard Hinnant's civil-date-to-days-since-1970-01-01 (pure arithmetic, UTC).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn utc_timestamp(year: i64, month: u32, day: u32, hour: u32, min: u32) -> u64 {
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60;
    secs.max(0) as u64
}

/// Parse one Unix-style FTPS `LIST` line (`Mon DD YYYY` or `Mon DD HH:MM`) deterministically
/// relative to `now_utc` (OBN `ftps_parse_test.cpp`).
pub fn parse_ls_line(line: &str, now_utc: i64) -> Option<FtpsEntry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let first_ch = line.chars().next()?;
    if !matches!(first_ch, '-' | 'd' | 'l' | 'b' | 'c' | 'p' | 's') {
        return None;
    }
    let is_dir = first_ch == 'd';
    let is_symlink = first_ch == 'l';

    // Walk 8 whitespace-delimited fields: perms, links, uid, gid, size, mon, day, year_or_hhmm.
    // The filename begins immediately after the single whitespace run following field 8.
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut fields: [&str; 8] = [""; 8];
    for slot in &mut fields {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        *slot = &line[start..i];
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }

    let size: u64 = fields[4].parse().ok()?;
    let month = month_from_abbr(fields[5])?;
    let day: u32 = fields[6].parse().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }

    let mtime = if let Some((hh, mm)) = fields[7].split_once(':') {
        let hour: u32 = hh.parse().ok()?;
        let min: u32 = mm.parse().ok()?;
        if hour > 23 || min > 59 {
            return None;
        }
        let (now_year, _, _) = civil_from_days(now_utc.div_euclid(86_400));
        let mut ts = utc_timestamp(now_year, month, day, hour, min) as i64;
        // Standard Unix `ls` rule: timestamps > ~6 months in the future belong to last year.
        const SIX_MONTHS_SECS: i64 = 183 * 86_400;
        if ts - now_utc > SIX_MONTHS_SECS {
            ts = utc_timestamp(now_year - 1, month, day, hour, min) as i64;
        }
        ts.max(0) as u64
    } else {
        let year: i64 = fields[7].parse().ok()?;
        if !(1970..=9999).contains(&year) {
            return None;
        }
        utc_timestamp(year, month, day, 0, 0)
    };

    let raw_name = &line[i..];
    let name = if is_symlink {
        raw_name
            .split_once(" -> ")
            .map(|(n, _)| n)
            .unwrap_or(raw_name)
    } else {
        raw_name
    };
    if name.is_empty() {
        return None;
    }
    Some(FtpsEntry {
        name: name.to_string(),
        is_dir,
        size,
        mtime,
    })
}

fn connect_tls(
    host: &str,
    port: u16,
    config: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<StreamOwned<ClientConnection, TcpStream>, FtpsError> {
    let tcp = TcpStream::connect((host, port))?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let name = server_name(host)?;
    let conn =
        ClientConnection::new(config, name).map_err(|err| FtpsError::Message(err.to_string()))?;
    Ok(StreamOwned::new(conn, tcp))
}

/// Upload `bytes` to `remote_name` at the FTPS root (`STOR`).
pub fn stor(
    host: &str,
    access_code: &str,
    remote_name: &str,
    bytes: &[u8],
) -> Result<(), FtpsError> {
    let config = lan_client_config()?;
    let mut ctrl = Control {
        tls: connect_tls(host, LAN_FTPS_PORT, config.clone(), Duration::from_secs(15))?,
        buf: Vec::new(),
    };
    let (code, body) = ctrl.read_reply()?;
    if code != 220 {
        return Err(FtpsError::Message(format!("no 220 banner: {code} {body}")));
    }
    let (code, body) = ctrl.cmd(&format!("USER {LAN_MQTT_USER}"))?;
    if code == 331 {
        let (code, body) = ctrl.cmd(&format!("PASS {access_code}"))?;
        if code != 230 {
            return Err(FtpsError::Message(format!("login rejected: {code} {body}")));
        }
    } else if code != 230 {
        return Err(FtpsError::Message(format!("USER rejected: {code} {body}")));
    }
    for line in ["TYPE I", "PBSZ 0", "PROT P"] {
        let (code, body) = ctrl.cmd(line)?;
        if code != 200 {
            return Err(FtpsError::Message(format!(
                "{line} rejected: {code} {body}"
            )));
        }
    }

    let (code, body) = ctrl.cmd("PASV")?;
    if code != 227 {
        return Err(FtpsError::Message(format!("PASV rejected: {code} {body}")));
    }
    let data_port = parse_pasv_port(&body)
        .ok_or_else(|| FtpsError::Message(format!("PASV unparseable: {body}")))?;
    // Ignore the PASV IP (often 0.0.0.0) and reconnect to the control host.
    let data_tcp = TcpStream::connect((host, data_port))?;
    data_tcp.set_read_timeout(Some(Duration::from_secs(120)))?;
    data_tcp.set_write_timeout(Some(Duration::from_secs(120)))?;

    let (code, body) = ctrl.cmd(&format!("STOR {remote_name}"))?;
    if code != 150 && code != 125 {
        return Err(FtpsError::Message(format!("STOR rejected: {code} {body}")));
    }

    let mut data = connect_tls_on(host, config, data_tcp)?;
    data.write_all(bytes)?;
    data.flush()?;
    data.conn.send_close_notify();
    let _ = data.flush();
    drop(data);

    let (code, body) = ctrl.read_reply()?;
    if code != 226 && code != 250 {
        return Err(FtpsError::Message(format!(
            "STOR incomplete: {code} {body}"
        )));
    }
    let _ = ctrl.cmd("QUIT");
    Ok(())
}

fn connect_tls_on(
    host: &str,
    config: Arc<ClientConfig>,
    tcp: TcpStream,
) -> Result<StreamOwned<ClientConnection, TcpStream>, FtpsError> {
    let name = server_name(host)?;
    let conn =
        ClientConnection::new(config, name).map_err(|err| FtpsError::Message(err.to_string()))?;
    Ok(StreamOwned::new(conn, tcp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pasv() {
        assert_eq!(
            parse_pasv_port("Entering Passive Mode (0,0,0,0,20,80)"),
            Some(20 * 256 + 80)
        );
        assert_eq!(
            parse_pasv_port("227 Entering Passive Mode (192,168,1,9,195,80)."),
            Some(195 * 256 + 80)
        );
        assert_eq!(parse_pasv_port("no tuple"), None);
    }
}
