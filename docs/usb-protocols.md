# USB UART control protocols

`src/usb_protocol.rs` is a dependency-free encoder for USB control requests
used by CP2102/CP2102N/CP2104, CH340/CH341, FT232R/FT231X/FT230X, and CDC ACM
serial devices. A `Control` stores the complete USB `bmRequestType` byte in
`kind`, followed by `bRequest`, `wValue`, `wIndex`, an OUT payload, or an IN
payload length. This module does not claim interfaces, move bulk data, or issue
transfers. The USB backend must execute the returned controls in order.

## Reference and notices

Protocol behavior was checked against
[mik3y/usb-serial-for-android](https://github.com/mik3y/usb-serial-for-android)
at pinned revision
[`18be5076eac9609e05fc6f8eb8364c4c97a34695`](https://github.com/mik3y/usb-serial-for-android/tree/18be5076eac9609e05fc6f8eb8364c4c97a34695).
Relevant files are `Cp21xxSerialDriver.java`, `Ch34xSerialDriver.java`,
`FtdiSerialDriver.java`, and `CdcAcmSerialDriver.java`. Their source headers
identify Copyright 2011-2013 Google Inc. and Copyright 2013 Mike Wakerly for
the CP21xx and CDC drivers, Copyright 2014 Andreas Butti for CH34x, and
Copyright 2011-2013 Google Inc., Copyright 2013 Mike Wakerly, and Copyright
2020 Kai Morich for FTDI. The project distributes these sources under MIT.
The complete upstream license text is preserved at
[`licenses/usb-serial-for-android-MIT.txt`](../licenses/usb-serial-for-android-MIT.txt).

The Rust module expresses control fields independently and keeps the upstream
file notices in its module header. CH34x initialization follows the upstream
write sequence. Its register-read checks are omitted because this API has no
field for the expected response bytes. The USB backend should still check the
transfer result and exact requested read lengths.

## Encoded settings

| Family | Setup | Flow control | Break |
| --- | --- | --- | --- |
| CP210x | UART enable, 32-bit little-endian baud, line control | None, RTS/CTS, XON/XOFF | Direct vendor request |
| CH34x | Initialization writes, divisor pair, line register | None, RTS/CTS | Stateful helpers encode the required register read and read-modify-write |
| FTDI | Baud divisor, line coding, flow request | None, RTS/CTS, XON/XOFF | `ftdi_break` preserves caller-provided line coding in `SET_DATA` |
| CDC ACM | Seven-byte CDC line coding | None; standard class controls do not encode the requested RTS/CTS or XON/XOFF modes | Standard `SEND_BREAK` request |

Common input values are checked before encoding. Data bits are 5 through 8
except FTDI, which follows the reference driver's 7/8-bit support. Parity is
none, odd, or even. Stop bits are one or two. Zero baud and unsupported flow
modes return an error.

The FTDI baud divisor is rounded using the USB-serial-for-android calculation
and rejected when the effective baud differs by 3.1 percent or more. CH34x
uses its divisor algorithm and its dedicated 307200 and 921600 baud encodings.
CP210x and CDC ACM receive the requested baud as a 32-bit little-endian value.

`decode` passes bytes through for CP210x, CH34x, and CDC ACM. FTDI input has a
two-byte modem-status prefix on each USB packet. The decoder strips that prefix
at each `packet_size` boundary and returns an error if any packet fragment has
fewer than two bytes.

`send_break` handles CP210x and CDC ACM directly. For CH34x, first execute
`ch34x_break_read`, then pass the two returned bytes to `ch34x_break` with the
desired state. For FTDI, pass the current `SET_DATA` line-coding value to
`ftdi_break`. The helpers preserve unrelated CH34x register bits and FTDI line
settings.

The requested single-channel FT232R/FT231X/FT230X devices use the FTDI
fractional-divisor selector in `wIndex`. When a nonzero FTDI port number is
passed, the encoder uses the multi-port layout, placing the fractional selector
in the high byte and the 1-based port number in the low byte. The USB backend
should pass the logical FTDI port number, which is zero for a single-channel
device. The required `setup` API has no multi-port flag, so port zero on an
unrequested multi-port FTDI model cannot be distinguished from a single-channel
device. The requested FT232R/X models are single-channel.

## Standalone tests

Run the protocol tests without Cargo or project dependencies with

```sh
rustc --edition 2024 --test src/usb_protocol.rs -o /tmp/usb-protocol-tests
/tmp/usb-protocol-tests
```
