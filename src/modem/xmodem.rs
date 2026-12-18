// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! XMODEM protocol implementation (Standard, CRC, 1K).

use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use super::{
    ACK, CAN, CRC_C, EOT, MAX_RETRIES, NAK, PAD, SOH, STX, TIMEOUT, check_receive_growth,
    checksum8, crc16_ccitt, read_byte_with_timeout,
};

/// How long the receiver waits for an answer to each start character.
const START_WAIT: Duration = Duration::from_secs(1);

/// Send data using XMODEM.
///
/// # Errors
/// Returns error on transmission failure, timeout, or cancellation.
pub async fn send<S>(
    stream: &mut S,
    data: &[u8],
    use_1k: bool,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<usize, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Wait for receiver start signal ('C' for CRC or NAK for checksum)
    let use_crc = wait_for_start(stream).await?;

    let block_size = if use_1k { 1024 } else { 128 };
    let header_byte = if use_1k { STX } else { SOH };

    let total_bytes = data.len();
    let mut offset = 0;
    let mut block_num: u8 = 1;

    while offset < total_bytes || offset == 0 {
        let chunk_end = (offset + block_size).min(total_bytes);
        let mut block_data = data[offset..chunk_end].to_vec();
        // Pad block if needed
        while block_data.len() < block_size {
            block_data.push(PAD);
        }

        // Build packet
        let mut packet = Vec::with_capacity(block_size + 5);
        packet.push(header_byte);
        packet.push(block_num);
        packet.push(!block_num);
        packet.extend_from_slice(&block_data);

        if use_crc {
            let crc = crc16_ccitt(&block_data);
            packet.push((crc >> 8) as u8);
            packet.push((crc & 0xFF) as u8);
        } else {
            packet.push(checksum8(&block_data));
        }

        // Send block with retries
        let mut retries = 0;
        loop {
            stream
                .write_all(&packet)
                .await
                .map_err(|e| format!("XMODEM write error: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("XMODEM flush error: {e}"))?;

            let response = read_byte_with_timeout(stream, TIMEOUT).await?;
            if response == ACK {
                break;
            } else if response == CAN {
                return Err("XMODEM transfer cancelled by receiver".to_string());
            }

            retries += 1;
            if retries >= MAX_RETRIES {
                return Err(format!(
                    "XMODEM block {block_num} failed after {MAX_RETRIES} retries"
                ));
            }
        }

        offset = chunk_end;
        on_progress(offset, total_bytes);
        block_num = block_num.wrapping_add(1);

        if offset >= total_bytes {
            break;
        }
    }

    // Send EOT
    let mut retries = 0;
    loop {
        stream
            .write_all(&[EOT])
            .await
            .map_err(|e| format!("XMODEM write EOT error: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("XMODEM flush EOT error: {e}"))?;

        let response = read_byte_with_timeout(stream, TIMEOUT).await?;
        if response == ACK {
            break;
        }
        retries += 1;
        if retries >= MAX_RETRIES {
            return Err("XMODEM EOT not acknowledged".to_string());
        }
    }

    Ok(total_bytes)
}

/// What happened to one received block.
enum Block {
    /// The block was the expected one and its payload was appended.
    Accepted(usize),
    /// The sender repeated the previous block (our ACK was lost); acknowledged, not appended.
    Duplicate,
    /// Complement or checksum was wrong; NAK sent, the sender should retransmit.
    Rejected,
}

/// Receive data using XMODEM.
///
/// With `use_crc` the receiver asks for CRC mode with `C` first. If the sender
/// does not answer after [`MAX_RETRIES`] attempts it falls back to `NAK`
/// (8-bit checksum) for another [`MAX_RETRIES`] attempts, as old XMODEM senders
/// know nothing of CRC. A CRC-capable sender that is merely slow to start can
/// therefore end up in checksum mode, which is weaker but still correct.
///
/// XMODEM carries no length, so the padding of the last block cannot be told
/// from data. Trailing `0x1A` (SUB) bytes are removed from the last block only,
/// never across a block boundary. A binary file that really ends in `0x1A` is
/// therefore shortened by those bytes, and a file whose last block is all
/// `0x1A` loses at most that one block's worth. Callers that need exact
/// lengths must use YMODEM or ZMODEM.
///
/// # Errors
/// Returns error on transmission failure, timeout, or cancellation.
pub async fn receive<S>(
    stream: &mut S,
    use_crc: bool,
    mut on_progress: impl FnMut(usize),
) -> Result<Vec<u8>, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut received = Vec::new();
    let mut expected_block: u8 = 1;
    let mut use_crc = use_crc;

    // Ask for CRC first, then for the checksum if nobody answers. The first
    // byte of the answer is kept so it is handled like any later one.
    let modes: &[bool] = if use_crc { &[true, false] } else { &[false] };
    let mut pending: Option<u8> = None;
    'start: for &crc_mode in modes {
        let start_char = if crc_mode { CRC_C } else { NAK };
        for _ in 0..MAX_RETRIES {
            stream
                .write_all(&[start_char])
                .await
                .map_err(|e| format!("XMODEM write error: {e}"))?;
            stream.flush().await.ok();

            if let Ok(b) = read_byte_with_timeout(stream, START_WAIT).await
                && matches!(b, SOH | STX | EOT | CAN)
            {
                use_crc = crc_mode;
                pending = Some(b);
                break 'start;
            }
        }
    }
    if pending.is_none() {
        return Err("XMODEM receive timeout waiting for sender".to_string());
    }

    // Length of the last accepted block: the most padding that may be removed.
    let mut last_block_len = 0usize;
    let mut rejected = 0u32;

    loop {
        let b = match pending.take() {
            Some(b) => b,
            None => read_byte_with_timeout(stream, TIMEOUT).await?,
        };
        match b {
            EOT => {
                stream.write_all(&[ACK]).await.ok();
                stream.flush().await.ok();
                break;
            }
            CAN => return Err("XMODEM cancelled by sender".to_string()),
            SOH | STX => {
                check_receive_growth(received.len(), if b == STX { 1024 } else { 128 }, 0)?;
                match handle_incoming_block(stream, b, expected_block, use_crc, &mut received)
                    .await?
                {
                    Block::Accepted(len) => {
                        expected_block = expected_block.wrapping_add(1);
                        last_block_len = len;
                        rejected = 0;
                        on_progress(received.len());
                    }
                    Block::Duplicate => rejected = 0,
                    Block::Rejected => {
                        // A sender that keeps sending damaged blocks would
                        // otherwise hold the port for ever.
                        rejected += 1;
                        if rejected >= MAX_RETRIES {
                            stream.write_all(&[CAN, CAN]).await.ok();
                            stream.flush().await.ok();
                            return Err(format!(
                                "XMODEM block {expected_block} damaged {MAX_RETRIES} times in a row"
                            ));
                        }
                    }
                }
            }
            // Line noise between blocks.
            _ => {}
        }
    }

    // Remove the padding of the last block only. Earlier blocks are complete
    // data, even when they consist of 0x1A bytes.
    let floor = received.len() - last_block_len;
    while received.len() > floor && received.last() == Some(&PAD) {
        received.pop();
    }

    Ok(received)
}

async fn handle_incoming_block<S>(
    stream: &mut S,
    header: u8,
    expected_block: u8,
    use_crc: bool,
    output: &mut Vec<u8>,
) -> Result<Block, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let block_size = if header == STX { 1024 } else { 128 };
    let check_size = if use_crc { 2 } else { 1 };

    let mut buf = vec![0u8; 2 + block_size + check_size];
    super::read_block(stream, &mut buf)
        .await
        .map_err(|e| format!("XMODEM read block error: {e}"))?;

    let blk = buf[0];
    let inv_blk = buf[1];
    let data = &buf[2..2 + block_size];
    let checksum = &buf[2 + block_size..];

    let is_valid = inv_blk == !blk
        && if use_crc {
            let expected_crc = ((u16::from(checksum[0])) << 8) | u16::from(checksum[1]);
            crc16_ccitt(data) == expected_crc
        } else {
            checksum8(data) == checksum[0]
        };

    if !is_valid {
        stream.write_all(&[NAK]).await.ok();
        stream.flush().await.ok();
        tracing::warn!("XMODEM block {blk} rejected (complement or checksum/CRC mismatch)");
        return Ok(Block::Rejected);
    }

    if blk == expected_block {
        output
            .try_reserve(data.len())
            .map_err(|e| format!("could not reserve receive buffer: {e}"))?;
        output.extend_from_slice(data);
        stream.write_all(&[ACK]).await.ok();
        stream.flush().await.ok();
        Ok(Block::Accepted(data.len()))
    } else if blk == expected_block.wrapping_sub(1) && !output.is_empty() {
        // Duplicate block (previous ACK was lost) -> re-send ACK without appending.
        // Before the first block there is no previous block, so a block 0 there
        // is a sender that numbers differently and must not be swallowed.
        stream.write_all(&[ACK]).await.ok();
        stream.flush().await.ok();
        Ok(Block::Duplicate)
    } else {
        stream.write_all(&[CAN]).await.ok();
        stream.flush().await.ok();
        Err(format!(
            "XMODEM block synchronization lost (expected {expected_block}, got {blk})"
        ))
    }
}

async fn wait_for_start<S>(stream: &mut S) -> Result<bool, String>
where
    S: AsyncRead + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        match read_byte_with_timeout(stream, Duration::from_millis(500)).await {
            Ok(CRC_C) => return Ok(true),
            Ok(NAK) => return Ok(false),
            Ok(CAN) => return Err("XMODEM cancelled by receiver".to_string()),
            _ => {}
        }
    }
    Err("XMODEM timeout waiting for receiver start signal ('C' or NAK)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_xmodem_crc_transfer_roundtrip() {
        let (mut sender_io, mut receiver_io) = tokio::io::duplex(4096);
        let test_data = b"Hello from devserial pure Rust XMODEM CRC file transfer engine!";

        let send_handle =
            tokio::spawn(async move { send(&mut sender_io, test_data, false, |_, _| {}).await });

        let recv_handle =
            tokio::spawn(async move { receive(&mut receiver_io, true, |_| {}).await });

        let (send_res, recv_res) = tokio::join!(send_handle, recv_handle);
        let sent_bytes = send_res.unwrap().unwrap();
        let received_data = recv_res.unwrap().unwrap();

        assert_eq!(sent_bytes, test_data.len());
        assert_eq!(received_data, test_data);
    }

    #[tokio::test]
    async fn test_xmodem_1k_transfer_roundtrip() {
        let (mut sender_io, mut receiver_io) = tokio::io::duplex(8192);
        // Create 2500 bytes of data (multiple 1K blocks)
        let test_data: Vec<u8> = (0..2500u16)
            .map(|i| u8::try_from(i % 256).unwrap())
            .collect();
        let test_data_clone = test_data.clone();

        let send_handle =
            tokio::spawn(async move { send(&mut sender_io, &test_data, true, |_, _| {}).await });

        let recv_handle =
            tokio::spawn(async move { receive(&mut receiver_io, true, |_| {}).await });

        let (send_res, recv_res) = tokio::join!(send_handle, recv_handle);
        let sent_bytes = send_res.unwrap().unwrap();
        let received_data = recv_res.unwrap().unwrap();

        assert_eq!(sent_bytes, test_data_clone.len());
        assert_eq!(received_data, test_data_clone);
    }

    /// Build a 128-byte XMODEM block with a checksum or CRC trailer.
    fn block128(number: u8, payload: &[u8], crc: bool) -> Vec<u8> {
        let mut data = payload.to_vec();
        data.resize(128, PAD);
        let mut packet = vec![SOH, number, !number];
        packet.extend_from_slice(&data);
        if crc {
            packet.extend_from_slice(&crc16_ccitt(&data).to_be_bytes());
        } else {
            packet.push(checksum8(&data));
        }
        packet
    }

    #[tokio::test(start_paused = true)]
    async fn receiver_falls_back_to_checksum_when_sender_ignores_c() {
        use tokio::io::AsyncReadExt as _;

        let (mut sender_io, mut receiver_io) = tokio::io::duplex(4096);
        let payload = b"checksum-only sender".to_vec();
        let expected = payload.clone();

        // A sender from before CRC existed: it never reacts to 'C', and only
        // starts when it sees NAK.
        let sender = tokio::spawn(async move {
            let mut c_seen = 0u32;
            loop {
                match sender_io.read_u8().await.unwrap() {
                    CRC_C => c_seen += 1,
                    NAK => break,
                    other => panic!("unexpected byte {other:#04x}"),
                }
            }
            sender_io
                .write_all(&block128(1, &payload, false))
                .await
                .unwrap();
            // Later NAKs may still be queued if a start attempt timed out.
            while sender_io.read_u8().await.unwrap() != ACK {}
            sender_io.write_all(&[EOT]).await.unwrap();
            while sender_io.read_u8().await.unwrap() != ACK {}
            c_seen
        });

        let data = receive(&mut receiver_io, true, |_| {}).await.unwrap();
        assert_eq!(data, expected);
        assert_eq!(sender.await.unwrap(), MAX_RETRIES);
    }

    #[tokio::test(start_paused = true)]
    async fn receiver_gives_up_when_nobody_answers() {
        let (_sender_io, mut receiver_io) = tokio::io::duplex(4096);
        let error = receive(&mut receiver_io, true, |_| {}).await.unwrap_err();
        assert!(error.contains("timeout"), "{error}");
    }

    #[tokio::test]
    async fn padding_is_trimmed_from_the_last_block_only() {
        // 100 data bytes, then 200 bytes of 0x1A that are real data: block 1
        // ends in padding-like bytes, block 2 is all 0x1A, block 3 is the
        // padded tail. Only the last block's worth may be removed.
        let mut data = vec![0x55u8; 100];
        data.extend(std::iter::repeat_n(PAD, 200));

        let (mut sender_io, mut receiver_io) = tokio::io::duplex(4096);
        let to_send = data.clone();
        let send_handle =
            tokio::spawn(async move { send(&mut sender_io, &to_send, false, |_, _| {}).await });
        let received = receive(&mut receiver_io, true, |_| {}).await.unwrap();
        send_handle.await.unwrap().unwrap();

        // Three 128-byte blocks arrive (384 bytes); the last block is removed
        // entirely at most, so 256 bytes remain. The 0x1A bytes of blocks 1
        // and 2 are kept, which the old whole-file trim would have cut to 100.
        assert_eq!(received.len(), 256);
        assert!(received[..100].iter().all(|&b| b == 0x55));
        assert!(received[100..].iter().all(|&b| b == PAD));
    }

    #[tokio::test]
    async fn lost_synchronisation_is_fatal_and_cancels_the_sender() {
        use tokio::io::AsyncReadExt as _;

        let (mut sender_io, mut receiver_io) = tokio::io::duplex(4096);
        // Block 3 where block 1 is expected.
        sender_io.write_all(&block128(3, b"x", true)).await.unwrap();

        let error = receive(&mut receiver_io, true, |_| {}).await.unwrap_err();
        assert!(error.contains("synchronization"), "{error}");

        drop(receiver_io);
        let mut seen = Vec::new();
        sender_io.read_to_end(&mut seen).await.unwrap();
        assert!(seen.contains(&CAN), "{seen:?}");
    }

    #[tokio::test]
    async fn block_zero_before_any_data_is_not_a_duplicate() {
        let (mut sender_io, mut receiver_io) = tokio::io::duplex(4096);
        sender_io.write_all(&block128(0, b"x", true)).await.unwrap();
        let error = receive(&mut receiver_io, true, |_| {}).await.unwrap_err();
        assert!(error.contains("synchronization"), "{error}");
    }

    #[tokio::test]
    async fn endlessly_damaged_blocks_end_the_transfer() {
        let (mut sender_io, mut receiver_io) = tokio::io::duplex(8192);
        let mut bad = block128(1, b"x", true);
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        for _ in 0..MAX_RETRIES {
            sender_io.write_all(&bad).await.unwrap();
        }
        let error = receive(&mut receiver_io, true, |_| {}).await.unwrap_err();
        assert!(error.contains("damaged"), "{error}");
    }
}
