# devserial USB driver for iPadOS

## Submission status

Apple acknowledged the USB Transport request on 30 December 2026. Distribution approval is pending. The form accepted one vendor ID. The submitted request names FTDI (1027), products 24577 and 24597, with a request for separate consideration of FT232R. It asks whether Silicon Labs, WCH and Raspberry Pi require separate filings. No other vendor-specific request has been submitted. Do not ship the development match table as an approved capability.

## Technical background for follow-up

The following text describes the wider development scope and is not the submitted form.

Dear Apple Developer Relations team,

Please review our request to distribute a USBDriverKit extension in devserial, a serial console and diagnostic tool for developers and technicians. We would like to support directly attached USB serial adapters on M-series iPads. Our users work with embedded boards and serial consoles in the field, including places without a computer or network.

| Item | Requested scope |
| --- | --- |
| Developer team in the project | 898G35U5LW |
| Host app | cc.metaneutrons.devserial |
| Driver extension | cc.metaneutrons.devserial.usb |
| Deployment | iPadOS 18 and later on supported M-series iPads |
| Proposed distribution | TestFlight for verification, followed by App Store distribution |
| Host entitlement | `com.apple.developer.driverkit.communicates-with-drivers` set to true |
| Driver entitlements | `com.apple.developer.driverkit` set to true and `com.apple.developer.driverkit.transport.usb` restricted to the pairs below |

For context, the App Store listing for [Terminal Console by Thomas Berger](https://apps.apple.com/us/app/terminal-console/id6753069550) describes direct serial console access on M-series iPads using FTDI FT232R-based USB adapters. This is the same use case we propose for the FT232R entry below. The listing does not disclose the app’s entitlement scope or any arrangements with FTDI. If the other adapter families require further documentation, could you review our FT232R request separately so we can offer that functionality first?

The USB vendor IDs belong to third parties. We are an independent software developer. We do not represent these manufacturers or claim ownership of their identifiers. We have no vendor authorization letters attached at this stage. Can you approve this scope for an interoperability utility? If manufacturer authorization or different eligibility evidence is required, please specify the documentation needed for each vendor and whether a subset can be approved separately.

| Vendor | VID:PID in hex | Decimal VID / PID | Interface requested |
| --- | --- | --- | --- |
| Silicon Labs | 10C4:EA60 | 4292 / 60000 | CP210x single UART |
| WCH | 1A86:7523 | 6790 / 29987 | CH340 UART |
| WCH | 1A86:5523 | 6790 / 21795 | CH341 in serial mode |
| FTDI | 0403:6001 | 1027 / 24577 | FT232R-compatible UART |
| FTDI | 0403:6015 | 1027 / 24597 | FT-X single UART |
| Raspberry Pi | 2E8A:000A | 11914 / 10 | Pico SDK USB stdio, CDC ACM data interface |

We limit matching to configuration 1, alternate setting 0. For the vendor-specific adapters we match interface 0 (class 0xFF). For Pico USB stdio we match data interface 1 (class 0x0A) and address CDC controls to interface 0. Our driver matches specific USB interfaces and uses bulk IN and OUT endpoints and limited control requests for UART configuration and signal control. The containing app communicates through a same-team DriverKit user client. We do not request arbitrary USB matching, a system-wide serial device node, access to third-party user clients or access by unrelated apps. We do not request bootloader, mass-storage or debug-probe interfaces.

The user enables the driver in Settings and selects the local adapter and baud rate in devserial. Serial data may be recorded in the app container for history and export. The app also supports network features. USB mode does not require a remote host. The request covers local serial communication, including commands and serial file transfers initiated by the user. We will verify device matching, permission denial, disconnect and reconnection behavior on physical hardware before distribution.

Please advise whether a separate request per hardware vendor is needed and which provisioning profiles will need regeneration for development, TestFlight and App Store distribution.

Thank you.

## Checklist for follow-up and distribution

- Confirm the legal developer name, contact, team ID, host identifier and extension identifier. Use the account holder or an authorized administrator. Do not send private keys, device tokens or provisioning profiles.
- Verify [Apple's capability process](https://developer.apple.com/documentation/driverkit/requesting-entitlements-for-driverkit-development) and [System Extensions and DriverKit](https://developer.apple.com/system-extensions/). Review the App IDs under [Certificates, Identifiers & Profiles](https://developer.apple.com/account/resources/identifiers/list). Request the corresponding managed distribution capabilities for the correct identifiers.
- Attach the exact entitlements and matching dictionaries for the requested build. The device list is based on the [USB serial reference](https://github.com/mik3y/usb-serial-for-android/blob/18be5076eac9609e05fc6f8eb8364c4c97a34695/usbSerialExamples/src/main/res/xml/device_filter.xml) and [Pico PID registry](https://github.com/raspberrypi/usb-pid). Verify interface and endpoint descriptors on actual hardware. Shared IDs alone do not prove compatibility.
- Collect any required vendor letters. Remove unapproved devices from matching, entitlements and the released support matrix. Do not interpret a source-code licence as permission to use a vendor's Apple entitlement.
- Attach the physical test matrix, example retail adapter names and photos, setup instructions, a short video of local capture and export, and reviewer contact details. Mark all untested combinations as pending.
- Regenerate profiles after approval. Verify the signed app and nested driver separately with `codesign -d --entitlements :-`, compare them to the profiles, then test the distributed build on supported and unsupported devices.
