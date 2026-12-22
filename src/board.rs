//! The NTL WiFi driver.
//!
//! The board speaks the OpenBCI WiFi Shield protocol:
//!
//! 1. The shield is found by SSDP (or `params.ip_address`, or `192.168.4.1` in
//!    direct mode).
//! 2. This host opens a TCP server on `params.ip_port`, and tells the shield
//!    over HTTP (`POST /tcp`) to connect to it and send raw packages.
//! 3. Commands go over HTTP (`POST /command`); streaming is `GET /stream/start`
//!    and `/stream/stop`.
//! 4. Data arrives on the TCP connection as 33-byte Cyton packages: `0xA0`,
//!    sample number, 8 × 24-bit EEG, 6 aux bytes, and an end byte `0xC0`–`0xC6`
//!    whose low nibble says what the aux bytes are.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::core::{
    cast_16bit_to_int32, cast_24bit_to_int32, timestamp, Board, Buffers, Error, InputParams, Result,
};
use crate::descr::{self, BoardDescr, Preset};

/// Bytes per package on the TCP connection.
pub const PACKAGE_SIZE: usize = 33;
pub const START_BYTE: u8 = 0xA0;
pub const END_BYTE_STANDARD: u8 = 0xC0;
pub const END_BYTE_ANALOG: u8 = 0xC1;
pub const END_BYTE_MAX: u8 = 0xC6;
/// The shield's address in direct (access point) mode, used when SSDP finds
/// nothing.
pub const DIRECT_MODE_IP: &str = "192.168.4.1";

const ADS1299_VREF: f64 = 4.5;
const ADS1299_GAIN: f64 = 24.0;

/// `Vref / (2^23 - 1) / gain * 1e6` µV per count, the `2^23 - 1` computed
/// in `f32`.
pub fn eeg_scale() -> f64 {
    ADS1299_VREF / f64::from((2f64.powi(23) - 1.0) as f32) / ADS1299_GAIN * 1_000_000.0
}

/// `0.002 / 2^4` g per count.
pub const ACCEL_SCALE: f64 = 0.002 / 16.0;

/// The UDP protocol id.
pub const IP_PROTOCOL_UDP: i32 = 1;

/// Decodes packages into default-preset rows, carrying the last non-zero
/// accelerometer reading forward.
#[derive(Debug, Default)]
pub struct Decoder {
    accel: [f64; 3],
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// A row from a 33-byte package, or `None` if it is not one (wrong start
    /// or end byte). Timestamp left at 0.
    pub fn decode(&mut self, b: &[u8], d: &BoardDescr) -> Option<Vec<f64>> {
        if b.len() != PACKAGE_SIZE || b[0] != START_BYTE {
            return None;
        }
        // Indexed from the sample number, as for the Cyton.
        let bytes = &b[1..];
        if bytes[31] < END_BYTE_STANDARD || bytes[31] > END_BYTE_MAX {
            log::warn!("Wrong end byte {}", bytes[31]);
            return None;
        }
        let mut row = vec![0.0; d.num_rows];
        row[d.package_num_channel.expect("package_num_channel")] = f64::from(bytes[0]);
        let scale = eeg_scale();
        for (i, &ch) in d.eeg_channels.iter().enumerate() {
            row[ch] = scale * f64::from(cast_24bit_to_int32(&bytes[1 + 3 * i..]));
        }
        // The end byte, then the six raw aux bytes, whatever the mode.
        row[d.other_channels[0]] = f64::from(bytes[31]);
        for i in 0..6 {
            row[d.other_channels[1 + i]] = f64::from(bytes[25 + i]);
        }
        if bytes[31] == END_BYTE_STANDARD {
            let raw = [
                cast_16bit_to_int32(&bytes[25..]),
                cast_16bit_to_int32(&bytes[27..]),
                cast_16bit_to_int32(&bytes[29..]),
            ];
            if raw[0] != 0 {
                for (a, r) in self.accel.iter_mut().zip(raw) {
                    *a = ACCEL_SCALE * f64::from(r);
                }
            }
            row[d.battery_channel.expect("battery_channel")] = f64::from(bytes[28]);
            for (i, &ch) in d.accel_channels.iter().enumerate() {
                row[ch] = self.accel[i];
            }
        }
        if bytes[31] == END_BYTE_ANALOG {
            for (i, &ch) in d.analog_channels.iter().enumerate() {
                row[ch] = f64::from(cast_16bit_to_int32(&bytes[25 + 2 * i..]));
            }
        }
        Some(row)
    }
}

// ── HTTP ────────────────────────────────────────────────────────────────────────

fn http(ip: &str, request_line: &str, body: Option<&str>, timeout: Duration) -> Result<String> {
    let addr: SocketAddr = format!("{ip}:80")
        .parse()
        .map_err(|e| Error::InvalidArguments(format!("ip address {ip}: {e}")))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| Error::BoardWrite(format!("{request_line}: {e}")))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let mut req = format!("{request_line} HTTP/1.0\r\nHost: {ip}:80\r\n");
    if let Some(body) = body {
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    } else {
        req.push_str("\r\n");
    }
    stream
        .write_all(req.as_bytes())
        .map_err(|e| Error::BoardWrite(format!("{request_line}: {e}")))?;
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response).into_owned();
    let status: u16 = text
        .strip_prefix("HTTP/")
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| Error::BoardWrite(format!("{request_line}: no HTTP response")))?;
    log::trace!("response data {text}");
    if status >= 300 {
        return Err(Error::BoardWrite(format!("{request_line}: HTTP {status}")));
    }
    Ok(text)
}

/// The body of `POST /tcp`, keys sorted as nlohmann::json writes them.
pub fn tcp_config_json(local_ip: &str, port: i32) -> String {
    format!(
        r#"{{"delimiter":true,"ip":"{local_ip}","latency":10000,"output":"raw","port":{port}}}"#
    )
}

/// The body of `POST /command`.
pub fn command_json(command: &str) -> String {
    let escaped: String = command
        .chars()
        .flat_map(|c| match c {
            '"' => "\\\"".chars().collect::<Vec<_>>(),
            '\\' => "\\\\".chars().collect(),
            '\n' => "\\n".chars().collect(),
            '\r' => "\\r".chars().collect(),
            '\t' => "\\t".chars().collect(),
            c if (c as u32) < 0x20 => format!("\\u{:04x}", c as u32).chars().collect(),
            c => vec![c],
        })
        .collect();
    format!(r#"{{"command":"{escaped}"}}"#)
}

/// The shield's address from an SSDP response, if it names one.
pub fn ssdp_location(response: &str) -> Option<String> {
    let at = response.find("LOCATION: http://")? + "LOCATION: http://".len();
    let rest = &response[at..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let ip = &rest[..end];
    // `[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+`
    let parts: Vec<&str> = ip.split('.').collect();
    (parts.len() >= 4 && parts[..4].iter().all(|p| !p.is_empty())).then(|| parts[..4].join("."))
}

/// SSDP discovery, falling back to direct mode's address.
fn find_wifi_shield() -> String {
    log::info!("trying to autodiscover wifi shield using SSDP");
    let found = (|| -> Option<String> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        socket.connect("239.255.255.250:1900").ok()?;
        let msearch = "M-SEARCH * HTTP/1.1\r\nHost: 239.255.255.250:1900\r\nMAN: ssdp:discover\r\n\
                       ST: urn:schemas-upnp-org:device:Basic:1\r\nMX: 3\r\n\r\n\r\n";
        socket.send(msearch.as_bytes()).ok()?;
        let mut buffer = [0u8; 250];
        let n = socket.recv(&mut buffer).ok()?;
        // Only a reply that fills the 250-byte buffer is read.
        if n != buffer.len() {
            log::error!("Recv res {n}");
            return None;
        }
        let end = buffer.iter().position(|&b| b == 0).unwrap_or(n);
        ssdp_location(&String::from_utf8_lossy(&buffer[..end]))
    })();
    let ip = found.unwrap_or_else(|| DIRECT_MODE_IP.to_owned());
    log::info!("use ip address {ip}");
    ip
}

/// The local address the route to `ip` leaves from.
fn local_ip_for(ip: &str) -> Result<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| Error::General(e.to_string()))?;
    socket
        .connect(format!("{ip}:80"))
        .map_err(|e| Error::General(format!("failed to get local ip addr: {e}")))?;
    Ok(socket
        .local_addr()
        .map_err(|e| Error::General(e.to_string()))?
        .ip())
}

// ── The board ─────────────────────────────────────────────────────────────────

/// An NTL WiFi board. `params.ip_port` (required) is the port this host
/// listens on for the board's data; `params.ip_address` is the board's
/// address (found by SSDP when empty); `params.timeout` (1–599 s) is the HTTP
/// timeout, 10 s by default.
pub struct NtlWifi {
    params: InputParams,
    buffers: Buffers,
    http_timeout: Duration,
    connection: Option<Arc<Mutex<TcpStream>>>,
    initialized: bool,
    keep_alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    sampling_rate: u32,
}

impl NtlWifi {
    pub fn new(params: InputParams) -> Self {
        Self {
            params,
            buffers: Buffers::new(descr::NTLWIFI),
            http_timeout: Duration::from_secs(10),
            connection: None,
            initialized: false,
            keep_alive: Arc::new(AtomicBool::new(false)),
            thread: None,
            sampling_rate: descr::NTLWIFI[0].1.sampling_rate,
        }
    }

    /// The default preset's sampling rate. NTL's rate does not follow `~N`
    /// commands (they apply to Cyton and Ganglion boards only).
    pub fn sampling_rate(&self) -> u32 {
        self.sampling_rate
    }

    fn send_config(&self, config: &str) -> Result<()> {
        if !self.initialized {
            return Err(Error::BoardNotReady("session is not prepared".into()));
        }
        let body = command_json(config);
        log::info!("command string {body}");
        http(
            &self.params.ip_address,
            "POST /command",
            Some(&body),
            self.http_timeout,
        )?;
        if self.keep_alive.load(Ordering::SeqCst) {
            log::warn!(
                "You are changing board params during streaming, it may lead to sync mismatch \
                 between data acquisition thread and device"
            );
        }
        log::warn!("If you change gain you may need to rescale EXG data");
        Ok(())
    }

    fn connect(&mut self) -> Result<TcpStream> {
        if self.params.ip_address.is_empty() {
            self.params.ip_address = find_wifi_shield();
        }
        if self.params.timeout > 0 && self.params.timeout < 600 {
            self.http_timeout = Duration::from_secs(self.params.timeout as u64);
        }
        log::info!("use {} as http timeout", self.http_timeout.as_secs());
        if self.params.ip_protocol == IP_PROTOCOL_UDP {
            return Err(Error::InvalidArguments("ip protocol should be tcp".into()));
        }
        if self.params.ip_port == 0 {
            return Err(Error::InvalidArguments("ip port is empty".into()));
        }
        let local_ip = local_ip_for(&self.params.ip_address)?;
        log::info!("local ip addr is {local_ip}");
        let port = u16::try_from(self.params.ip_port)
            .map_err(|_| Error::InvalidArguments(format!("ip port {}", self.params.ip_port)))?;
        let listener = TcpListener::bind((local_ip, port)).map_err(|e| {
            Error::General(format!(
                "failed to create server socket with addr {local_ip} and port {port}: {e}"
            ))
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|e| Error::General(e.to_string()))?;

        let ip = self.params.ip_address.clone();
        http(&ip, "GET /board", None, self.http_timeout)?;
        let body = tcp_config_json(&local_ip.to_string(), self.params.ip_port);
        log::info!("configuration string {body}");
        http(&ip, "POST /tcp", Some(&body), self.http_timeout)?;

        // The shield connects back; wait up to 10 × 300 ms.
        for i in 0..10 {
            log::trace!("waiting for accept {i}/10");
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
                    stream.set_write_timeout(Some(Duration::from_secs(3))).ok();
                    return Ok(stream);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(300))
                }
                Err(e) => return Err(Error::General(format!("error in accept: {e}"))),
            }
        }
        Err(Error::BoardNotReady(
            "failed to establish connection".into(),
        ))
    }
}

impl Board for NtlWifi {
    fn board_id(&self) -> i32 {
        descr::NTLWIFI_ID
    }

    fn buffers(&self) -> &Buffers {
        &self.buffers
    }

    fn is_prepared(&self) -> bool {
        self.initialized
    }

    fn prepare_session(&mut self) -> Result<()> {
        if self.initialized {
            log::info!("Session already prepared");
            return Ok(());
        }
        let stream = self.connect()?;
        self.connection = Some(Arc::new(Mutex::new(stream)));
        self.initialized = true;
        // Freeze the sampling rate, then load the default channel settings.
        for config in ["~4", "d"] {
            if let Err(e) = self.send_config(config) {
                self.initialized = false;
                self.connection = None;
                return Err(e);
            }
        }
        Ok(())
    }

    fn start_stream(&mut self, buffer_size: usize, streamer_params: &str) -> Result<()> {
        if self.keep_alive.load(Ordering::SeqCst) {
            return Err(Error::StreamAlreadyRunning);
        }
        let connection = Arc::clone(self.connection.as_ref().ok_or(Error::BoardNotCreated)?);
        self.buffers.prepare(buffer_size, streamer_params)?;
        http(
            &self.params.ip_address,
            "GET /stream/start",
            None,
            self.http_timeout,
        )?;

        self.keep_alive.store(true, Ordering::SeqCst);
        let keep_alive = Arc::clone(&self.keep_alive);
        let buffers = self.buffers.clone();
        let d = self.buffers.descr(Preset::Default).expect("default preset");
        self.thread = Some(std::thread::spawn(move || {
            let mut decoder = Decoder::new();
            // `recv_all_or_nothing`: whole packages only.
            let mut pending: Vec<u8> = Vec::new();
            let mut chunk = [0u8; PACKAGE_SIZE];
            while keep_alive.load(Ordering::SeqCst) {
                let n = match connection.lock().expect("connection lock").read(&mut chunk) {
                    Ok(0) => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Ok(n) => n,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue
                    }
                    Err(e) => {
                        log::warn!("recv failed: {e}");
                        continue;
                    }
                };
                pending.extend_from_slice(&chunk[..n]);
                while pending.len() >= PACKAGE_SIZE {
                    let package: Vec<u8> = pending.drain(..PACKAGE_SIZE).collect();
                    if let Some(mut row) = decoder.decode(&package, d) {
                        row[d.timestamp_channel] = timestamp();
                        buffers.push_package(&mut row, Preset::Default);
                    }
                }
            }
        }));
        Ok(())
    }

    fn stop_stream(&mut self) -> Result<()> {
        if !self.keep_alive.swap(false, Ordering::SeqCst) {
            return Err(Error::StreamThreadNotRunning);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        http(
            &self.params.ip_address,
            "GET /stream/stop",
            None,
            self.http_timeout,
        )?;
        Ok(())
    }

    fn release_session(&mut self) -> Result<()> {
        if self.initialized {
            if self.keep_alive.load(Ordering::SeqCst) {
                let _ = self.stop_stream();
            }
            self.buffers.free();
            self.initialized = false;
        }
        self.connection = None;
        Ok(())
    }

    /// Sends `config` to the board over HTTP; the board's answer is not
    /// returned.
    fn config_board(&mut self, config: &str) -> Result<String> {
        self.send_config(config)?;
        Ok(String::new())
    }
}

impl Drop for NtlWifi {
    fn drop(&mut self) {
        let _ = self.release_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(end: u8) -> Vec<u8> {
        let mut b = vec![0u8; PACKAGE_SIZE];
        b[0] = START_BYTE;
        b[1] = 42;
        b[2..5].copy_from_slice(&[0xFF, 0xFF, 0xFF]); // channel 1 = -1
        b[26..32].copy_from_slice(&[0x00, 0x10, 0x00, 0x20, 0x00, 0x30]);
        b[32] = end;
        b
    }

    #[test]
    fn standard_package() {
        let d = &descr::NTLWIFI[0].1;
        let mut dec = Decoder::new();
        let row = dec.decode(&package(END_BYTE_STANDARD), d).unwrap();
        assert_eq!(row[0], 42.0);
        assert_eq!(row[1], -eeg_scale());
        assert_eq!(row[12], 192.0);
        assert_eq!(&row[13..19], &[0.0, 16.0, 0.0, 32.0, 0.0, 48.0]);
        assert_eq!(
            &row[9..12],
            &[16.0 * ACCEL_SCALE, 32.0 * ACCEL_SCALE, 48.0 * ACCEL_SCALE]
        );
        assert_eq!(row[22], 32.0);
    }

    #[test]
    fn accel_is_carried_forward_when_x_is_zero() {
        let d = &descr::NTLWIFI[0].1;
        let mut dec = Decoder::new();
        dec.decode(&package(END_BYTE_STANDARD), d).unwrap();
        let mut zero = package(END_BYTE_STANDARD);
        zero[26..32].fill(0);
        let row = dec.decode(&zero, d).unwrap();
        assert_eq!(row[9], 16.0 * ACCEL_SCALE);
    }

    #[test]
    fn analog_package() {
        let d = &descr::NTLWIFI[0].1;
        let row = Decoder::new().decode(&package(END_BYTE_ANALOG), d).unwrap();
        assert_eq!(&row[19..22], &[16.0, 32.0, 48.0]);
        assert_eq!(row[9], 0.0);
    }

    #[test]
    fn bad_end_byte() {
        let d = &descr::NTLWIFI[0].1;
        assert!(Decoder::new().decode(&package(0xB0), d).is_none());
    }

    #[test]
    fn json_bodies_match_nlohmann() {
        assert_eq!(
            tcp_config_json("10.0.0.2", 3000),
            r#"{"delimiter":true,"ip":"10.0.0.2","latency":10000,"output":"raw","port":3000}"#
        );
        assert_eq!(command_json("~4"), r#"{"command":"~4"}"#);
        assert_eq!(command_json("x\"y"), r#"{"command":"x\"y"}"#);
    }

    #[test]
    fn ssdp() {
        let r = "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.1.17/description.xml\r\n";
        assert_eq!(ssdp_location(r).as_deref(), Some("192.168.1.17"));
        assert_eq!(ssdp_location("nothing"), None);
    }
}
