// SPDX-License-Identifier: GPL-3.0-or-later
// Deterministic peer for the iPad service ABI. Never opens a device.
use super::{MAX_IO, Port, discover, is_usb, ports};
use crate::config::PortConfig;
use std::io;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Attachment = ([u64; 5], Vec<u8>);
static ATTACHED: Mutex<Vec<Attachment>> = Mutex::new(Vec::new());
static TX: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
static CONTROL: Mutex<Vec<[u64; 5]>> = Mutex::new(Vec::new());

pub(super) struct Connection(Mutex<bool>);

pub(super) fn enumerate(mut visit: impl FnMut(Connection, [u64; 5], &[u8])) -> io::Result<()> {
    for (info, serial) in ATTACHED.lock().map_err(|_| io::ErrorKind::Other)?.iter() {
        visit(Connection(Mutex::new(false)), *info, serial);
    }
    Ok(())
}

impl Connection {
    pub(super) fn call(
        &self,
        selector: u32,
        params: Option<&[u64; 5]>,
        input: &[u8],
        output: &mut [u8],
    ) -> io::Result<usize> {
        match selector {
            1 => {
                CONTROL.lock().unwrap().push(*params.unwrap());
                Ok(output.len())
            }
            2 => {
                let mut sent = self.0.lock().unwrap();
                if *sent {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                *sent = true;
                drop(sent);
                output[..5].copy_from_slice(b"hello");
                Ok(5)
            }
            3 => {
                TX.lock().unwrap().push(input.to_vec());
                Ok(0)
            }
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_identity_control_and_bounded_stream() {
    let attach = |id, serial: &[u8]| ([0x10c4, 0xea60, 0, 64, id], serial.to_vec());
    let set = |devices| *ATTACHED.lock().unwrap() = devices;
    set(vec![
        ([0x1234, 0x4444, 0, 64, 1], vec![]),
        ([0x0403, 0x6001, 0, 0, 2], vec![]),
    ]);
    assert_eq!(ports(), Vec::<String>::new());
    set(vec![attach(42, b"board_A"), attach(99, b"board_A")]);
    assert!(discover().is_err());
    set(vec![attach(42, b"")]);
    let first = ports().remove(0);
    set(vec![attach(43, b"")]);
    assert_ne!(first, ports()[0]);
    assert!(Port::open(&first, &PortConfig::default()).is_err());
    set(vec![attach(42, b"board_A")]);
    let name = ports().remove(0);
    assert!(is_usb(&name));
    set(vec![attach(43, b"board_A")]);
    let config = PortConfig::default();
    let mut device = Port::open(&name, &config).unwrap();
    device.reconfigure(&config).unwrap();
    device.set_dtr(true).unwrap();
    device.set_rts(true).unwrap();
    device.send_break(1).unwrap();
    assert!(device.send_break(0).is_err());
    assert!(CONTROL.lock().unwrap().len() >= 6);
    let mut bytes = [0; 5];
    device.read_exact(&mut bytes[..2]).await.unwrap();
    device.read_exact(&mut bytes[2..]).await.unwrap();
    assert_eq!(&bytes, b"hello");
    assert_eq!(
        device.read(&mut bytes).await.unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    device.write_all(&vec![0xab; MAX_IO + 1]).await.unwrap();
    device.flush().await.unwrap();
    device.shutdown().await.unwrap();
    assert_eq!(
        TX.lock().unwrap().iter().map(Vec::len).collect::<Vec<_>>(),
        [MAX_IO, 1]
    );

    // Exercise every allowed product through discovery and the service ABI.
    for (vid, pid) in [
        (0x0403, 0x6001),
        (0x0403, 0x6015),
        (0x1a86, 0x7523),
        (0x1a86, 0x5523),
        (0x2e8a, 10),
        (0x10c4, 0xea60),
    ] {
        set(vec![([vid, pid, 0, 64, 100], vec![])]);
        let mut port = Port::open(&ports()[0], &config).unwrap();
        if vid == 0x2e8a {
            assert_eq!(CONTROL.lock().unwrap().last(), Some(&[0x21, 0x22, 1, 0, 0]));
        }
        port.set_dtr(true).unwrap();
        port.set_rts(false).unwrap();
        port.send_break(1).unwrap();
        let mut frame = [0; 5];
        let n = port.read(&mut frame).await.unwrap();
        assert_eq!(
            &frame[..n],
            if vid == 0x0403 {
                &b"llo"[..]
            } else {
                &b"hello"[..]
            }
        );
    }
}
