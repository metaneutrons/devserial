//! USB control-transfer encoding for common USB UART bridges.
//!
//! Protocol details were checked against mik3y/usb-serial-for-android at
//! commit 18be5076eac9609e05fc6f8eb8364c4c97a34695. The reference driver-file
//! notices are retained here: Copyright 2011-2013 Google Inc.; Copyright 2013
//! Mike Wakerly; Copyright 2014 Andreas Butti; Copyright 2020 Kai Morich.
//! See `licenses/usb-serial-for-android-MIT.txt` and `docs/usb-protocols.md`.

/// UART bridge protocol family.
#[derive(Copy, Debug, Clone, PartialEq, Eq)]
pub enum Chip {
    Cp210x,
    Ch34x,
    Ftdi,
    Cdc,
}

/// One USB control transfer. `kind` is the complete `bmRequestType` byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub kind: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub data: Vec<u8>,
    pub read_len: u16,
}

impl Chip {
    /// Encode UART configuration controls.
    ///
    /// `parity` is 0 for none, 1 for odd, or 2 for even. `stop` is 1 or 2.
    /// `flow` is 0 for none, 1 for RTS/CTS, or 2 for XON/XOFF.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid values, unsupported flow-control modes, or
    /// baud rates outside the selected bridge's encoding range.
    pub fn setup(
        self,
        interface: u8,
        baud: u32,
        bits: u8,
        parity: u8,
        stop: u8,
        flow: u8,
    ) -> Result<Vec<Control>, String> {
        validate_common(baud, bits, parity, stop, flow)?;

        match self {
            Self::Cp210x => {
                let mut controls = vec![out(0x41, 0x00, 0x0001, u16::from(interface), vec![])];
                controls.push(out(
                    0x41,
                    0x1e,
                    0,
                    u16::from(interface),
                    baud.to_le_bytes().to_vec(),
                ));
                let mut line = (u16::from(bits)) << 8;
                line |= match parity {
                    0 => 0,
                    1 => 0x0010,
                    2 => 0x0020,
                    _ => unreachable!("common validation checked parity"),
                };
                if stop == 2 {
                    line |= 0x0002;
                }
                controls.push(out(0x41, 0x03, line, u16::from(interface), vec![]));
                controls.extend(cp210x_flow(interface, flow));
                Ok(controls)
            }
            Self::Ch34x => {
                if interface != 0 {
                    return Err("CH34x exposes a single UART on interface 0".into());
                }
                if flow == 2 {
                    return Err(
                        "CH34x protocol supports no flow control or RTS/CTS, not XON/XOFF".into(),
                    );
                }
                let mut controls = vec![out(0x40, 0xa1, 0, 0, vec![])];
                controls.extend(ch34x_baud(9_600)?);
                controls.push(out(0x40, 0x9a, 0x2518, 0x00c3, vec![]));
                controls.push(out(0x40, 0xa1, 0x501f, 0xd90a, vec![]));
                controls.extend(ch34x_baud(9_600)?);
                controls.push(ch34x_signals(false, false));
                controls.extend(ch34x_baud(baud)?);
                controls.push(out(
                    0x40,
                    0x9a,
                    0x2518,
                    ch34x_line(bits, parity, stop),
                    vec![],
                ));
                controls.push(out(
                    0x40,
                    0x9a,
                    0x2727,
                    if flow == 1 { 0x0101 } else { 0x0000 },
                    vec![],
                ));
                Ok(controls)
            }
            Self::Ftdi => {
                if !(7..=8).contains(&bits) {
                    return Err(
                        "FT232R/FT231X/FT230X configuration supports 7 or 8 data bits".into(),
                    );
                }
                let (baud_value, baud_index) = ftdi_baud(baud, interface)?;
                let port = u16::from(interface) + 1;
                let mut line = u16::from(bits);
                line |= match parity {
                    0 => 0,
                    1 => 0x0100,
                    2 => 0x0200,
                    _ => unreachable!("common validation checked parity"),
                };
                if stop == 2 {
                    line |= 0x1000;
                }
                let mut controls = vec![out(0x40, 0x03, baud_value, baud_index, vec![])];
                controls.push(out(0x40, 0x04, line, port, vec![]));
                let (flow_value, flow_index) = match flow {
                    0 => (0, port),
                    1 => (0, port | 0x0100),
                    2 => (0x1311, port | 0x0400),
                    _ => unreachable!("common validation checked flow"),
                };
                controls.push(out(0x40, 0x02, flow_value, flow_index, vec![]));
                Ok(controls)
            }
            Self::Cdc => {
                if flow != 0 {
                    return Err(
                        "CDC ACM has no standard control request for RTS/CTS or XON/XOFF".into(),
                    );
                }
                let mut data = baud.to_le_bytes().to_vec();
                data.push(if stop == 1 { 0 } else { 2 });
                data.push(parity);
                data.push(bits);
                Ok(vec![out(0x21, 0x20, 0, u16::from(interface), data)])
            }
        }
    }

    /// Encode DTR and RTS state changes.
    #[must_use]
    pub fn signals(self, interface: u8, dtr: bool, rts: bool) -> Vec<Control> {
        match self {
            Self::Cp210x => {
                let value =
                    (if dtr { 0x0101 } else { 0x0100 }) | (if rts { 0x0202 } else { 0x0200 });
                vec![out(0x41, 0x07, value, u16::from(interface), vec![])]
            }
            Self::Ch34x => vec![ch34x_signals(dtr, rts)],
            Self::Ftdi => {
                let value =
                    (if dtr { 0x0101 } else { 0x0100 }) | (if rts { 0x0202 } else { 0x0200 });
                vec![out(0x40, 0x01, value, u16::from(interface) + 1, vec![])]
            }
            Self::Cdc => vec![out(
                0x21,
                0x22,
                u16::from(dtr) | (u16::from(rts) << 1),
                u16::from(interface),
                vec![],
            )],
        }
    }

    /// Encode a break-state change when the device protocol is stateless here.
    ///
    /// `CH34x` and `FTDI` require preserving existing UART configuration during a
    /// read-modify-write operation. This API has no state input for that data.
    ///
    /// # Errors
    ///
    /// Returns an error for `CH34x` and `FTDI`, whose break requests require
    /// existing register or line-coding state.
    pub fn send_break(self, interface: u8, enabled: bool) -> Result<Vec<Control>, String> {
        match self {
            Self::Cp210x => Ok(vec![out(
                0x41,
                0x05,
                u16::from(enabled),
                u16::from(interface),
                vec![],
            )]),
            Self::Cdc => Ok(vec![out(
                0x21,
                0x23,
                if enabled { 0xffff } else { 0 },
                u16::from(interface),
                vec![],
            )]),
            Self::Ch34x => Err(
                "CH34x break is a read-modify-write operation; use ch34x_break_read and ch34x_break".into(),
            ),
            Self::Ftdi => Err(
                "FTDI break shares SET_DATA with line coding; use ftdi_break with the current line config".into(),
            ),
        }
    }

    /// Decode an input transfer. FTDI prepends two modem-status bytes to each
    /// USB packet, so those bytes are removed at every packet boundary.
    ///
    /// # Errors
    ///
    /// Returns an error if an FTDI packet size is smaller than two bytes or a
    /// packet fragment is too short to contain its status header.
    pub fn decode(self, packet_size: usize, bytes: &[u8]) -> Result<Vec<u8>, String> {
        if self != Self::Ftdi {
            return Ok(bytes.to_vec());
        }
        if packet_size < 2 {
            return Err("FTDI packet size must be at least 2 bytes for its status header".into());
        }
        let mut decoded = Vec::with_capacity(bytes.len());
        for packet in bytes.chunks(packet_size) {
            if packet.len() < 2 {
                return Err(format!(
                    "malformed FTDI packet: {} byte(s), expected at least 2 status bytes",
                    packet.len()
                ));
            }
            decoded.extend_from_slice(&packet[2..]);
        }
        Ok(decoded)
    }
}

/// Build an FTDI `SET_DATA` request while preserving the caller's line coding.
///
/// The `line` value is the existing `SET_DATA` `wValue`, excluding its break bit.
#[must_use]
pub fn ftdi_break(line: u16, interface: u8, enabled: bool) -> Control {
    let value = if enabled {
        line | 0x4000
    } else {
        line & !0x4000
    };
    out(0x40, 0x04, value, u16::from(interface) + 1, vec![])
}

/// Build the `CH34x` register read needed before changing its break state.
#[must_use]
pub const fn ch34x_break_read() -> Control {
    input(0xc0, 0x95, 0x1805, 0, 2)
}

/// Build the `CH34x` break-state register write from the two-byte read result.
///
/// The device uses active-low bits 0 of the low byte and 6 of the high byte.
#[must_use]
pub fn ch34x_break(registers: [u8; 2], enabled: bool) -> Control {
    let mut low = registers[0];
    let mut high = registers[1];
    if enabled {
        low &= !0x01;
        high &= !0x40;
    } else {
        low |= 0x01;
        high |= 0x40;
    }
    let value = (u16::from(high) << 8) | u16::from(low);
    out(0x40, 0x9a, 0x1805, value, vec![])
}

const fn out(kind: u8, request: u8, value: u16, index: u16, data: Vec<u8>) -> Control {
    Control {
        kind,
        request,
        value,
        index,
        read_len: 0,
        data,
    }
}

const fn input(kind: u8, request: u8, value: u16, index: u16, read_len: u16) -> Control {
    Control {
        kind,
        request,
        value,
        index,
        data: vec![],
        read_len,
    }
}

fn validate_common(baud: u32, bits: u8, parity: u8, stop: u8, flow: u8) -> Result<(), String> {
    if baud == 0 {
        return Err("baud rate must be greater than zero".into());
    }
    if !(5..=8).contains(&bits) {
        return Err("data bits must be between 5 and 8".into());
    }
    if parity > 2 {
        return Err("parity must be 0 (none), 1 (odd), or 2 (even)".into());
    }
    if stop != 1 && stop != 2 {
        return Err("stop bits must be 1 or 2".into());
    }
    if flow > 2 {
        return Err("flow must be 0 (none), 1 (RTS/CTS), or 2 (XON/XOFF)".into());
    }
    Ok(())
}

fn cp210x_flow(interface: u8, flow: u8) -> Vec<Control> {
    let mut controls = Vec::new();
    let mut config = vec![0; 16];
    match flow {
        0 => {}
        1 => {
            config[0] |= 0x08; // CTS input
            config[4] |= 0x80; // RTS output
        }
        2 => {
            controls.push(out(
                0x41,
                0x19,
                0,
                u16::from(interface),
                vec![0, 0, 0, 0, 0x11, 0x13],
            ));
            config[4] |= 0x03;
            config[7] |= 0x80;
            config[8] = 128;
            config[12] = 128;
        }
        _ => unreachable!("common validation checked flow"),
    }
    controls.push(out(0x41, 0x13, 0, u16::from(interface), config));
    if flow == 2 {
        controls.push(out(0x41, 0x09, 0, u16::from(interface), vec![]));
    }
    controls
}

const fn ch34x_signals(dtr: bool, rts: bool) -> Control {
    let outputs = (if dtr { 0x20u16 } else { 0 }) | (if rts { 0x40u16 } else { 0 });
    out(0x40, 0xa4, !outputs, 0, vec![])
}

fn ch34x_line(bits: u8, parity: u8, stop: u8) -> u16 {
    let data_bits = match bits {
        5 => 0,
        6 => 1,
        7 => 2,
        8 => 3,
        _ => unreachable!("common validation checked data bits"),
    };
    0x00c0
        | data_bits
        | match parity {
            0 => 0,
            1 => 0x0008,
            2 => 0x0018,
            _ => unreachable!("common validation checked parity"),
        }
        | if stop == 2 { 0x0004 } else { 0 }
}

fn ch34x_baud(baud: u32) -> Result<Vec<Control>, String> {
    let (factor, mut divisor) = match baud {
        921_600 => (0xf300u64, 7u64),
        307_200 => (0xd900u64, 7u64),
        _ => {
            let mut factor = 1_532_620_800u64 / u64::from(baud);
            let mut divisor = 3u64;
            while factor > 0xfff0 && divisor > 0 {
                factor >>= 3;
                divisor -= 1;
            }
            if factor > 0xfff0 {
                return Err(format!("CH34x does not support baud rate {baud}"));
            }
            factor = 0x1_0000 - factor;
            (factor, divisor)
        }
    };
    divisor |= 0x0080;
    let first_index = u16::try_from((factor & 0xff00) | divisor)
        .map_err(|_| "CH34x baud divisor exceeds register width".to_string())?;
    let second_index = u16::try_from(factor & 0xff)
        .map_err(|_| "CH34x baud fraction exceeds register width".to_string())?;
    Ok(vec![
        out(0x40, 0x9a, 0x1312, first_index, vec![]),
        out(0x40, 0x9a, 0x0f2c, second_index, vec![]),
    ])
}

fn ftdi_baud(baud: u32, interface: u8) -> Result<(u16, u16), String> {
    let baud = u64::from(baud);
    let (divisor, subdivisor, effective) = if baud > 3_500_000 {
        return Err("FTDI baud rate exceeds 3.5 Mbaud".into());
    } else if baud >= 2_500_000 {
        (0u64, 0u64, 3_000_000u64)
    } else if baud >= 1_750_000 {
        (1u64, 0u64, 2_000_000u64)
    } else {
        let rounded = (48_000_000u64 / baud + 1) >> 1;
        let subdivisor = rounded & 0x07;
        let divisor = rounded >> 3;
        if divisor > 0x3fff {
            return Err("FTDI baud rate is too low".into());
        }
        let denominator = (divisor << 3) + subdivisor;
        let effective = (48_000_000u64 / denominator + 1) >> 1;
        (divisor, subdivisor, effective)
    };
    let deviation = effective.abs_diff(baud);
    if deviation * 1_000 >= baud * 31 {
        return Err("FTDI baud rate deviation is 3.1% or higher".into());
    }

    let mut value = u16::try_from(divisor)
        .map_err(|_| "FTDI baud divisor exceeds register width".to_string())?;
    let mut index = 0u16;
    match subdivisor {
        0 => {}
        4 => value |= 0x4000,
        2 => value |= 0x8000,
        1 => value |= 0xc000,
        3 => index |= 1,
        5 => {
            value |= 0x4000;
            index |= 1;
        }
        6 => {
            value |= 0x8000;
            index |= 1;
        }
        7 => {
            value |= 0xc000;
            index |= 1;
        }
        _ => unreachable!("subdivisor is in 0..=7"),
    }
    if interface != 0 {
        index = (index << 8) | (u16::from(interface) + 1);
    }
    Ok((value, index))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(kind: u8, request: u8, value: u16, index: u16, data: &[u8]) -> Control {
        Control {
            kind,
            request,
            value,
            index,
            data: data.to_vec(),
            read_len: 0,
        }
    }

    #[test]
    fn cp210x_setup_has_golden_line_and_baud_bytes() {
        let got = Chip::Cp210x.setup(2, 115_200, 8, 0, 1, 0).unwrap();
        assert_eq!(
            got,
            vec![
                c(0x41, 0x00, 1, 2, &[]),
                c(0x41, 0x1e, 0, 2, &[0x00, 0xc2, 0x01, 0x00]),
                c(0x41, 0x03, 0x0800, 2, &[]),
                c(0x41, 0x13, 0, 2, &[0; 16]),
            ]
        );
    }

    #[test]
    fn cp210x_encodes_parity_two_stops_and_both_flow_modes() {
        let hw = Chip::Cp210x.setup(0, 57_600, 7, 2, 2, 1).unwrap();
        assert_eq!(hw[2], c(0x41, 0x03, 0x0722, 0, &[]));
        assert_eq!(hw[3].data[0], 0x08);
        assert_eq!(hw[3].data[4], 0x80);

        let sw = Chip::Cp210x.setup(0, 9_600, 8, 1, 1, 2).unwrap();
        assert_eq!(sw[3], c(0x41, 0x19, 0, 0, &[0, 0, 0, 0, 0x11, 0x13]));
        assert_eq!(sw[4].data[4], 0x03);
        assert_eq!(sw[4].data[7], 0x80);
        assert_eq!(sw[4].data[8], 128);
        assert_eq!(sw[4].data[12], 128);
        assert_eq!(sw[5], c(0x41, 0x09, 0, 0, &[]));
    }

    #[test]
    fn cp210x_signals_and_break_are_exact() {
        assert_eq!(
            Chip::Cp210x.signals(3, true, false),
            vec![c(0x41, 7, 0x0301, 3, &[])]
        );
        assert_eq!(
            Chip::Cp210x.signals(3, true, true),
            vec![c(0x41, 7, 0x0303, 3, &[])]
        );
        assert_eq!(
            Chip::Cp210x.send_break(3, true).unwrap(),
            vec![c(0x41, 5, 1, 3, &[])]
        );
        assert_eq!(
            Chip::Cp210x.send_break(3, false).unwrap(),
            vec![c(0x41, 5, 0, 3, &[])]
        );
    }

    #[test]
    fn ch34x_setup_has_golden_baud_and_configuration_controls() {
        let got = Chip::Ch34x.setup(0, 115_200, 8, 0, 1, 0).unwrap();
        assert_eq!(got[0], c(0x40, 0xa1, 0, 0, &[]));
        assert_eq!(got[1], c(0x40, 0x9a, 0x1312, 0xb282, &[]));
        assert_eq!(got[2], c(0x40, 0x9a, 0x0f2c, 0x000c, &[]));
        assert_eq!(got[3], c(0x40, 0x9a, 0x2518, 0x00c3, &[]));
        assert_eq!(got[8], c(0x40, 0x9a, 0x1312, 0xcc83, &[]));
        assert_eq!(got[9], c(0x40, 0x9a, 0x0f2c, 0x0008, &[]));
        assert_eq!(got[10], c(0x40, 0x9a, 0x2518, 0x00c3, &[]));
        assert_eq!(got[11], c(0x40, 0x9a, 0x2727, 0, &[]));
    }

    #[test]
    fn ch34x_special_baud_rates_and_line_modes() {
        let fast = ch34x_baud(921_600).unwrap();
        assert_eq!(
            fast,
            vec![
                c(0x40, 0x9a, 0x1312, 0xf387, &[]),
                c(0x40, 0x9a, 0x0f2c, 0, &[]),
            ]
        );
        assert_eq!(ch34x_line(5, 1, 2), 0x00cc);
        assert_eq!(ch34x_line(7, 2, 1), 0x00da);
        let flow = Chip::Ch34x.setup(0, 115_200, 8, 0, 1, 1).unwrap();
        assert_eq!(flow.last().unwrap(), &c(0x40, 0x9a, 0x2727, 0x0101, &[]));
    }

    #[test]
    fn ch34x_signals_are_active_low() {
        assert_eq!(
            Chip::Ch34x.signals(0, false, false),
            vec![c(0x40, 0xa4, 0xffff, 0, &[])]
        );
        assert_eq!(
            Chip::Ch34x.signals(0, true, true),
            vec![c(0x40, 0xa4, 0xff9f, 0, &[])]
        );
    }

    #[test]
    fn ch34x_break_read_and_write_preserve_other_register_bits() {
        assert_eq!(
            ch34x_break_read(),
            Control {
                kind: 0xc0,
                request: 0x95,
                value: 0x1805,
                index: 0,
                data: vec![],
                read_len: 2,
            }
        );
        assert_eq!(
            ch34x_break([0xa5, 0x7f], true),
            c(0x40, 0x9a, 0x1805, 0x3fa4, &[])
        );
        assert_eq!(
            ch34x_break([0xa4, 0x3e], false),
            c(0x40, 0x9a, 0x1805, 0x7ea5, &[])
        );
    }

    #[test]
    fn ftdi_setup_and_signals_are_golden() {
        let got = Chip::Ftdi.setup(0, 115_200, 8, 0, 1, 0).unwrap();
        assert_eq!(
            got,
            vec![
                c(0x40, 0x03, 0x001a, 0, &[]),
                c(0x40, 0x04, 0x0008, 1, &[]),
                c(0x40, 0x02, 0, 1, &[]),
            ]
        );
        assert_eq!(
            Chip::Ftdi.signals(1, true, false),
            vec![c(0x40, 1, 0x0301, 2, &[])]
        );
        let flow = Chip::Ftdi.setup(0, 115_200, 7, 1, 2, 2).unwrap();
        assert_eq!(flow[1], c(0x40, 0x04, 0x1107, 1, &[]));
        assert_eq!(flow[2], c(0x40, 0x02, 0x1311, 0x0401, &[]));
    }

    #[test]
    fn ftdi_break_preserves_line_config_and_uses_set_data() {
        assert_eq!(ftdi_break(0x1107, 0, true), c(0x40, 0x04, 0x5107, 1, &[]));
        assert_eq!(ftdi_break(0x5107, 1, false), c(0x40, 0x04, 0x1107, 2, &[]));
    }

    #[test]
    fn ftdi_baud_rate_tolerance_is_checked() {
        assert!(ftdi_baud(1_950_000, 0).is_ok());
        assert!(ftdi_baud(1_750_000, 0).is_err());
        assert!(ftdi_baud(3_500_000, 0).is_err());
        assert!(ftdi_baud(115_200, 0).is_ok());
        assert!(ftdi_baud(100, 0).is_err());
    }

    #[test]
    fn ftdi_fractional_baud_selection_includes_nonzero_interface() {
        let (value, index) = ftdi_baud(115_200, 1).unwrap();
        assert_eq!(value, 0x001a);
        assert_eq!(index, 2);

        assert_eq!(ftdi_baud(14_400, 0).unwrap(), (0x00d0, 1));
        assert_eq!(ftdi_baud(14_400, 1).unwrap(), (0x00d0, 0x0102));
    }

    #[test]
    fn cdc_setup_signals_and_break_use_class_interface_requests() {
        assert_eq!(
            Chip::Cdc.setup(4, 9_600, 7, 2, 2, 0).unwrap(),
            vec![c(0x21, 0x20, 0, 4, &[0x80, 0x25, 0, 0, 2, 2, 7]),]
        );
        assert_eq!(
            Chip::Cdc.signals(4, true, false),
            vec![c(0x21, 0x22, 1, 4, &[])]
        );
        assert_eq!(
            Chip::Cdc.signals(4, true, true),
            vec![c(0x21, 0x22, 3, 4, &[])]
        );
        assert_eq!(
            Chip::Cdc.send_break(4, true).unwrap(),
            vec![c(0x21, 0x23, 0xffff, 4, &[])]
        );
    }

    #[test]
    fn ftdi_decode_strips_status_for_every_full_and_partial_packet() {
        let raw = [0x01, 0x60, b'a', b'b', b'c', 0x02, 0x60, b'd', b'e'];
        assert_eq!(Chip::Ftdi.decode(5, &raw).unwrap(), b"abcde");
        assert_eq!(
            Chip::Ftdi
                .decode(5, &[0x01, 0x60, b'a', b'b', b'c', 0x02, 0x60])
                .unwrap(),
            b"abc"
        );
        assert_eq!(
            Chip::Ftdi.decode(2, &[0x01, 0x60, 0x02, 0x60]).unwrap(),
            b""
        );
        assert_eq!(Chip::Ftdi.decode(64, &[]).unwrap(), b"");
    }

    #[test]
    fn malformed_ftdi_packets_are_rejected() {
        assert!(Chip::Ftdi.decode(1, &[0x01]).is_err());
        assert!(Chip::Ftdi.decode(64, &[0x01]).is_err());
        assert!(Chip::Ftdi.decode(0, &[]).is_err());
    }

    #[test]
    fn non_ftdi_decode_preserves_bytes_without_packet_assumptions() {
        assert_eq!(Chip::Cdc.decode(0, &[0, 1, 0xff]).unwrap(), [0, 1, 0xff]);
    }

    #[test]
    fn unsupported_parameters_are_explicit_errors() {
        assert!(Chip::Ch34x.setup(1, 9_600, 8, 0, 1, 0).is_err());
        assert!(Chip::Ch34x.setup(0, 9_600, 8, 0, 1, 2).is_err());
        assert!(Chip::Cdc.setup(0, 9_600, 8, 0, 1, 1).is_err());
        assert!(Chip::Ftdi.setup(0, 9_600, 6, 0, 1, 0).is_err());
        assert!(Chip::Ch34x.send_break(0, true).is_err());
        assert!(Chip::Ftdi.send_break(0, true).is_err());
        assert!(Chip::Cdc.setup(0, 0, 8, 0, 1, 0).is_err());
        assert!(Chip::Cdc.setup(0, 9_600, 8, 3, 1, 0).is_err());
        assert!(Chip::Cdc.setup(0, 9_600, 8, 0, 3, 0).is_err());
    }
}
