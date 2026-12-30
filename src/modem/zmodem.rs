// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! ZMODEM protocol implementation (Streaming with 32-bit CRC and ZDLE escaping).

use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{MAX_RECEIVE_BYTES, MAX_RETRIES, check_receive_growth, crc16_ccitt, crc32};

/// Maximum decoded bytes in one peer-controlled ZMODEM subpacket.
const MAX_DATA_SUBPACKET_BYTES: usize = 64 * 1024;
/// File metadata contains only a name and size; keep it far below payload size.
const MAX_FILE_INFO_BYTES: usize = 16 * 1024;

// ZMODEM Constants
const ZPAD: u8 = 0x2A; // '*'
const ZDLE: u8 = 0x18; // Ctrl-X / CAN
const ZBIN: u8 = 0x41; // 'A' - Binary header with 16-bit CRC
const ZHEX: u8 = 0x42; // 'B' - Hex header with 16-bit CRC
const ZBIN32: u8 = 0x43; // 'C' - Binary header with 32-bit CRC

// Frame types
const ZRQINIT: u8 = 0;
const ZRINIT: u8 = 1;
const ZFILE: u8 = 4;
const ZFIN: u8 = 8;
const ZRPOS: u8 = 9;
const ZDATA: u8 = 10;
const ZEOF: u8 = 11;

// Subpacket frame ends
const ZCRCE: u8 = 0x68; // End of frame, header follows
const ZCRCG: u8 = 0x69; // Streaming data subpacket (no wait)
const ZCRCW: u8 = 0x6B; // Wait for ACK

const TIMEOUT: Duration = Duration::from_secs(4);

/// How a header was framed on the wire.
///
/// The format also decides the CRC of the data subpackets that follow a
/// header: a binary16 header announces CRC-16, a binary32 header CRC-32.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Hex,
    Bin16,
    Bin32,
}

/// A parsed header: frame type, the four flag/position bytes and its framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    frame_type: u8,
    flags: [u8; 4],
    format: Format,
}

impl Header {
    /// The four bytes read as a little-endian file position (ZP0 first).
    fn position(self) -> usize {
        usize::try_from(u32::from_le_bytes(self.flags)).unwrap_or(usize::MAX)
    }

    /// CRC of the data subpackets that follow this header.
    fn data_crc(self) -> Result<Crc, String> {
        match self.format {
            Format::Bin16 => Ok(Crc::Crc16),
            Format::Bin32 => Ok(Crc::Crc32),
            Format::Hex => Err("ZMODEM data frame announced with a hex header".to_string()),
        }
    }
}

/// Checksum of a data subpacket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Crc {
    Crc16,
    Crc32,
}

/// A file position as the four header bytes.
fn position_bytes(position: usize) -> [u8; 4] {
    u32::try_from(position).unwrap_or(u32::MAX).to_le_bytes()
}

/// Send a file with filename and payload using ZMODEM.
///
/// # Errors
/// Returns error on transmission failure, timeout, or cancellation.
#[allow(clippy::cast_possible_truncation)]
pub async fn send_file<S>(
    stream: &mut S,
    filename: &str,
    data: &[u8],
    mut on_progress: impl FnMut(usize, usize),
) -> Result<usize, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 1. Send ZRQINIT to invite receiver
    send_header32(stream, ZRQINIT, &[0, 0, 0, 0]).await?;

    // 2. Wait for ZRINIT
    let reply = wait_for_header(stream, TIMEOUT).await?;
    if reply.frame_type != ZRINIT {
        return Err(format!(
            "expected ZRINIT, got frame type {}",
            reply.frame_type
        ));
    }

    // 3. Send ZFILE with filename and filesize metadata
    send_header32(stream, ZFILE, &[0, 0, 0, 0]).await?;
    let mut file_info = format!("{}\0{} 0\0", filename, data.len()).into_bytes();
    file_info.push(0);
    send_subpacket32(stream, &file_info, ZCRCW).await?;

    // 4. Wait for ZRPOS (receiver specifies starting offset, usually 0)
    let mut reply = wait_for_header(stream, TIMEOUT).await?;
    while reply.frame_type == ZRINIT || reply.frame_type == ZRQINIT {
        reply = wait_for_header(stream, TIMEOUT).await?;
    }
    if reply.frame_type != ZRPOS {
        return Err(format!(
            "expected ZRPOS, got frame type {}",
            reply.frame_type
        ));
    }
    let start_offset = reply.position();

    // 5. Send ZDATA header with file offset
    let offset_bytes = (start_offset as u32).to_le_bytes();
    send_header32(stream, ZDATA, &offset_bytes).await?;

    // 6. Stream data subpackets (1024 bytes per subpacket)
    let total_bytes = data.len();
    let mut offset = start_offset;

    while offset < total_bytes {
        let chunk_end = (offset + 1024).min(total_bytes);
        let chunk = &data[offset..chunk_end];
        let is_last = chunk_end >= total_bytes;
        let frame_end = if is_last { ZCRCE } else { ZCRCG };

        send_subpacket32(stream, chunk, frame_end).await?;
        offset = chunk_end;
        on_progress(offset, total_bytes);
    }

    // 7. Send ZEOF
    let end_offset_bytes = (total_bytes as u32).to_le_bytes();
    send_header32(stream, ZEOF, &end_offset_bytes).await?;

    // 8. Wait for ZRINIT from receiver
    let frame_type = wait_for_header(stream, TIMEOUT).await?.frame_type;
    // Only ZRINIT says the receiver has the file. Anything else, a request
    // to send again from some offset, a refusal or an abort, means it has
    // not, and reporting the bytes as sent would call a failed transfer a
    // success.
    if frame_type != ZRINIT {
        return Err(format!(
            "the receiver did not confirm the file (it answered with frame type {frame_type} \
             where ZRINIT was expected); the file may be incomplete on the other side"
        ));
    }
    // Send ZFIN
    send_header32(stream, ZFIN, &[0, 0, 0, 0]).await?;
    // Wait for ZFIN echo
    let _ = wait_for_header(stream, TIMEOUT).await;
    // Send final 'OO' (Over and Out)
    stream.write_all(b"OO").await.ok();
    stream.flush().await.ok();

    Ok(total_bytes)
}

/// Receive a file using ZMODEM, returning (filename, data).
///
/// Headers may arrive as hex, binary16 or binary32; the data subpackets use
/// the CRC that the introducing header announces. A `ZDATA` header must sit at
/// the offset the receiver has reached, otherwise the receiver asks for that
/// offset with `ZRPOS` and drops what follows. The `ZEOF` offset and, when
/// `ZFILE` announced a size, the final length must match what arrived.
///
/// # Errors
/// Returns error on transmission failure, timeout, or cancellation.
pub async fn receive_file<S>(
    stream: &mut S,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<(String, Vec<u8>), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 1. Send ZRINIT to indicate readiness
    send_header32(stream, ZRINIT, &[0, 0, 0, 0x23]).await?;

    // 2. Wait for ZFILE or ZFIN
    let Some((filename, expected_size)) = wait_for_file(stream).await? else {
        return Ok((String::new(), Vec::new()));
    };

    // 3. Send ZRPOS (offset 0)
    send_header32(stream, ZRPOS, &[0, 0, 0, 0]).await?;

    // 4. Receive data frames until ZEOF
    let mut received = Vec::new();
    let mut resyncs = 0u32;

    loop {
        let header = wait_for_header(stream, TIMEOUT).await?;
        match header.frame_type {
            ZDATA => {
                if header.position() != received.len() {
                    // Data from a different offset must not be appended. Ask
                    // for the offset we need; whatever the sender has already
                    // put on the wire is skipped while the next header is
                    // searched.
                    resyncs += 1;
                    if resyncs >= MAX_RETRIES {
                        return Err(format!(
                            "ZMODEM sender keeps sending data at the wrong offset \
                             (wanted {})",
                            received.len()
                        ));
                    }
                    send_header32(stream, ZRPOS, &position_bytes(received.len())).await?;
                    continue;
                }
                resyncs = 0;
                let crc = header.data_crc()?;

                loop {
                    let remaining = MAX_RECEIVE_BYTES.saturating_sub(received.len());
                    let (data, frame_end) =
                        read_subpacket(stream, remaining.min(MAX_DATA_SUBPACKET_BYTES), crc)
                            .await?;
                    check_receive_growth(received.len(), data.len(), 0)?;
                    received
                        .try_reserve(data.len())
                        .map_err(|e| format!("could not reserve receive buffer: {e}"))?;
                    received.extend_from_slice(&data);
                    if let Some(size) = expected_size
                        && received.len() > size
                    {
                        return Err(format!(
                            "ZMODEM sender delivered more than the announced {size} bytes"
                        ));
                    }
                    on_progress(received.len(), expected_size.unwrap_or(0));

                    // ZCRCG continues without a new header; any other frame
                    // end is followed by one.
                    if frame_end != ZCRCG {
                        break;
                    }
                }
            }
            ZEOF => {
                if header.position() != received.len() {
                    return Err(format!(
                        "ZMODEM ZEOF at offset {} but {} bytes were received",
                        header.position(),
                        received.len()
                    ));
                }
                break;
            }
            other => {
                return Err(format!(
                    "unexpected ZMODEM frame type {other} during data transfer"
                ));
            }
        }
    }

    if let Some(size) = expected_size
        && received.len() != size
    {
        return Err(format!(
            "ZMODEM ended with {} bytes but the sender announced {size}",
            received.len()
        ));
    }

    // 6. Send ZRINIT acknowledging file completion
    send_header32(stream, ZRINIT, &[0, 0, 0, 0x23]).await?;

    // 7. Handle ZFIN handshake
    if let Ok(Header {
        frame_type: ZFIN, ..
    }) = wait_for_header(stream, Duration::from_secs(2)).await
    {
        send_header32(stream, ZFIN, &[0, 0, 0, 0]).await?;
        // Read final 'OO' if any
        let mut oo_buf = [0u8; 2];
        let _ = tokio::time::timeout(Duration::from_millis(200), stream.read(&mut oo_buf)).await;
    }

    Ok((filename, received))
}

/// Wait for the `ZFILE` header and its file information.
///
/// Returns the file name and the size the sender announced, or `None` when
/// the sender ends the session with `ZFIN` instead. The size is only a claim:
/// it is compared with what arrives and never used to allocate.
async fn wait_for_file<S>(stream: &mut S) -> Result<Option<(String, Option<usize>)>, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let header = wait_for_header(stream, TIMEOUT).await?;
        if header.frame_type == ZRQINIT {
            send_header32(stream, ZRINIT, &[0, 0, 0, 0x23]).await?;
            continue;
        }
        if header.frame_type == ZFIN {
            send_header32(stream, ZFIN, &[0, 0, 0, 0]).await?;
            return Ok(None);
        }
        if header.frame_type == ZFILE {
            let (file_info, _) =
                read_subpacket(stream, MAX_FILE_INFO_BYTES, header.data_crc()?).await?;
            let info_str = String::from_utf8_lossy(&file_info);
            let mut parts = info_str.split('\0');
            let name = parts.next().unwrap_or_default().to_string();
            let size = parts
                .next()
                .and_then(|meta| meta.split_whitespace().next())
                .and_then(|size| size.parse::<usize>().ok());
            if size.is_some_and(|size| size > MAX_RECEIVE_BYTES) {
                return Err(format!(
                    "received file exceeds the {MAX_RECEIVE_BYTES}-byte limit"
                ));
            }
            return Ok(Some((name, size)));
        }
    }
}

async fn send_header32<S>(stream: &mut S, frame_type: u8, flags: &[u8; 4]) -> Result<(), String>
where
    S: AsyncWrite + Unpin,
{
    let mut raw = Vec::with_capacity(5);
    raw.push(frame_type);
    raw.extend_from_slice(flags);

    let crc = crc32(&raw);
    let crc_bytes = crc.to_le_bytes();

    let mut out = Vec::with_capacity(20);
    out.push(ZPAD);
    out.push(ZPAD);
    out.push(ZDLE);
    out.push(ZBIN32);

    for &b in &raw {
        escape_byte(b, &mut out);
    }
    for &b in &crc_bytes {
        escape_byte(b, &mut out);
    }

    stream
        .write_all(&out)
        .await
        .map_err(|e| format!("ZMODEM header write error: {e}"))?;
    stream.flush().await.ok();
    Ok(())
}

async fn send_subpacket32<S>(stream: &mut S, data: &[u8], frame_end: u8) -> Result<(), String>
where
    S: AsyncWrite + Unpin,
{
    let mut crc_payload = data.to_vec();
    crc_payload.push(frame_end);
    let crc = crc32(&crc_payload);
    let crc_bytes = crc.to_le_bytes();

    let mut out = Vec::with_capacity(data.len() * 2 + 10);
    for &b in data {
        escape_byte(b, &mut out);
    }
    out.push(ZDLE);
    out.push(frame_end);

    for &b in &crc_bytes {
        escape_byte(b, &mut out);
    }

    stream
        .write_all(&out)
        .await
        .map_err(|e| format!("ZMODEM subpacket write error: {e}"))?;
    stream.flush().await.ok();
    Ok(())
}

async fn read_subpacket<S>(
    stream: &mut S,
    max_bytes: usize,
    crc: Crc,
) -> Result<(Vec<u8>, u8), String>
where
    S: AsyncRead + Unpin,
{
    let mut data = Vec::new();
    let frame_end;

    loop {
        let b = read_escaped_byte(stream).await?;
        if b.1 {
            // Byte was preceded by ZDLE
            match b.0 {
                ZCRCE | ZCRCG | ZCRCW => {
                    frame_end = b.0;
                    break;
                }
                other => {
                    if data.len() >= max_bytes {
                        return Err("ZMODEM subpacket exceeds the receive limit".to_string());
                    }
                    data.push(other);
                }
            }
        } else {
            if data.len() >= max_bytes {
                return Err("ZMODEM subpacket exceeds the receive limit".to_string());
            }
            data.push(b.0);
        }
    }

    // The checksum covers the data and the frame-end byte.
    let mut crc_payload = data.clone();
    crc_payload.push(frame_end);

    let matches = match crc {
        Crc::Crc32 => {
            let mut crc_bytes = [0u8; 4];
            for b in &mut crc_bytes {
                *b = read_escaped_byte(stream).await?.0;
            }
            u32::from_le_bytes(crc_bytes) == crc32(&crc_payload)
        }
        Crc::Crc16 => {
            let mut crc_bytes = [0u8; 2];
            for b in &mut crc_bytes {
                *b = read_escaped_byte(stream).await?.0;
            }
            u16::from_be_bytes(crc_bytes) == crc16_ccitt(&crc_payload)
        }
    };
    if !matches {
        return Err(match crc {
            Crc::Crc32 => "ZMODEM subpacket CRC-32 mismatch".to_string(),
            Crc::Crc16 => "ZMODEM subpacket CRC-16 mismatch".to_string(),
        });
    }

    Ok((data, frame_end))
}

/// Value of one hex digit of a hex header.
fn hex_digit(b: u8) -> Option<u8> {
    char::from(b)
        .to_digit(16)
        .and_then(|digit| u8::try_from(digit).ok())
}

/// Read the part of a header after its format byte.
async fn read_header_body<S>(stream: &mut S, format: Format) -> Result<Header, String>
where
    S: AsyncRead + Unpin,
{
    let mut raw = [0u8; 5];
    match format {
        Format::Hex => {
            // 7 bytes as 14 lowercase hex digits: type, 4 flags, CRC-16 high
            // and low. No ZDLE escaping inside a hex header.
            let mut digits = [0u8; 14];
            super::read_block(stream, &mut digits).await?;
            let mut decoded = [0u8; 7];
            for (byte, pair) in decoded.iter_mut().zip(digits.as_chunks::<2>().0) {
                let (Some(high), Some(low)) = (hex_digit(pair[0]), hex_digit(pair[1])) else {
                    return Err("ZMODEM hex header holds a character that is no hex digit".into());
                };
                *byte = (high << 4) | low;
            }
            raw.copy_from_slice(&decoded[..5]);
            if crc16_ccitt(&raw) != u16::from_be_bytes([decoded[5], decoded[6]]) {
                return Err("ZMODEM header CRC-16 mismatch".to_string());
            }
            // CR and LF follow, either may carry the high bit (sz sends 0x8a).
            // The optional XON after them is skipped by the header search.
            let mut line_end = [0u8; 2];
            super::read_block(stream, &mut line_end).await?;
            if line_end[0] & 0x7F != b'\r' || line_end[1] & 0x7F != b'\n' {
                return Err("ZMODEM hex header is not followed by CR LF".to_string());
            }
        }
        Format::Bin16 => {
            for b in &mut raw {
                *b = read_escaped_byte(stream).await?.0;
            }
            let mut crc_bytes = [0u8; 2];
            for b in &mut crc_bytes {
                *b = read_escaped_byte(stream).await?.0;
            }
            if crc16_ccitt(&raw) != u16::from_be_bytes(crc_bytes) {
                return Err("ZMODEM header CRC-16 mismatch".to_string());
            }
        }
        Format::Bin32 => {
            for b in &mut raw {
                *b = read_escaped_byte(stream).await?.0;
            }
            let mut crc_bytes = [0u8; 4];
            for b in &mut crc_bytes {
                *b = read_escaped_byte(stream).await?.0;
            }
            if crc32(&raw) != u32::from_le_bytes(crc_bytes) {
                return Err("ZMODEM header CRC-32 mismatch".to_string());
            }
        }
    }

    let mut flags = [0u8; 4];
    flags.copy_from_slice(&raw[1..5]);
    Ok(Header {
        frame_type: raw[0],
        flags,
        format,
    })
}

/// Find the next header (`ZPAD [ZPAD] ZDLE` and a format byte) in the stream.
///
/// Bytes between headers, such as the tail of data the sender kept streaming
/// after a `ZRPOS`, are skipped.
async fn wait_for_header<S>(stream: &mut S, timeout: Duration) -> Result<Header, String>
where
    S: AsyncRead + Unpin,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut previous = 0u8;

    while tokio::time::Instant::now() < deadline {
        let mut buf = [0u8; 1];
        match tokio::time::timeout(Duration::from_millis(200), stream.read_exact(&mut buf)).await {
            Err(_) => continue,
            Ok(Err(e)) => return Err(format!("I/O error: {e}")),
            Ok(Ok(_)) => {}
        }

        if buf[0] == ZDLE && previous == ZPAD {
            let mut format = [0u8; 1];
            super::read_block(stream, &mut format).await?;

            match format[0] {
                ZBIN32 => return read_header_body(stream, Format::Bin32).await,
                ZBIN => return read_header_body(stream, Format::Bin16).await,
                ZHEX => return read_header_body(stream, Format::Hex).await,
                _ => {}
            }
        }
        previous = buf[0];
    }

    Err("ZMODEM header timeout".to_string())
}

fn escape_byte(b: u8, out: &mut Vec<u8>) {
    match b {
        0x10 | 0x11 | 0x13 | 0x18 | 0x7F | 0x90 | 0x91 | 0x93 => {
            out.push(ZDLE);
            out.push(b ^ 0x40);
        }
        _ => out.push(b),
    }
}

async fn read_escaped_byte<S>(stream: &mut S) -> Result<(u8, bool), String>
where
    S: AsyncRead + Unpin,
{
    let mut buf = [0u8; 1];
    super::read_block(stream, &mut buf).await?;

    if buf[0] == ZDLE {
        super::read_block(stream, &mut buf).await?;
        match buf[0] {
            ZCRCE | ZCRCG | ZCRCW => Ok((buf[0], true)),
            escaped => Ok((escaped ^ 0x40, false)),
        }
    } else {
        Ok((buf[0], false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_zmodem_streaming_roundtrip() {
        let (mut sender_io, mut receiver_io) = tokio::io::duplex(16384);
        let filename = "zmodem_test.bin";
        let test_data = b"DevSerial High Performance ZMODEM Streaming Protocol Testing 1234567890!";

        let send_handle =
            tokio::spawn(
                async move { send_file(&mut sender_io, filename, test_data, |_, _| {}).await },
            );

        let recv_handle =
            tokio::spawn(async move { receive_file(&mut receiver_io, |_, _| {}).await });

        let (send_res, recv_res) = tokio::join!(send_handle, recv_handle);
        let sent_bytes = send_res.unwrap().unwrap();
        let (recv_name, recv_data) = recv_res.unwrap().unwrap();

        assert_eq!(sent_bytes, test_data.len());
        assert_eq!(recv_name, filename);
        assert_eq!(recv_data, test_data);
    }

    #[tokio::test]
    async fn oversized_subpacket_is_rejected_before_buffering_it() {
        use tokio::io::AsyncWriteExt as _;

        let (mut sender, mut receiver) = tokio::io::duplex(MAX_FILE_INFO_BYTES + 2);
        sender
            .write_all(&vec![b'A'; MAX_FILE_INFO_BYTES + 1])
            .await
            .unwrap();
        let error = read_subpacket(&mut receiver, MAX_FILE_INFO_BYTES, Crc::Crc32)
            .await
            .unwrap_err();
        assert!(error.contains("receive limit"), "{error}");
    }

    const ZACK: u8 = 3;

    /// A hex header the way `sz` writes it: `**` ZDLE `B`, 14 lowercase hex
    /// digits (type, flags, CRC-16 high and low), CR, LF with the high bit
    /// set and XON, which `sz` omits only for ZACK and ZFIN.
    fn hex_header(frame_type: u8, flags: [u8; 4]) -> Vec<u8> {
        let mut raw = vec![frame_type];
        raw.extend_from_slice(&flags);
        let crc = crc16_ccitt(&raw);
        raw.extend_from_slice(&crc.to_be_bytes());

        let mut out = vec![ZPAD, ZPAD, ZDLE, ZHEX];
        for byte in raw {
            out.extend_from_slice(format!("{byte:02x}").as_bytes());
        }
        out.extend_from_slice(&[b'\r', 0x8A]);
        if frame_type != ZFIN && frame_type != ZACK {
            out.push(0x11);
        }
        out
    }

    /// A binary16 header: CRC-16 sent high byte first.
    fn bin16_header(frame_type: u8, flags: [u8; 4]) -> Vec<u8> {
        let mut raw = vec![frame_type];
        raw.extend_from_slice(&flags);
        let crc = crc16_ccitt(&raw);
        let mut out = vec![ZPAD, ZPAD, ZDLE, ZBIN];
        for &b in raw.iter().chain(crc.to_be_bytes().iter()) {
            escape_byte(b, &mut out);
        }
        out
    }

    /// A subpacket with CRC-16, as sent after a binary16 header.
    fn subpacket16(data: &[u8], frame_end: u8) -> Vec<u8> {
        let mut payload = data.to_vec();
        payload.push(frame_end);
        let crc = crc16_ccitt(&payload);
        let mut out = Vec::new();
        for &b in data {
            escape_byte(b, &mut out);
        }
        out.extend_from_slice(&[ZDLE, frame_end]);
        for &b in &crc.to_be_bytes() {
            escape_byte(b, &mut out);
        }
        out
    }

    /// Binary32 header bytes as the production code writes them.
    async fn bin32_header(frame_type: u8, flags: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        send_header32(&mut out, frame_type, &flags).await.unwrap();
        out
    }

    async fn subpacket32(data: &[u8], frame_end: u8) -> Vec<u8> {
        let mut out = Vec::new();
        send_subpacket32(&mut out, data, frame_end).await.unwrap();
        out
    }

    fn file_info(name: &str, size: &str) -> Vec<u8> {
        format!("{name}\0{size} 0\0").into_bytes()
    }

    /// Feed the sending side's whole script, run the receiver and return its
    /// result with the headers it answered.
    async fn run_receiver(script: &[u8]) -> (Result<(String, Vec<u8>), String>, Vec<Header>) {
        use tokio::io::AsyncReadExt as _;

        let (mut sender_io, mut receiver_io) = tokio::io::duplex(64 * 1024);
        sender_io.write_all(script).await.unwrap();
        let result = receive_file(&mut receiver_io, |_, _| {}).await;
        drop(receiver_io);
        let mut answers = Vec::new();
        sender_io.read_to_end(&mut answers).await.unwrap();

        let mut headers = Vec::new();
        let mut reader = answers.as_slice();
        while let Ok(header) = wait_for_header(&mut reader, Duration::from_millis(300)).await {
            headers.push(header);
        }
        (result, headers)
    }

    #[test]
    fn hex_zrqinit_matches_what_sz_sends() {
        assert_eq!(
            hex_header(ZRQINIT, [0; 4]),
            b"**\x18B00000000000000\r\x8a\x11"
        );
    }

    #[tokio::test]
    async fn header_search_reads_hex_binary16_and_binary32() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&hex_header(ZRINIT, [0, 0, 0, 0x23]));
        stream.extend_from_slice(&bin16_header(ZRPOS, 1234u32.to_le_bytes()));
        stream.extend_from_slice(&bin32_header(ZEOF, 77u32.to_le_bytes()).await);
        let mut reader = stream.as_slice();

        let hex = wait_for_header(&mut reader, TIMEOUT).await.unwrap();
        assert_eq!(
            hex,
            Header {
                frame_type: ZRINIT,
                flags: [0, 0, 0, 0x23],
                format: Format::Hex
            }
        );
        let bin16 = wait_for_header(&mut reader, TIMEOUT).await.unwrap();
        assert_eq!((bin16.frame_type, bin16.position()), (ZRPOS, 1234));
        assert_eq!(bin16.format, Format::Bin16);
        let bin32 = wait_for_header(&mut reader, TIMEOUT).await.unwrap();
        assert_eq!((bin32.frame_type, bin32.position()), (ZEOF, 77));
        assert_eq!(bin32.format, Format::Bin32);
    }

    #[tokio::test]
    async fn damaged_hex_header_is_refused() {
        let mut bytes = hex_header(ZRPOS, [1, 0, 0, 0]);
        bytes[5] = b'f'; // flip a digit of the type byte
        let error = wait_for_header(&mut bytes.as_slice(), TIMEOUT)
            .await
            .unwrap_err();
        assert!(error.contains("CRC-16"), "{error}");
    }

    #[tokio::test]
    async fn sender_accepts_hex_zrinit_and_hex_zrpos() {
        use tokio::io::AsyncReadExt as _;

        let (mut peer, mut sender_io) = tokio::io::duplex(64 * 1024);
        // What rz answers: every reply is a hex header.
        let mut replies = Vec::new();
        replies.extend_from_slice(&hex_header(ZRINIT, [0, 0, 0, 0x23]));
        replies.extend_from_slice(&hex_header(ZRPOS, 0u32.to_le_bytes()));
        replies.extend_from_slice(&hex_header(ZRINIT, [0, 0, 0, 0x23]));
        replies.extend_from_slice(&hex_header(ZFIN, [0; 4]));
        peer.write_all(&replies).await.unwrap();

        let sent = send_file(&mut sender_io, "a.bin", b"hello", |_, _| {})
            .await
            .unwrap();
        assert_eq!(sent, 5);

        drop(sender_io);
        let mut wire = Vec::new();
        peer.read_to_end(&mut wire).await.unwrap();
        // The data arrived in a ZDATA frame behind the hex-negotiated start.
        let mut reader = wire.as_slice();
        let mut types = Vec::new();
        while let Ok(h) = wait_for_header(&mut reader, Duration::from_millis(300)).await {
            types.push(h.frame_type);
        }
        assert_eq!(types, vec![ZRQINIT, ZFILE, ZDATA, ZEOF, ZFIN]);
    }

    #[tokio::test]
    async fn receiver_accepts_hex_headers_and_hex_zfin() {
        let mut script = Vec::new();
        script.extend_from_slice(&hex_header(ZRQINIT, [0; 4]));
        script.extend_from_slice(&bin32_header(ZFILE, [0; 4]).await);
        script.extend_from_slice(&subpacket32(&file_info("h.bin", "5"), ZCRCW).await);
        script.extend_from_slice(&bin32_header(ZDATA, [0; 4]).await);
        script.extend_from_slice(&subpacket32(b"hello", ZCRCE).await);
        script.extend_from_slice(&hex_header(ZEOF, 5u32.to_le_bytes()));
        script.extend_from_slice(&hex_header(ZFIN, [0; 4]));

        let (result, answers) = run_receiver(&script).await;
        let (name, data) = result.unwrap();
        assert_eq!((name.as_str(), data.as_slice()), ("h.bin", &b"hello"[..]));
        // The hex ZRQINIT was answered with a second ZRINIT.
        assert_eq!(answers.iter().filter(|h| h.frame_type == ZRINIT).count(), 3);
    }

    #[tokio::test]
    async fn receiver_accepts_binary16_with_crc16_data() {
        let mut script = Vec::new();
        script.extend_from_slice(&bin16_header(ZFILE, [0; 4]));
        script.extend_from_slice(&subpacket16(&file_info("b.bin", "6"), ZCRCW));
        script.extend_from_slice(&bin16_header(ZDATA, [0; 4]));
        script.extend_from_slice(&subpacket16(b"abc", ZCRCG));
        script.extend_from_slice(&subpacket16(b"def", ZCRCE));
        script.extend_from_slice(&bin16_header(ZEOF, 6u32.to_le_bytes()));
        script.extend_from_slice(&hex_header(ZFIN, [0; 4]));

        let (result, _) = run_receiver(&script).await;
        assert_eq!(result.unwrap().1, b"abcdef");
    }

    #[tokio::test]
    async fn zdata_at_the_wrong_offset_is_answered_with_zrpos() {
        let mut script = Vec::new();
        script.extend_from_slice(&bin32_header(ZFILE, [0; 4]).await);
        script.extend_from_slice(&subpacket32(&file_info("o.bin", "8"), ZCRCW).await);
        script.extend_from_slice(&bin32_header(ZDATA, [0; 4]).await);
        script.extend_from_slice(&subpacket32(b"AAAA", ZCRCE).await);
        // The sender jumps ahead: this must not be appended.
        script.extend_from_slice(&bin32_header(ZDATA, 100u32.to_le_bytes()).await);
        script.extend_from_slice(&subpacket32(b"XXXX", ZCRCE).await);
        // After our ZRPOS it resumes at the offset we asked for.
        script.extend_from_slice(&bin32_header(ZDATA, 4u32.to_le_bytes()).await);
        script.extend_from_slice(&subpacket32(b"BBBB", ZCRCE).await);
        script.extend_from_slice(&bin32_header(ZEOF, 8u32.to_le_bytes()).await);
        script.extend_from_slice(&hex_header(ZFIN, [0; 4]));

        let (result, answers) = run_receiver(&script).await;
        assert_eq!(result.unwrap().1, b"AAAABBBB");
        let positions: Vec<usize> = answers
            .iter()
            .filter(|h| h.frame_type == ZRPOS)
            .copied()
            .map(Header::position)
            .collect();
        assert_eq!(positions, vec![0, 4]);
    }

    #[tokio::test]
    async fn zeof_offset_must_match_the_received_length() {
        let mut script = Vec::new();
        script.extend_from_slice(&bin32_header(ZFILE, [0; 4]).await);
        script.extend_from_slice(&subpacket32(&file_info("e.bin", "4"), ZCRCW).await);
        script.extend_from_slice(&bin32_header(ZDATA, [0; 4]).await);
        script.extend_from_slice(&subpacket32(b"data", ZCRCE).await);
        script.extend_from_slice(&bin32_header(ZEOF, 9u32.to_le_bytes()).await);

        let (result, _) = run_receiver(&script).await;
        let error = result.unwrap_err();
        assert!(error.contains("ZEOF"), "{error}");
    }

    #[tokio::test]
    async fn fewer_bytes_than_announced_is_an_error() {
        let mut script = Vec::new();
        script.extend_from_slice(&bin32_header(ZFILE, [0; 4]).await);
        script.extend_from_slice(&subpacket32(&file_info("s.bin", "10"), ZCRCW).await);
        script.extend_from_slice(&bin32_header(ZDATA, [0; 4]).await);
        script.extend_from_slice(&subpacket32(b"short", ZCRCE).await);
        script.extend_from_slice(&bin32_header(ZEOF, 5u32.to_le_bytes()).await);

        let (result, answers) = run_receiver(&script).await;
        let error = result.unwrap_err();
        assert!(error.contains("announced 10"), "{error}");
        // No ZRINIT after the first one: the sender is not told it succeeded.
        assert_eq!(answers.iter().filter(|h| h.frame_type == ZRINIT).count(), 1);
    }

    #[tokio::test]
    async fn more_bytes_than_announced_is_an_error() {
        let mut script = Vec::new();
        script.extend_from_slice(&bin32_header(ZFILE, [0; 4]).await);
        script.extend_from_slice(&subpacket32(&file_info("l.bin", "3"), ZCRCW).await);
        script.extend_from_slice(&bin32_header(ZDATA, [0; 4]).await);
        script.extend_from_slice(&subpacket32(b"toolong", ZCRCE).await);

        let (result, _) = run_receiver(&script).await;
        let error = result.unwrap_err();
        assert!(error.contains("more than the announced"), "{error}");
    }

    #[tokio::test]
    async fn hostile_announced_size_is_refused_before_any_data() {
        let mut script = Vec::new();
        script.extend_from_slice(&bin32_header(ZFILE, [0; 4]).await);
        script.extend_from_slice(&subpacket32(&file_info("big.bin", "10737418240"), ZCRCW).await);

        let (result, answers) = run_receiver(&script).await;
        let error = result.unwrap_err();
        assert!(error.contains("limit"), "{error}");
        // Only the opening ZRINIT: no ZRPOS invited any data.
        assert!(answers.iter().all(|h| h.frame_type != ZRPOS));
    }

    #[tokio::test]
    async fn file_without_size_is_taken_as_received() {
        let mut script = Vec::new();
        script.extend_from_slice(&bin32_header(ZFILE, [0; 4]).await);
        script.extend_from_slice(&subpacket32(b"n.bin\0\0", ZCRCW).await);
        script.extend_from_slice(&bin32_header(ZDATA, [0; 4]).await);
        script.extend_from_slice(&subpacket32(b"xyz", ZCRCE).await);
        script.extend_from_slice(&bin32_header(ZEOF, 3u32.to_le_bytes()).await);
        script.extend_from_slice(&hex_header(ZFIN, [0; 4]));

        let (result, _) = run_receiver(&script).await;
        assert_eq!(result.unwrap().1, b"xyz");
    }
}
