// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! YMODEM protocol implementation (YMODEM-Batch with metadata).

use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use super::{
    ACK, CAN, CRC_C, EOT, MAX_RECEIVE_BYTES, MAX_RETRIES, NAK, PAD, SOH, STX, TIMEOUT,
    check_receive_growth, crc16_ccitt, read_byte_with_timeout,
};

/// Send a file with filename and payload using YMODEM.
///
/// # Errors
/// Returns error on transmission failure, timeout, or cancellation.
pub async fn send_file<S>(
    stream: &mut S,
    filename: &str,
    data: &[u8],
    mut on_progress: impl FnMut(usize, usize),
) -> Result<usize, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 1. Wait for initial 'C'
    wait_for_char(stream, CRC_C, Duration::from_secs(30)).await?;

    // 2. Send Block 0 (Header with filename and filesize)
    send_header_block(stream, filename, data.len()).await?;

    // Receiver should ACK then send 'C'
    let ack = read_byte_with_timeout(stream, TIMEOUT).await?;
    if ack != ACK {
        return Err(format!("YMODEM header ACK missing (got {ack:#04x})"));
    }
    let c = read_byte_with_timeout(stream, TIMEOUT).await?;
    if c != CRC_C {
        return Err(format!("YMODEM data start 'C' missing (got {c:#04x})"));
    }

    // 3. Send file data blocks (1024-byte STX blocks)
    let total_bytes = data.len();
    let mut offset = 0;
    let mut block_num: u8 = 1;

    while offset < total_bytes || offset == 0 {
        let chunk_end = (offset + 1024).min(total_bytes);
        let mut block_data = data[offset..chunk_end].to_vec();
        while block_data.len() < 1024 {
            block_data.push(PAD);
        }

        let mut packet = Vec::with_capacity(1029);
        packet.push(STX);
        packet.push(block_num);
        packet.push(!block_num);
        packet.extend_from_slice(&block_data);

        let crc = crc16_ccitt(&block_data);
        packet.push((crc >> 8) as u8);
        packet.push((crc & 0xFF) as u8);

        let mut retries = 0;
        loop {
            stream
                .write_all(&packet)
                .await
                .map_err(|e| format!("YMODEM write error: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("YMODEM flush error: {e}"))?;

            let response = read_byte_with_timeout(stream, TIMEOUT).await?;
            if response == ACK {
                break;
            } else if response == CAN {
                return Err("YMODEM transfer cancelled by receiver".to_string());
            }

            retries += 1;
            if retries >= MAX_RETRIES {
                return Err(format!(
                    "YMODEM block {block_num} failed after {MAX_RETRIES} retries"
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

    // 4. Send EOT -> NAK -> EOT -> ACK -> 'C' sequence (standard YMODEM)
    stream.write_all(&[EOT]).await.ok();
    stream.flush().await.ok();

    let resp1 = read_byte_with_timeout(stream, TIMEOUT).await?;
    if resp1 == NAK {
        stream.write_all(&[EOT]).await.ok();
        stream.flush().await.ok();
        let resp2 = read_byte_with_timeout(stream, TIMEOUT).await?;
        if resp2 != ACK {
            return Err("YMODEM EOT second ACK missing".to_string());
        }
    }

    // Receiver may send 'C' for next file
    if let Ok(c) = read_byte_with_timeout(stream, Duration::from_millis(500)).await
        && c == CRC_C
    {
        // 5. Send Null Block 0 to terminate batch
        send_null_block(stream).await?;
        let _ = read_byte_with_timeout(stream, TIMEOUT).await;
    }

    Ok(total_bytes)
}

/// Outcome of parsing a block 0.
enum HeaderBlock {
    /// Complement or CRC wrong; the caller answers NAK.
    Bad,
    /// Empty file name: the sender ends the batch.
    End,
    /// File name and, when the sender gave one, the exact size.
    File(String, Option<usize>),
}

/// Refuse the transfer: two CAN bytes make the sender stop.
async fn cancel<S>(stream: &mut S)
where
    S: AsyncWrite + Unpin,
{
    stream.write_all(&[CAN, CAN]).await.ok();
    stream.flush().await.ok();
}

/// Check the received length against the size from block 0 and remove padding.
///
/// The size is only a claim of the sender. It is never used to allocate; it
/// is compared with what actually arrived. Fewer bytes mean the transfer
/// ended early. More than one block of surplus cannot be padding.
fn finish_payload(
    received: &mut Vec<u8>,
    expected_size: Option<usize>,
    last_block_len: usize,
) -> Result<(), String> {
    if let Some(size) = expected_size {
        if received.len() < size {
            return Err(format!(
                "YMODEM transfer ended early: {} of {size} announced bytes received",
                received.len()
            ));
        }
        if received.len() - size > last_block_len {
            return Err(format!(
                "YMODEM sender delivered {} bytes but announced {size}",
                received.len()
            ));
        }
        received.truncate(size);
    } else {
        // No size given: remove the padding of the last block, never more.
        let floor = received.len() - last_block_len;
        while received.len() > floor && received.last() == Some(&PAD) {
            received.pop();
        }
    }
    Ok(())
}

/// Ask for block 0 with `C` and read it.
///
/// Returns the file name and announced size, or `None` when the sender ends
/// the batch with an empty header.
async fn wait_for_block_zero<S>(stream: &mut S) -> Result<Option<(String, Option<usize>)>, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for _ in 0..MAX_RETRIES {
        stream.write_all(&[CRC_C]).await.ok();
        stream.flush().await.ok();

        let Ok(b) = read_byte_with_timeout(stream, Duration::from_secs(1)).await else {
            continue;
        };
        if b == CAN {
            return Err("YMODEM cancelled by sender".to_string());
        }
        if b == SOH || b == STX {
            match read_header_block(stream, b).await? {
                HeaderBlock::Bad => {
                    stream.write_all(&[NAK]).await.ok();
                    stream.flush().await.ok();
                }
                HeaderBlock::End => {
                    stream.write_all(&[ACK]).await.ok();
                    stream.flush().await.ok();
                    return Ok(None);
                }
                HeaderBlock::File(name, size) => {
                    if size.is_some_and(|declared| declared > MAX_RECEIVE_BYTES) {
                        cancel(stream).await;
                        return Err(format!(
                            "received file exceeds the {MAX_RECEIVE_BYTES}-byte limit"
                        ));
                    }
                    return Ok(Some((name, size)));
                }
            }
        }
    }
    Err("YMODEM timeout waiting for Block 0 header".to_string())
}

/// Receive a file using YMODEM, returning (filename, data).
///
/// Data blocks must arrive in order. A repeat of the previous block is
/// acknowledged and dropped, any other number cancels the transfer. When
/// block 0 announces a size, fewer bytes than that is an error and the
/// payload is cut to the announced size.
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
    // 1. Send 'C' until Block 0 arrives
    let Some((filename, expected_size)) = wait_for_block_zero(stream).await? else {
        return Ok((String::new(), Vec::new()));
    };

    // Acknowledge Block 0 and request file data with 'C'
    stream.write_all(&[ACK, CRC_C]).await.ok();
    stream.flush().await.ok();

    // 2. Receive file data blocks. `received` grows with what arrives; the
    // announced size is never trusted for allocation.
    let mut received = Vec::new();
    let mut expected_block: u8 = 1;
    // Payload length of the last accepted block: the most padding there can be.
    let mut last_block_len = 0usize;
    let mut rejected = 0u32;

    loop {
        let b = read_byte_with_timeout(stream, TIMEOUT).await?;
        if b == EOT {
            // Send NAK for first EOT (YMODEM standard handshake)
            stream.write_all(&[NAK]).await.ok();
            stream.flush().await.ok();

            let next_eot = read_byte_with_timeout(stream, TIMEOUT).await?;
            if next_eot != EOT {
                cancel(stream).await;
                return Err(format!(
                    "YMODEM expected the second EOT, got {next_eot:#04x}"
                ));
            }
            // Check before acknowledging, so a short file is not reported to
            // the sender as delivered.
            if let Err(e) = finish_payload(&mut received, expected_size, last_block_len) {
                cancel(stream).await;
                return Err(e);
            }
            stream.write_all(&[ACK, CRC_C]).await.ok();
            stream.flush().await.ok();
            break;
        }

        if b == CAN {
            return Err("YMODEM cancelled by sender".to_string());
        }

        if b == SOH || b == STX {
            let block_size = if b == STX { 1024 } else { 128 };
            let mut buf = vec![0u8; 2 + block_size + 2];
            super::read_block(stream, &mut buf)
                .await
                .map_err(|e| format!("YMODEM read error: {e}"))?;

            let blk = buf[0];
            let inv_blk = buf[1];
            let data = &buf[2..2 + block_size];
            let crc_bytes = &buf[2 + block_size..];

            let expected_crc = (u16::from(crc_bytes[0]) << 8) | u16::from(crc_bytes[1]);
            if inv_blk != !blk || crc16_ccitt(data) != expected_crc {
                // A sender that keeps sending damaged blocks would otherwise
                // hold the port for ever.
                rejected += 1;
                if rejected >= MAX_RETRIES {
                    cancel(stream).await;
                    return Err(format!(
                        "YMODEM block {expected_block} damaged {MAX_RETRIES} times in a row"
                    ));
                }
                stream.write_all(&[NAK]).await.ok();
                stream.flush().await.ok();
                continue;
            }
            rejected = 0;

            if blk == expected_block {
                // YMODEM pads the final block to 128 or 1024 bytes. Allow one
                // block of protocol padding beyond the payload limit.
                check_receive_growth(received.len(), data.len(), 1024)?;
                received
                    .try_reserve(data.len())
                    .map_err(|e| format!("could not reserve receive buffer: {e}"))?;
                received.extend_from_slice(data);
                last_block_len = data.len();
                stream.write_all(&[ACK]).await.ok();
                stream.flush().await.ok();
                expected_block = expected_block.wrapping_add(1);
                on_progress(received.len(), expected_size.unwrap_or(0));
            } else if blk == expected_block.wrapping_sub(1) {
                // The sender repeats a block because our ACK got lost. Answer
                // again and drop the data. A repeated block 0 also needs the
                // 'C' that starts the data phase.
                let reply: &[u8] = if blk == 0 && received.is_empty() {
                    &[ACK, CRC_C]
                } else {
                    &[ACK]
                };
                stream.write_all(reply).await.ok();
                stream.flush().await.ok();
            } else {
                // Neither the next block nor a repeat: data went missing or
                // arrived twice out of order. Appending would corrupt the file.
                cancel(stream).await;
                return Err(format!(
                    "YMODEM block sequence error (expected {expected_block}, got {blk})"
                ));
            }
        }
    }

    // 3. Read termination block 0
    if let Ok(b) = read_byte_with_timeout(stream, Duration::from_millis(500)).await
        && (b == SOH || b == STX)
    {
        let _ = read_header_block(stream, b).await;
        stream.write_all(&[ACK]).await.ok();
        stream.flush().await.ok();
    }

    Ok((filename, received))
}

async fn send_header_block<S>(stream: &mut S, filename: &str, filesize: usize) -> Result<(), String>
where
    S: AsyncWrite + Unpin,
{
    let mut payload = vec![0u8; 128];
    let name_bytes = filename.as_bytes();
    let size_str = format!("{filesize}");
    let size_bytes = size_str.as_bytes();

    // The header block has 128 bytes for the name, a separator and the
    // size; a longer name does not fit and must not be cut silently.
    if name_bytes.len() + 1 + size_bytes.len() > payload.len() {
        return Err(format!(
            "the file name '{filename}' is too long for a YMODEM header ({} bytes with the \
             size, 128 fit); rename the file",
            name_bytes.len() + 1 + size_bytes.len()
        ));
    }

    let mut cursor = 0;
    payload[cursor..cursor + name_bytes.len()].copy_from_slice(name_bytes);
    cursor += name_bytes.len();
    payload[cursor] = 0; // null separator
    cursor += 1;
    payload[cursor..cursor + size_bytes.len()].copy_from_slice(size_bytes);

    let mut packet = Vec::with_capacity(133);
    packet.push(SOH);
    packet.push(0x00);
    packet.push(0xFF);
    packet.extend_from_slice(&payload);

    let crc = crc16_ccitt(&payload);
    packet.push((crc >> 8) as u8);
    packet.push((crc & 0xFF) as u8);

    stream
        .write_all(&packet)
        .await
        .map_err(|e| format!("YMODEM header write error: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("YMODEM header flush error: {e}"))?;
    Ok(())
}

async fn send_null_block<S>(stream: &mut S) -> Result<(), String>
where
    S: AsyncWrite + Unpin,
{
    let payload = [0u8; 128];
    let mut packet = Vec::with_capacity(133);
    packet.push(SOH);
    packet.push(0x00);
    packet.push(0xFF);
    packet.extend_from_slice(&payload);

    let crc = crc16_ccitt(&payload);
    packet.push((crc >> 8) as u8);
    packet.push((crc & 0xFF) as u8);

    stream
        .write_all(&packet)
        .await
        .map_err(|e| format!("YMODEM null block write error: {e}"))?;
    stream.flush().await.ok();
    Ok(())
}

async fn read_header_block<S>(stream: &mut S, header: u8) -> Result<HeaderBlock, String>
where
    S: AsyncRead + Unpin,
{
    let block_size = if header == STX { 1024 } else { 128 };
    let mut buf = vec![0u8; 2 + block_size + 2];
    super::read_block(stream, &mut buf)
        .await
        .map_err(|e| format!("YMODEM header read error: {e}"))?;

    let payload = &buf[2..2 + block_size];
    let crc_bytes = &buf[2 + block_size..];
    let expected_crc = (u16::from(crc_bytes[0]) << 8) | u16::from(crc_bytes[1]);
    // A wrong name or size would silently produce a wrong file, so block 0
    // is checked like every other block.
    if buf[0] != 0 || buf[1] != 0xFF || crc16_ccitt(payload) != expected_crc {
        return Ok(HeaderBlock::Bad);
    }

    // Find filename null terminator
    let Some(name_end) = payload.iter().position(|&b| b == 0) else {
        return Ok(HeaderBlock::End);
    };

    let filename = String::from_utf8_lossy(&payload[..name_end]).to_string();
    if filename.is_empty() {
        return Ok(HeaderBlock::End);
    }

    let rest = &payload[name_end + 1..];
    let size = rest
        .iter()
        .position(|&b| b == 0 || b == b' ')
        .and_then(|size_end| {
            let size_str = String::from_utf8_lossy(&rest[..size_end]);
            size_str.parse::<usize>().ok()
        });

    Ok(HeaderBlock::File(filename, size))
}

async fn wait_for_char<S>(stream: &mut S, expected: u8, timeout: Duration) -> Result<(), String>
where
    S: AsyncRead + Unpin,
{
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if let Ok(b) = read_byte_with_timeout(stream, Duration::from_millis(500)).await {
            if b == expected {
                return Ok(());
            }
            if b == CAN {
                return Err("YMODEM cancelled by receiver".to_string());
            }
        }
    }
    Err(format!("YMODEM timeout waiting for {expected:#04x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_ymodem_batch_roundtrip() {
        let (mut sender_io, mut receiver_io) = tokio::io::duplex(8192);
        let filename = "firmware_v1.0.bin";
        let test_data = b"DevSerial embedded YMODEM-Batch payload testing 1234567890!";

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

    /// A data block (SOH for 128 bytes, STX for 1024) with a valid CRC.
    fn block(number: u8, payload: &[u8]) -> Vec<u8> {
        let size = if payload.len() > 128 { 1024 } else { 128 };
        let mut data = payload.to_vec();
        data.resize(size, PAD);
        let mut packet = vec![if size == 1024 { STX } else { SOH }, number, !number];
        packet.extend_from_slice(&data);
        packet.extend_from_slice(&crc16_ccitt(&data).to_be_bytes());
        packet
    }

    /// Block 0 for `name` with an announced size text.
    fn header(name: &str, size: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(name.as_bytes());
        payload.push(0);
        payload.extend_from_slice(size.as_bytes());
        payload.push(0);
        payload.resize(128, 0);
        let mut packet = vec![SOH, 0, 0xFF];
        packet.extend_from_slice(&payload);
        packet.extend_from_slice(&crc16_ccitt(&payload).to_be_bytes());
        packet
    }

    /// The batch terminator: block 0 with an empty name.
    fn null_header() -> Vec<u8> {
        header("", "")
    }

    /// Feed the whole script of the sending side, run the receiver over it and
    /// return its result together with every byte it wrote back.
    async fn run_receiver(script: &[u8]) -> (Result<(String, Vec<u8>), String>, Vec<u8>) {
        use tokio::io::AsyncReadExt as _;

        let (mut sender_io, mut receiver_io) = tokio::io::duplex(64 * 1024);
        sender_io.write_all(script).await.unwrap();
        let result = receive_file(&mut receiver_io, |_, _| {}).await;
        drop(receiver_io);
        let mut answers = Vec::new();
        sender_io.read_to_end(&mut answers).await.unwrap();
        (result, answers)
    }

    fn script(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[tokio::test]
    async fn out_of_order_block_cancels_instead_of_appending() {
        let one = vec![1u8; 1024];
        let three = vec![3u8; 1024];
        let (result, answers) = run_receiver(&script(&[
            &header("f.bin", "3072"),
            &block(1, &one),
            // Block 2 is missing.
            &block(3, &three),
        ]))
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("sequence"), "{error}");
        assert!(answers.ends_with(&[CAN, CAN]), "{answers:?}");
    }

    #[tokio::test]
    async fn repeated_block_is_acknowledged_and_dropped() {
        let one = vec![1u8; 1024];
        let two = vec![2u8; 1024];
        let (result, answers) = run_receiver(&script(&[
            &header("f.bin", "2048"),
            &block(1, &one),
            // Our ACK got lost, so the sender repeats block 1.
            &block(1, &one),
            &block(2, &two),
            &[EOT, EOT],
            &null_header(),
        ]))
        .await;
        let (name, data) = result.unwrap();
        assert_eq!(name, "f.bin");
        assert_eq!(data.len(), 2048);
        assert!(data[..1024].iter().all(|&b| b == 1));
        assert!(data[1024..].iter().all(|&b| b == 2));
        // C, then ACK C for block 0, ACK for each of the three data blocks.
        assert_eq!(answers.split(|&b| b == ACK).count() - 1, 1 + 3 + 1 + 1);
    }

    #[tokio::test]
    async fn damaged_complement_is_naked_and_the_retransmission_accepted() {
        let one = vec![9u8; 1024];
        let mut bad = block(1, &one);
        bad[2] = bad[1]; // complement equals the number: invalid
        let (result, answers) = run_receiver(&script(&[
            &header("f.bin", "1024"),
            &bad,
            &block(1, &one),
            &[EOT, EOT],
            &null_header(),
        ]))
        .await;
        assert_eq!(result.unwrap().1, one);
        assert!(answers.contains(&NAK));
    }

    #[tokio::test]
    async fn fewer_bytes_than_announced_is_an_error() {
        let one = vec![1u8; 1024];
        let (result, answers) = run_receiver(&script(&[
            &header("f.bin", "3000"),
            &block(1, &one),
            &[EOT, EOT],
        ]))
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("ended early"), "{error}");
        assert!(error.contains("3000"), "{error}");
        // The sender must not be told the file arrived.
        assert!(answers.ends_with(&[CAN, CAN]), "{answers:?}");
    }

    #[tokio::test]
    async fn announced_size_cuts_the_padding() {
        let one = vec![1u8; 1024];
        let two = vec![2u8; 1024];
        let (result, _) = run_receiver(&script(&[
            &header("f.bin", "1500"),
            &block(1, &one),
            &block(2, &two),
            &[EOT, EOT],
            &null_header(),
        ]))
        .await;
        assert_eq!(result.unwrap().1.len(), 1500);
    }

    #[tokio::test]
    async fn more_than_one_block_beyond_the_announced_size_is_an_error() {
        let chunk = vec![1u8; 1024];
        let (result, _) = run_receiver(&script(&[
            &header("f.bin", "1000"),
            &block(1, &chunk),
            &block(2, &chunk),
            &block(3, &chunk),
            &[EOT, EOT],
        ]))
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("announced"), "{error}");
    }

    #[tokio::test]
    async fn hostile_size_is_refused_without_allocating_it() {
        // 10 GiB, far above the limit. Nothing may be reserved for it: the
        // receiver gives up at block 0, before it asks for any data.
        let (result, answers) = run_receiver(&script(&[&header("big.bin", "10737418240")])).await;
        let error = result.unwrap_err();
        assert!(error.contains("limit"), "{error}");
        assert!(answers.ends_with(&[CAN, CAN]), "{answers:?}");
        assert!(!answers.contains(&ACK), "{answers:?}");
    }

    #[tokio::test]
    async fn damaged_block_zero_is_naked_and_retried() {
        let mut bad = header("f.bin", "4");
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        let (result, answers) = run_receiver(&script(&[
            &bad,
            &header("f.bin", "4"),
            &block(1, b"abcd"),
            &[EOT, EOT],
            &null_header(),
        ]))
        .await;
        assert_eq!(result.unwrap().1, b"abcd");
        assert!(answers.contains(&NAK));
    }

    #[tokio::test]
    async fn second_eot_missing_is_an_error() {
        let (result, _) = run_receiver(&script(&[
            &header("f.bin", "4"),
            &block(1, b"abcd"),
            &[EOT, ACK],
        ]))
        .await;
        assert!(result.is_err());
    }
}
