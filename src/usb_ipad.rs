// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
//! Local iPad USB transport. `DriverKit` owns endpoints; Rust owns UART policy.
//! `IOConnect` calls run on a bounded read pump or a blocking worker, never on
//! the Swift main actor. No detached write is retried after a disconnect.

use crate::config::PortConfig;
use crate::serial_params::{FlowControl, Parity};
use crate::usb_protocol::{Chip, Control, ch34x_break, ch34x_break_read, ftdi_break};
use std::io::{self, BufRead, Error, ErrorKind};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

// Keep both directions inline in IOConnectCallMethod. This is a whole
// number of max-size packets for every supported bulk endpoint.
const MAX_IO: usize = 1024;
const PREFIX: &str = "usb-";

pub fn is_usb(name: &str) -> bool {
    name.starts_with(PREFIX)
}

#[cfg(test)]
#[path = "usb_fixture.rs"]
mod client;

#[cfg(not(test))]
#[allow(unsafe_code)]
mod client {
    use super::{Error, ErrorKind, MAX_IO, io};
    unsafe extern "C" {
        fn ds_usb_iterator(iterator: *mut u32) -> i32;
        fn ds_usb_next(iterator: u32, handle: *mut u32, info: *mut u64, serial: *mut u8) -> i32;
        fn ds_usb_release(iterator: u32);
        fn ds_usb_close(connection: u32);
        fn ds_usb_call(
            connection: u32,
            selector: u32,
            params: *const u64,
            input: *const u8,
            input_len: usize,
            output: *mut u8,
            output_len: *mut usize,
        ) -> i32;
    }

    fn result(status: i32) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(Error::other(format!(
                "USB driver error {status:#010x}. Check the adapter and enable devserial in Settings > General > Drivers."
            )))
        }
    }

    struct Services(u32);
    impl Drop for Services {
        fn drop(&mut self) {
            // SAFETY: this iterator is owned exclusively by Services.
            unsafe { ds_usb_release(self.0) }
        }
    }

    pub(super) struct Connection(u32);
    impl Drop for Connection {
        fn drop(&mut self) {
            // SAFETY: the unique owner closes only after the last borrow.
            unsafe { ds_usb_close(self.0) }
        }
    }

    impl Connection {
        pub(super) fn call(
            &self,
            selector: u32,
            params: Option<&[u64; 5]>,
            input: &[u8],
            output: &mut [u8],
        ) -> io::Result<usize> {
            if input.len() > MAX_IO || output.len() > MAX_IO {
                return Err(ErrorKind::InvalidInput.into());
            }
            let mut size = output.len();
            // SAFETY: parameters, if present, contain exactly five scalars.
            // Buffers live through this synchronous call, with explicit sizes.
            result(unsafe {
                ds_usb_call(
                    self.0,
                    selector,
                    params.map_or(std::ptr::null(), |p| p.as_ptr()),
                    input.as_ptr(),
                    input.len(),
                    output.as_mut_ptr(),
                    &raw mut size,
                )
            })?;
            if size > output.len() {
                return Err(ErrorKind::InvalidData.into());
            }
            Ok(size)
        }
    }

    pub(super) fn enumerate(mut visit: impl FnMut(Connection, [u64; 5], &[u8])) -> io::Result<()> {
        let mut raw = 0;
        // SAFETY: the C function initializes a single iterator handle.
        result(unsafe { ds_usb_iterator(&raw mut raw) })?;
        if raw == 0 {
            return Ok(());
        }
        let services = Services(raw);
        let mut last_error = None;
        loop {
            let mut handle = 0;
            let mut info = [0; 5];
            let mut serial = [0; 128];
            // SAFETY: these buffers match the fixed 5-scalar and 128-byte ABI.
            let status = unsafe {
                ds_usb_next(
                    services.0,
                    &raw mut handle,
                    info.as_mut_ptr(),
                    serial.as_mut_ptr(),
                )
            };
            if let Err(e) = result(status) {
                last_error = Some(e);
                continue;
            }
            if handle == 0 {
                break;
            }
            visit(
                Connection(handle),
                info,
                serial.split(|&v| v == 0).next().unwrap_or_default(),
            );
        }
        last_error.map_or(Ok(()), Err)
    }
}

struct Device {
    name: String,
    handle: client::Connection,
    chip: Chip,
    interface: u8,
    packet: usize,
    signals: Mutex<(bool, bool)>,
    line_code: Mutex<Option<u16>>,
}
fn devices() -> io::Result<Vec<Device>> {
    let mut found = Vec::new();
    let status = client::enumerate(|handle, [vid, pid, interface, packet, id], serial| {
        let (chip, label) = match (vid, pid) {
            (0x10c4, 0xea60) => (Chip::Cp210x, "CP210x"),
            (0x1a86, 0x7523 | 0x5523) => (Chip::Ch34x, "CH34x"),
            (0x0403, 0x6001 | 0x6015) => (Chip::Ftdi, "FTDI"),
            (0x2e8a, 0x000a) => (Chip::Cdc, "Pico-CDC"),
            _ => return,
        };
        let (Ok(interface), Ok(packet)) = (u8::try_from(interface), usize::try_from(packet)) else {
            return;
        };
        if interface != 0 || !matches!(packet, 8 | 16 | 32 | 64 | 512 | 1024) {
            return;
        }
        let key = if !serial.is_empty()
            && !matches!(serial, b"0001" | b"0000" | b"12345678")
            && serial.len() <= 64
            && serial
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            format!("sn-{}", String::from_utf8_lossy(serial))
        } else {
            format!("attachment-{id:x}")
        };
        found.push(Device {
            name: format!("{PREFIX}{label}-{vid:04x}-{pid:04x}-{key}"),
            handle,
            chip,
            interface,
            packet,
            signals: Mutex::new((false, false)),
            line_code: Mutex::new(None),
        });
    });
    status?;
    found.sort_by(|a, b| a.name.cmp(&b.name));
    if found.windows(2).any(|p| p[0].name == p[1].name) {
        return Err(Error::other(
            "Duplicate USB serial numbers. Connect one adapter at a time.",
        ));
    }
    Ok(found)
}

pub fn discover() -> io::Result<Vec<String>> {
    devices().map(|all| all.into_iter().map(|d| d.name).collect())
}
#[cfg(test)]
fn ports() -> Vec<String> {
    discover().unwrap_or_default()
}

impl Device {
    fn controls(&self, commands: Vec<Control>) -> io::Result<()> {
        for c in commands {
            self.control(&c)?;
        }
        Ok(())
    }
    fn control(&self, c: &Control) -> io::Result<Vec<u8>> {
        let fields = [
            u64::from(c.kind),
            u64::from(c.request),
            u64::from(c.value),
            u64::from(c.index),
            u64::from(c.read_len),
        ];
        let mut reply = vec![0; usize::from(c.read_len)];
        if self.handle.call(1, Some(&fields), &c.data, &mut reply)? != reply.len() {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        Ok(reply)
    }
    fn configure(&self, c: &PortConfig) -> io::Result<()> {
        let parity = match c.parity {
            Parity::None => 0,
            Parity::Odd => 1,
            Parity::Even => 2,
        };
        let flow = match c.flow_control {
            FlowControl::None => 0,
            FlowControl::Hardware => 1,
            FlowControl::Software => 2,
        };
        let ops = self
            .chip
            .setup(
                self.interface,
                c.baudrate,
                c.data_bits.get(),
                parity,
                c.stop_bits.get(),
                flow,
            )
            .map_err(Error::other)?;
        let mut line = self
            .line_code
            .lock()
            .map_err(|_| Error::other("USB configuration unavailable"))?;
        let ftdi_code = ops
            .iter()
            .find(|c| c.kind == 0x40 && c.request == 4)
            .map(|c| c.value);
        self.controls(ops)?;
        if line.is_some() && self.chip == Chip::Ch34x {
            let state = self
                .signals
                .lock()
                .map_err(|_| Error::other("USB control state unavailable"))?;
            self.controls(self.chip.signals(self.interface, state.0, state.1))?;
        }
        *line = Some(ftdi_code.unwrap_or_default());
        drop(line);
        Ok(())
    }
    fn lines(&self, dtr: Option<bool>, rts: Option<bool>) -> io::Result<()> {
        let mut state = self
            .signals
            .lock()
            .map_err(|_| Error::other("USB control state unavailable"))?;
        let next = (dtr.unwrap_or(state.0), rts.unwrap_or(state.1));
        self.controls(self.chip.signals(self.interface, next.0, next.1))?;
        *state = next;
        drop(state);
        Ok(())
    }
}

struct Input {
    rx: tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    pending: std::io::Cursor<Vec<u8>>,
}
#[derive(Clone)]
pub struct Port {
    device: Arc<Device>,
    input: Arc<Mutex<Input>>,
}

impl Port {
    pub fn open(name: &str, config: &PortConfig) -> io::Result<Self> {
        let device = Arc::new(devices()?.into_iter().find(|d| d.name == name).ok_or_else(
            || {
                Error::new(
                    ErrorKind::NotFound,
                    "USB adapter unavailable. Reattach it or select the new attachment.",
                )
            },
        )?);
        device.configure(config)?;
        // The Pico SDK checks DTR before reporting its console connected.
        if device.chip == Chip::Cdc {
            device.lines(Some(true), Some(false))?;
        }
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let weak = Arc::downgrade(&device);
        std::thread::Builder::new()
            .name("devserial-usb".into())
            .spawn(move || {
                let mut buf = [0; MAX_IO];
                while let Some(dev) = weak.upgrade() {
                    let read = dev
                        .handle
                        .call(2, None, &[], &mut buf)
                        .and_then(|n| dev.chip.decode(dev.packet, &buf[..n]).map_err(Error::other));
                    drop(dev);
                    if matches!(&read,Ok(bytes) if bytes.is_empty()) {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    let failed = read.is_err();
                    if tx.blocking_send(read).is_err() || failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            device,
            input: Arc::new(Mutex::new(Input {
                rx,
                pending: std::io::Cursor::default(),
            })),
        })
    }
    pub fn reconfigure(&self, c: &PortConfig) -> io::Result<()> {
        self.device.configure(c)
    }
    pub fn set_dtr(&self, v: bool) -> io::Result<()> {
        self.device.lines(Some(v), None)
    }
    pub fn set_rts(&self, v: bool) -> io::Result<()> {
        self.device.lines(None, Some(v))
    }
    pub fn send_break(&self, ms: u64) -> io::Result<()> {
        let d = &self.device;
        if !(1..=60_000).contains(&ms) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let line = d
            .line_code
            .lock()
            .map_err(|_| Error::other("USB configuration unavailable"))?;
        let (start, stop) = match d.chip {
            Chip::Ftdi => {
                let code = line.ok_or(ErrorKind::NotConnected)?;
                (
                    vec![ftdi_break(code, d.interface, true)],
                    vec![ftdi_break(code, d.interface, false)],
                )
            }
            Chip::Ch34x => {
                let registers: [u8; 2] = d
                    .control(&ch34x_break_read())?
                    .try_into()
                    .map_err(|_| ErrorKind::UnexpectedEof)?;
                (
                    vec![ch34x_break(registers, true)],
                    vec![ch34x_break(registers, false)],
                )
            }
            Chip::Cp210x | Chip::Cdc => (
                d.chip.send_break(d.interface, true).map_err(Error::other)?,
                d.chip
                    .send_break(d.interface, false)
                    .map_err(Error::other)?,
            ),
        };
        d.controls(start)?;
        std::thread::sleep(Duration::from_millis(ms));
        let result = d.controls(stop);
        drop(line);
        result
    }
}
impl AsyncRead for Port {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let mut input = self
            .input
            .lock()
            .map_err(|_| Error::other("USB read unavailable"))?;
        if input.pending.fill_buf()?.is_empty() {
            let bytes =
                std::task::ready!(input.rx.poll_recv(cx)).ok_or(ErrorKind::NotConnected)??;
            input.pending = std::io::Cursor::new(bytes);
        }
        let bytes = input.pending.fill_buf()?;
        let size = buf.remaining().min(bytes.len());
        buf.put_slice(&bytes[..size]);
        input.pending.consume(size);
        drop(input);
        Poll::Ready(Ok(()))
    }
}
impl AsyncWrite for Port {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // A cancelled write must never be reported as completion of a different
        // buffer. Perform one bounded USB transaction per poll, without a
        // detached write future. Let Tokio hand off the scheduler if available.
        let bytes = &buf[..buf.len().min(MAX_IO)];
        let write = || {
            self.device
                .handle
                .call(3, None, bytes, &mut [])
                .map(|_| bytes.len())
        };
        let result = if tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(write)
        } else {
            write()
        };
        Poll::Ready(result)
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}
