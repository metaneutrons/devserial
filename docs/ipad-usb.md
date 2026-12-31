# Direct USB serial on iPad

This opt-in build is for development on an iPad with an M-series chip, iPadOS 18 or later and a suitable provisioning profile. It is not approved for distribution. The ordinary `ios/project.yml` build retains the network and demo paths and uses no DriverKit entitlement. The iPhone does not run this driver. See [Apple's iPadOS driver guide](https://developer.apple.com/documentation/driverkit/creating-drivers-for-ipados) and [USBDriverKit](https://developer.apple.com/documentation/usbdriverkit).

## Build

On an Apple silicon Mac, install Xcode with the DriverKit and iOS SDKs, XcodeGen, and the repository's Rust toolchain. From the repository root run

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
xcodegen generate --spec ios/usb.yml
xcodebuild -project ios/devserialUSB.xcodeproj -scheme devserialUSB \
  -configuration Debug -destination 'generic/platform=iOS' \
  -derivedDataPath target/ipad-usb CODE_SIGNING_ALLOWED=NO build
```

This checks compilation and embedding. Installation requires a signed build. Open `ios/devserialUSB.xcodeproj`, select the app scheme and a physical iPad, and verify both targets' capabilities, Team ID and provisioning profiles. The optional project shares the app identifier and data container with the normal build. Back up captures before switching installations. The regular project and the USB project are generated separately. Do not edit the generated projects.

Check the [submission status](apple-driverkit-request.md) before a follow-up request. Do not add a wildcard USB match. No entitlement was requested or granted by generating this project.

## Use

1. Allow the driver under Settings → General → Drivers on the iPad. Connect an adapter, using a powered hub if necessary.
2. Choose USB on the connection screen, then select the detected adapter. Set the baud rate and framing to match the attached board.
3. Start with a passive capture. Verify incoming text or raw bytes before sending a command. DTR and RTS can reset a board or put it into its bootloader. For Pico USB stdio, opening the port asserts DTR because the [Pico SDK](https://github.com/raspberrypi/pico-sdk/blob/master/src/rp2_common/pico_stdio_usb/include/pico/stdio_usb.h) normally requires it. Avoid 1,200 baud on boards that use it for bootloader entry.
4. To release a local adapter, close the monitor. Opening the demo or relaunching the app must not reopen USB ports from an earlier process.

The transport supports the six pairs in the development matrix. CDC ACM support is limited to the specified Pico USB stdio layout. An adapter sold under the same chip name with a different vendor or product ID will not match. Serial transfers use paths in the daemon's environment. There is no local ESP flashing backend for iPad.

The app never switches to a different port name after a disconnect. A serial-less device gets a temporary attachment ID and requires a new selection after unplugging. A readable serial number can allow the same port to reappear. Duplicate identifiers are rejected during enumeration. A serial number is not proof of device authenticity. Reconnect only trusted adapters. Never resend a command automatically after an uncertain write.

## Design

`ios/Driver` contains the DriverKit service and same-team user client. `ios/App/USBClient.c` owns the IOKit boundary. `src/usb_ipad.rs` validates identities, keeps the service connection alive, controls UART setup and passes bytes into the existing port manager. The ordinary app links inert C functions. No direct USB access occurs in Swift. The shared in-process daemon provides terminal emulation, recording, history, file transfer and connection state. The [protocol notes](usb-protocols.md) document encoding and licence provenance.

## Verification

Run the protocol and transport tests from the project root.

```sh
bash scripts/ios/test-usb.sh
cargo test --locked --all-features --lib usb_
cargo clippy --locked --all-features --all-targets -- -D warnings
python3 scripts/ios/check-usb.py --app target/ipad-usb/Build/Products/Debug-iphoneos/devserial.app
```

For a simulator-only UI check, generate the normal project, add `-D DS_USB_DRIVER` to Other Swift Flags in a debug simulator build and launch with `--usb`. This opens the empty USB pane on iPad. It cannot validate matching or USB traffic.

### Physical qualification still required

Use the [qualification worksheet](ipad-usb-qualification.csv). For each requested pair record the adapter model, firmware, USB descriptors, iPad and OS, signed build, results and any failure codes. Use an isolated loopback fixture at the correct logic level.

| Check | Acceptance |
| --- | --- |
| Driver disabled, then enabled | Guidance appears. Only a permitted interface becomes available. |
| Other USB peripherals, composite boards | No unlisted interface is claimed. Other functions keep working. |
| UART loopback | Known binary payload and long frames round-trip at 9,600 and 115,200 baud, and at higher supported rates. FTDI packet status bytes are excluded. |
| Framing and flow | Confirm supported combinations with a logic analyzer. Unsupported settings produce an error. |
| Control lines and break | Check DTR, RTS, pulse timing, idle levels and preservation of the configured line format. |
| Unplug while reading or writing | Pending operations finish with an error. No command is replayed. A replacement device is not silently selected. |
| Identical adapters | Distinct serial numbers remain separate. Verify duplicate or missing serial handling and reconnect delays. |
| Lifecycle | Test lock, sleep, foregrounding, low power, an unpowered hub, app restart and device removal while suspended. |
| Regression | Check network connections, demo, history, local export and release of the USB interface. |
