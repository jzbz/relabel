//! USB Serial and Classic Bluetooth (SPP / RFCOMM) byte pipe.
//!
//! Pure MIT with zero external serial crates: POSIX `termios` via `libc` on
//! Linux and macOS (115200 8N1 raw mode) and Win32 `kernel32` FFI on Windows.
//! Avoids bringing `serialport` (MPL-2.0) into the dependency graph while
//! speaking the exact same [`Transport`] trait as BLE and the mock transport.
//!
//! # Pacing
//!
//! Unlike BLE, USB serial needs zero artificial delay between writes
//! (`default_pace() == Duration::ZERO`), and at least one NIIMBOT model is
//! reported to misbehave over USB if artificial inter-write delays are added.

use crate::error::TransportError;
use crate::transport::{READER_CHANNEL_CAPACITY, Transport, TransportKind};
use async_trait::async_trait;
use std::time::Duration;
use tokio::sync::mpsc;

/// A detected serial port (USB CDC/serial adapter or paired Classic Bluetooth SPP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialPortInfo {
    /// Device path or port name passed to [`SerialTransport::open`], e.g.
    /// `/dev/ttyUSB0`, `/dev/cu.usbserial-10`, or `COM4`.
    pub path: String,
    /// Human-readable description for the CLI and Devices pane.
    pub label: String,
}

/// Enumerate likely USB serial and Classic Bluetooth serial ports on this host.
pub fn list_ports() -> Vec<SerialPortInfo> {
    platform::list_ports()
}

/// A live serial port connection configured at 115200 baud, 8N1, raw mode.
pub struct SerialTransport {
    inner: platform::Port,
    reader: Option<mpsc::Receiver<Vec<u8>>>,
    pace: Duration,
}

impl SerialTransport {
    /// Open `path` at 115200 baud, 8N1, raw mode, and start draining inbound bytes.
    pub fn open(path: &str) -> Result<SerialTransport, TransportError> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(TransportError::Connect("serial port path is empty".into()));
        }
        let (tx, rx) = mpsc::channel(READER_CHANNEL_CAPACITY);
        let inner = platform::Port::open(trimmed, tx)?;
        Ok(SerialTransport {
            inner,
            reader: Some(rx),
            pace: Duration::ZERO,
        })
    }

    pub fn set_pace(&mut self, pace: Duration) {
        self.pace = pace;
    }
}

#[async_trait]
impl Transport for SerialTransport {
    async fn write(&mut self, buf: &[u8]) -> Result<(), TransportError> {
        if buf.len() > self.max_write() {
            return Err(TransportError::FrameTooLarge {
                frame: buf.len(),
                max: self.max_write(),
            });
        }
        self.inner.write_all(buf).await
    }

    fn take_reader(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.reader.take()
    }

    fn max_write(&self) -> usize {
        // Large enough for every documented frame (even a 1229-dot 300-dpi row
        // is ~167 bytes) while remaining cleanly bounded.
        1024
    }

    fn default_pace(&self) -> Duration {
        self.pace
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Serial
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        self.inner.close().await;
        Ok(())
    }
}

#[cfg(unix)]
mod platform {
    use super::SerialPortInfo;
    use crate::error::TransportError;
    use std::ffi::CString;
    use std::fs;
    use std::io;
    use std::os::unix::io::RawFd;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use tokio::sync::mpsc;

    struct SharedFd {
        fd: RawFd,
        closed: AtomicBool,
    }

    impl SharedFd {
        fn raw(&self) -> Option<RawFd> {
            if self.closed.load(Ordering::Acquire) {
                None
            } else {
                Some(self.fd)
            }
        }

        fn mark_closed(&self) {
            if !self.closed.swap(true, Ordering::AcqRel) {
                // SAFETY: `self.fd` was opened by `libc::open` and is closed at most once.
                unsafe {
                    libc::close(self.fd);
                }
            }
        }
    }

    impl Drop for SharedFd {
        fn drop(&mut self) {
            self.mark_closed();
        }
    }

    pub struct Port {
        fd: Arc<SharedFd>,
        stop: Arc<AtomicBool>,
        reader_thread: Option<JoinHandle<()>>,
    }

    impl Port {
        pub fn open(path: &str, tx: mpsc::Sender<Vec<u8>>) -> Result<Port, TransportError> {
            let c_path = CString::new(path)
                .map_err(|_| TransportError::Connect("serial path contains NUL byte".into()))?;
            // SAFETY: `c_path` is a valid NUL-terminated string.
            let fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                let hint = if err.kind() == io::ErrorKind::PermissionDenied {
                    " (on Linux, check dialout/uucp group membership)"
                } else {
                    ""
                };
                return Err(TransportError::Connect(format!(
                    "opening {path}: {err}{hint}"
                )));
            }

            // Refuse regular files, directories, FIFOs, etc.: only char devices (ttys/ptys).
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0
                || (st.st_mode & libc::S_IFMT) != libc::S_IFCHR
            {
                unsafe { libc::close(fd) };
                return Err(TransportError::Connect(format!(
                    "{path} is not a serial character device"
                )));
            }

            if let Err(e) = configure_termios(fd) {
                unsafe { libc::close(fd) };
                return Err(TransportError::Connect(format!(
                    "configuring {path} (115200 8N1): {e}"
                )));
            }

            let shared = Arc::new(SharedFd {
                fd,
                closed: AtomicBool::new(false),
            });
            let stop = Arc::new(AtomicBool::new(false));
            let reader_fd = Arc::clone(&shared);
            let reader_stop = Arc::clone(&stop);

            let reader_thread = std::thread::Builder::new()
                .name("relabel-serial-rx".into())
                .spawn(move || read_loop(reader_fd, reader_stop, tx))
                .map_err(|e| TransportError::Connect(format!("starting serial reader: {e}")))?;

            Ok(Port {
                fd: shared,
                stop,
                reader_thread: Some(reader_thread),
            })
        }

        pub async fn write_all(&mut self, buf: &[u8]) -> Result<(), TransportError> {
            let fd = Arc::clone(&self.fd);
            let data = buf.to_vec();
            tokio::task::spawn_blocking(move || write_blocking(&fd, &data))
                .await
                .map_err(|e| TransportError::Write(e.to_string()))?
        }

        pub async fn close(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.reader_thread.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                })
                .await;
            }
            self.fd.mark_closed();
        }
    }

    impl Drop for Port {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.reader_thread.take() {
                let _ = handle.join();
            }
            self.fd.mark_closed();
        }
    }

    fn configure_termios(fd: RawFd) -> io::Result<()> {
        // SAFETY: zeroed termios struct populated by tcgetattr on a valid tty fd.
        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut tio) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: valid mutable reference to initialized termios.
        unsafe {
            libc::cfmakeraw(&mut tio);
            if libc::cfsetispeed(&mut tio, libc::B115200) != 0
                || libc::cfsetospeed(&mut tio, libc::B115200) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        tio.c_cflag &= !(libc::CSIZE | libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
        tio.c_cflag |= libc::CS8 | libc::CREAD | libc::CLOCAL;
        tio.c_cc[libc::VMIN] = 0;
        tio.c_cc[libc::VTIME] = 1;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &tio) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = unsafe { libc::tcflush(fd, libc::TCIOFLUSH) };
        Ok(())
    }

    fn write_blocking(fd_ref: &SharedFd, data: &[u8]) -> Result<(), TransportError> {
        let mut offset = 0;
        while offset < data.len() {
            let Some(fd) = fd_ref.raw() else {
                return Err(TransportError::Disconnected);
            };
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 2_000) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(TransportError::Write(err.to_string()));
            }
            if ready == 0 {
                return Err(TransportError::Write("serial write timed out".into()));
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Err(TransportError::Disconnected);
            }
            let slice = &data[offset..];
            let written =
                unsafe { libc::write(fd, slice.as_ptr().cast::<libc::c_void>(), slice.len()) };
            if written < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted
                    || err.kind() == io::ErrorKind::WouldBlock
                {
                    continue;
                }
                return Err(TransportError::Write(err.to_string()));
            }
            if written == 0 {
                return Err(TransportError::Disconnected);
            }
            offset += written as usize;
        }
        Ok(())
    }

    fn read_loop(fd_ref: Arc<SharedFd>, stop: Arc<AtomicBool>, tx: mpsc::Sender<Vec<u8>>) {
        let mut buf = [0u8; 1024];
        while !stop.load(Ordering::Acquire) {
            let Some(fd) = fd_ref.raw() else {
                break;
            };
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 50) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 {
                continue;
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                && (pfd.revents & libc::POLLIN) == 0
            {
                break;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted
                    || err.kind() == io::ErrorKind::WouldBlock
                {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            match tx.try_send(buf[..n as usize].to_vec()) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub fn list_ports() -> Vec<SerialPortInfo> {
        let mut found = Vec::new();
        let Ok(entries) = fs::read_dir("/dev") else {
            return found;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = if name.starts_with("ttyUSB") || name.starts_with("ttyACM") {
                Some("USB serial")
            } else if name.starts_with("rfcomm") {
                Some("Bluetooth Classic serial")
            } else {
                None
            };
            let Some(kind) = kind else {
                continue;
            };
            let path = format!("/dev/{name}");
            let product = read_sysfs_product(&name);
            let label = match product {
                Some(prod) => format!("{path} ({prod} — {kind})"),
                None => format!("{path} ({kind})"),
            };
            found.push(SerialPortInfo { path, label });
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found
    }

    #[cfg(target_os = "linux")]
    fn read_sysfs_product(tty_name: &str) -> Option<String> {
        let dev = std::path::Path::new("/sys/class/tty")
            .join(tty_name)
            .join("device");
        for rel in ["../product", "../../product", "interface"] {
            if let Ok(text) = fs::read_to_string(dev.join(rel)) {
                let clean = text.trim();
                if !clean.is_empty() {
                    return Some(clean.to_owned());
                }
            }
        }
        None
    }

    #[cfg(target_os = "macos")]
    pub fn list_ports() -> Vec<SerialPortInfo> {
        let mut found = Vec::new();
        let Ok(entries) = fs::read_dir("/dev") else {
            return found;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("cu.") || name == "cu.debug-console" {
                continue;
            }
            let path = format!("/dev/{name}");
            let label = format!("{path} (USB / Bluetooth serial)");
            found.push(SerialPortInfo { path, label });
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found
    }

    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    pub fn list_ports() -> Vec<SerialPortInfo> {
        let _ = fs::metadata("/dev");
        Vec::new()
    }
}

#[cfg(windows)]
mod platform {
    use super::SerialPortInfo;
    use crate::error::TransportError;
    use std::ffi::{OsStr, c_void};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use tokio::sync::mpsc;

    type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const NOPARITY: u8 = 0;
    const ONESTOPBIT: u8 = 0;
    const PURGE_RXCLEAR: u32 = 0x0008;
    const PURGE_TXCLEAR: u32 = 0x0004;

    #[repr(C)]
    struct Dcb {
        dcb_length: u32,
        baud_rate: u32,
        flags: u32,
        w_reserved: u16,
        xon_lim: u16,
        xoff_lim: u16,
        byte_size: u8,
        parity: u8,
        stop_bits: u8,
        xon_char: i8,
        xoff_char: i8,
        error_char: i8,
        eof_char: i8,
        evt_char: i8,
        w_reserved1: u16,
    }

    #[repr(C)]
    struct CommTimeouts {
        read_interval_timeout: u32,
        read_total_timeout_multiplier: u32,
        read_total_timeout_constant: u32,
        write_total_timeout_multiplier: u32,
        write_total_timeout_constant: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *const c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: Handle,
        ) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetCommState(handle: Handle, dcb: *mut Dcb) -> i32;
        fn SetCommState(handle: Handle, dcb: *const Dcb) -> i32;
        fn SetCommTimeouts(handle: Handle, timeouts: *const CommTimeouts) -> i32;
        fn PurgeComm(handle: Handle, flags: u32) -> i32;
        fn ReadFile(
            handle: Handle,
            buffer: *mut u8,
            bytes_to_read: u32,
            bytes_read: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn WriteFile(
            handle: Handle,
            buffer: *const u8,
            bytes_to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn QueryDosDeviceW(device_name: *const u16, target_path: *mut u16, max: u32) -> u32;
    }

    struct SharedHandle {
        raw: Handle,
        closed: AtomicBool,
    }

    // SAFETY: Win32 serial handles are safe to transfer across threads; access
    // is coordinated via `closed` and shutdown joins the reader before closing.
    unsafe impl Send for SharedHandle {}
    unsafe impl Sync for SharedHandle {}

    impl SharedHandle {
        fn raw(&self) -> Option<Handle> {
            if self.closed.load(Ordering::Acquire) {
                None
            } else {
                Some(self.raw)
            }
        }

        fn mark_closed(&self) {
            if !self.closed.swap(true, Ordering::AcqRel) {
                unsafe {
                    CloseHandle(self.raw);
                }
            }
        }
    }

    impl Drop for SharedHandle {
        fn drop(&mut self) {
            self.mark_closed();
        }
    }

    pub struct Port {
        handle: Arc<SharedHandle>,
        stop: Arc<AtomicBool>,
        reader_thread: Option<JoinHandle<()>>,
    }

    impl Port {
        pub fn open(path: &str, tx: mpsc::Sender<Vec<u8>>) -> Result<Port, TransportError> {
            let win_path = if path.starts_with(r"\\.\") {
                path.to_owned()
            } else {
                format!(r"\\.\{path}")
            };
            let wide: Vec<u16> = OsStr::new(&win_path)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    0,
                    ptr::null_mut(),
                )
            };
            if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                let err = io::Error::last_os_error();
                return Err(TransportError::Connect(format!("opening {path}: {err}")));
            }

            let mut dcb: Dcb = unsafe { std::mem::zeroed() };
            dcb.dcb_length = std::mem::size_of::<Dcb>() as u32;
            if unsafe { GetCommState(raw, &mut dcb) } == 0 {
                let err = io::Error::last_os_error();
                unsafe { CloseHandle(raw) };
                return Err(TransportError::Connect(format!(
                    "reading serial state for {path}: {err}"
                )));
            }
            dcb.baud_rate = 115_200;
            dcb.byte_size = 8;
            dcb.parity = NOPARITY;
            dcb.stop_bits = ONESTOPBIT;
            // fBinary = 1, no parity check, no hardware/software flow control.
            dcb.flags = 1;
            if unsafe { SetCommState(raw, &dcb) } == 0 {
                let err = io::Error::last_os_error();
                unsafe { CloseHandle(raw) };
                return Err(TransportError::Connect(format!(
                    "configuring {path} (115200 8N1): {err}"
                )));
            }

            let timeouts = CommTimeouts {
                read_interval_timeout: u32::MAX,
                read_total_timeout_multiplier: u32::MAX,
                read_total_timeout_constant: 25,
                write_total_timeout_multiplier: 0,
                write_total_timeout_constant: 2_000,
            };
            if unsafe { SetCommTimeouts(raw, &timeouts) } == 0 {
                let err = io::Error::last_os_error();
                unsafe { CloseHandle(raw) };
                return Err(TransportError::Connect(format!(
                    "setting timeouts for {path}: {err}"
                )));
            }
            let _ = unsafe { PurgeComm(raw, PURGE_RXCLEAR | PURGE_TXCLEAR) };

            let shared = Arc::new(SharedHandle {
                raw,
                closed: AtomicBool::new(false),
            });
            let stop = Arc::new(AtomicBool::new(false));
            let reader_handle = Arc::clone(&shared);
            let reader_stop = Arc::clone(&stop);

            let reader_thread = std::thread::Builder::new()
                .name("relabel-serial-rx".into())
                .spawn(move || read_loop(reader_handle, reader_stop, tx))
                .map_err(|e| TransportError::Connect(format!("starting serial reader: {e}")))?;

            Ok(Port {
                handle: shared,
                stop,
                reader_thread: Some(reader_thread),
            })
        }

        pub async fn write_all(&mut self, buf: &[u8]) -> Result<(), TransportError> {
            let handle = Arc::clone(&self.handle);
            let data = buf.to_vec();
            tokio::task::spawn_blocking(move || {
                let Some(raw) = handle.raw() else {
                    return Err(TransportError::Disconnected);
                };
                let mut offset = 0;
                while offset < data.len() {
                    let slice = &data[offset..];
                    let mut written = 0u32;
                    let ok = unsafe {
                        WriteFile(
                            raw,
                            slice.as_ptr(),
                            slice.len() as u32,
                            &mut written,
                            ptr::null_mut(),
                        )
                    };
                    if ok == 0 {
                        return Err(TransportError::Write(
                            io::Error::last_os_error().to_string(),
                        ));
                    }
                    if written == 0 {
                        return Err(TransportError::Write("serial write timed out".into()));
                    }
                    offset += written as usize;
                }
                Ok(())
            })
            .await
            .map_err(|e| TransportError::Write(e.to_string()))?
        }

        pub async fn close(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.reader_thread.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                })
                .await;
            }
            self.handle.mark_closed();
        }
    }

    impl Drop for Port {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.reader_thread.take() {
                let _ = handle.join();
            }
            self.handle.mark_closed();
        }
    }

    fn read_loop(handle: Arc<SharedHandle>, stop: Arc<AtomicBool>, tx: mpsc::Sender<Vec<u8>>) {
        let mut buf = [0u8; 1024];
        while !stop.load(Ordering::Acquire) {
            let Some(raw) = handle.raw() else {
                break;
            };
            let mut got = 0u32;
            let ok = unsafe {
                ReadFile(
                    raw,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut got,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                break;
            }
            if got == 0 {
                continue;
            }
            match tx.try_send(buf[..got as usize].to_vec()) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    }

    pub fn list_ports() -> Vec<SerialPortInfo> {
        let mut cap = 65_536usize;
        let mut buf = vec![0u16; cap];
        let len = loop {
            let n = unsafe { QueryDosDeviceW(ptr::null(), buf.as_mut_ptr(), buf.len() as u32) };
            if n != 0 {
                break n as usize;
            }
            if io::Error::last_os_error().raw_os_error() == Some(122) && cap < 1_048_576 {
                cap *= 2;
                buf.resize(cap, 0);
            } else {
                return Vec::new();
            }
        };
        let mut ports: Vec<(u32, SerialPortInfo)> = Vec::new();
        for part in buf[..len].split(|&c| c == 0) {
            if part.is_empty() {
                continue;
            }
            let name = String::from_utf16_lossy(part);
            if let Some(rest) = name.strip_prefix("COM")
                && let Ok(num) = rest.parse::<u32>()
            {
                ports.push((
                    num,
                    SerialPortInfo {
                        path: name.clone(),
                        label: format!("{name} (USB / Bluetooth serial)"),
                    },
                ));
            }
        }
        ports.sort_by_key(|(n, _)| *n);
        ports.into_iter().map(|(_, info)| info).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_rejects_empty_and_regular_files() {
        assert!(SerialTransport::open("").is_err());
        let tmp = std::env::temp_dir().join(format!("relabel-serial-reg-{}", std::process::id()));
        let _ = std::fs::write(&tmp, b"not a tty");
        assert!(SerialTransport::open(tmp.to_str().unwrap()).is_err());
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_unix_pty_runs_handshake_and_print_job_end_to_end() {
        use crate::job::{PrintOptions, Timeouts, print};
        use crate::printer::handshake;
        use crate::session::Session;
        use crate::transport::mock::d110_m_quick;
        use relabel_proto::{Accumulator, BitPlane, Event, HeadSpec, PrintDirection, encode_page};
        use std::ffi::CStr;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        // Allocate a real POSIX PTY pair (master = simulated printer, slave = SerialTransport).
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master >= 0, "posix_openpt failed");
        assert_eq!(unsafe { libc::grantpt(master) }, 0, "grantpt failed");
        assert_eq!(unsafe { libc::unlockpt(master) }, 0, "unlockpt failed");
        let name_ptr = unsafe { libc::ptsname(master) };
        assert!(!name_ptr.is_null(), "ptsname failed");
        let slave_path = unsafe { CStr::from_ptr(name_ptr) }
            .to_string_lossy()
            .into_owned();

        // Put the master side in raw mode too so PTY line discipline never mangles binary frames.
        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(master, &mut tio) }, 0);
        unsafe { libc::cfmakeraw(&mut tio) };
        assert_eq!(unsafe { libc::tcsetattr(master, libc::TCSANOW, &tio) }, 0);

        let done = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done);
        let server = std::thread::spawn(move || {
            let mut responder = d110_m_quick();
            let mut acc = Accumulator::new();
            let mut buf = [0u8; 512];
            while !done_bg.load(Ordering::Acquire) {
                let mut pfd = libc::pollfd {
                    fd: master,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut pfd, 1, 25) };
                if ready <= 0 {
                    continue;
                }
                let n = unsafe {
                    libc::read(master, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                };
                if n <= 0 {
                    break;
                }
                acc.push(&buf[..n as usize]);
                while let Some(ev) = acc.pop() {
                    let Event::Frame(req) = ev else {
                        continue;
                    };
                    for reply in responder(&req) {
                        if let Ok(encoded) = reply.encode() {
                            let mut off = 0;
                            while off < encoded.len() {
                                let w = unsafe {
                                    libc::write(
                                        master,
                                        encoded[off..].as_ptr().cast::<libc::c_void>(),
                                        encoded.len() - off,
                                    )
                                };
                                if w <= 0 {
                                    break;
                                }
                                off += w as usize;
                            }
                        }
                    }
                }
            }
            unsafe { libc::close(master) };
        });

        let transport = SerialTransport::open(&slave_path).expect("open PTY slave");
        assert_eq!(transport.kind(), TransportKind::Serial);
        assert_eq!(transport.default_pace(), Duration::ZERO);
        let session = Session::start(Box::new(transport));

        let id = handshake(&session, &Timeouts::default())
            .await
            .expect("handshake over PTY");
        assert_eq!(id.model_id, Some(2320));
        assert_eq!(id.name(), "D110_M");
        assert_eq!(id.serial.as_deref(), Some("GB28010920"));

        let mut plane = BitPlane::new(96, 24);
        for x in 10..86 {
            plane.set(x, 12, true);
        }
        let page = encode_page(&plane, &HeadSpec::new(96, PrintDirection::Left)).unwrap();
        let opts = PrintOptions::for_identity(&id, None);
        print(&session, id.flow(), &[page], &opts, |_| {})
            .await
            .expect("print job over PTY");

        session.close().await;
        done.store(true, Ordering::Release);
        server.join().unwrap();
    }
}
