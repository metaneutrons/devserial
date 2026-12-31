// SPDX-License-Identifier: GPL-3.0-or-later
#[path = "../../src/usb_protocol.rs"]
mod usb_protocol;
use usb_protocol::*;

unsafe extern "C" {
    fn allowed(
        vid: u16,
        pid: u16,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        input: *const u8,
        size: u16,
        read_len: u16,
    ) -> bool;
}

#[test]
fn rust_commands_pass_the_driver_filter() {
    for (vid, pid, chip) in [
        (0x10c4, 0xea60, Chip::Cp210x),
        (0x1a86, 0x7523, Chip::Ch34x),
        (0x1a86, 0x5523, Chip::Ch34x),
        (0x0403, 0x6001, Chip::Ftdi),
        (0x0403, 0x6015, Chip::Ftdi),
        (0x2e8a, 10, Chip::Cdc),
    ] {
        let check = |c: Control| {
            let accepts = |v, p, r| {
                // SAFETY: the C++ predicate borrows the payload only during this call.
                unsafe {
                    allowed(
                        v,
                        p,
                        c.kind,
                        r,
                        c.value,
                        c.index,
                        c.data.as_ptr(),
                        c.data.len().try_into().unwrap(),
                        c.read_len,
                    )
                }
            };
            assert!(accepts(vid, pid, c.request), "{chip:?}: {c:?}");
            assert!(!accepts(0, 0, c.request));
            assert!(!accepts(vid, pid, 0xff));
        };
        let mut valid = 0;
        for baud in [9600, 115200, 307200, 921600, 1000000] {
            for bits in 5..=8 {
                for parity in 0..=2 {
                    for stop in 1..=2 {
                        for flow in 0..=2 {
                            if let Ok(ops) = chip.setup(0, baud, bits, parity, stop, flow) {
                                valid += 1;
                                for c in ops {
                                    if chip == Chip::Ftdi && c.request == 4 {
                                        check(ftdi_break(c.value, 0, true));
                                        check(ftdi_break(c.value, 0, false));
                                    }
                                    check(c);
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(valid > 0);
        for state in [false, true] {
            for rts in [false, true] {
                chip.signals(0, state, rts).into_iter().for_each(check);
            }
            match chip {
                Chip::Ch34x => {
                    check(ch34x_break_read());
                    check(ch34x_break([0xa5, 0x7f], state));
                }
                Chip::Ftdi => (),
                _ => chip
                    .send_break(0, state)
                    .unwrap()
                    .into_iter()
                    .for_each(check),
            }
        }
    }
}
