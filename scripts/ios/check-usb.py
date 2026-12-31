#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check DriverKit matching, requested permissions and optional unsigned product."""
from argparse import ArgumentParser
from pathlib import Path
import plistlib
import re

ROOT = Path(__file__).resolve().parents[2]
IOS = ROOT / "ios"
DRIVER = IOS / "Driver"
HOST = "cc.metaneutrons.devserial"
BASE = "com.apple.developer.driverkit"
IDS = {(0x10C4, 0xEA60), (0x1A86, 0x7523), (0x1A86, 0x5523),
       (0x0403, 0x6001), (0x0403, 0x6015), (0x2E8A, 10)}


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def plist(path):
    return plistlib.loads(path.read_bytes())


def check_matches(info):
    matches = info["IOKitPersonalities"]
    pairs = set()
    for name, match in matches.items():
        pair = match["idVendor"], match["idProduct"]
        require(pair in IDS and pair not in pairs, f"Unexpected or duplicate match {name}")
        require(match["IOProviderClass"] == "IOUSBHostInterface"
                and match["IOUserClass"] == "DSUSBDriver", f"Wrong service for {name}")
        require(match["bInterfaceNumber"] == int(pair == (0x2E8A, 10)),
                f"Unexpected interface for {name}")
        require(match["bConfigurationValue"] == 1 and match["bAlternateSetting"] == 0
                and match["bInterfaceClass"] == (10 if pair == (0x2E8A, 10) else 255),
                f"Unexpected configuration or interface class for {name}")
        client = match["IOUserClientProperties"]
        require(client["IOClass"] == "IOUserUserClient" and client["IOUserClass"] == "DSUSBClient"
                and client["IOServiceDEXTEntitlements"] == [BASE + ".communicates-with-drivers"],
                f"Unexpected user client permissions for {name}")
        pairs.add(pair)
    require(pairs == IDS, "Missing USB matches")


def main():
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, help="path to built devserial.app")
    app = parser.parse_args().app
    require(plist(IOS / "USBHost.entitlements") == {BASE + ".communicates-with-drivers": True},
            "Unexpected host permissions")
    permissions = plist(DRIVER / "devserialUSB.entitlements")
    transport = BASE + ".transport.usb"
    require(set(permissions) == {BASE, transport} and permissions[BASE] is True,
            "Unexpected driver permissions")
    entries = permissions[transport]
    require(isinstance(entries, list) and all(set(e) == {"idVendor", "idProduct"} for e in entries),
            "Only explicit vendor/product pairs are permitted")
    require(len(entries) == len(IDS) and {(e["idVendor"], e["idProduct"]) for e in entries} == IDS,
            "USB entitlement differs from requested scope")
    check_matches(plist(DRIVER / "Info.plist"))
    draft = (ROOT / "docs/apple-driverkit-request.md").read_text()
    pairs = re.findall(r"\| ([0-9A-F]{4}):([0-9A-F]{4}) \| (\d+) / (\d+) \|", draft)
    require(len(pairs) == len(IDS) and {(int(a, 16), int(b, 16)) for a,b,_,_ in pairs} == IDS
            and all((int(a, 16), int(b, 16)) == (int(c), int(d)) for a,b,c,d in pairs),
            "Check USB IDs in Apple request")
    if app:
        require(plist(app / "Info.plist")["CFBundleIdentifier"] == HOST, "Unexpected host")
        extensions = list(app.rglob("*.dext"))
        require(len(extensions) == 1, "Expected exactly one embedded driver")
        info = plist(next(extensions[0].rglob("Info.plist")))
        require(info["CFBundleIdentifier"] == HOST + ".usb", "Unexpected driver")
        check_matches(info)
        license_file = Path("licenses/usb-serial-for-android-MIT.txt")
        require((app / license_file).read_bytes() == (ROOT / license_file).read_bytes(),
                "USB licence missing or changed")
    print("USB scope verified for six explicit pairs" + (" and embedded driver" if app else ""))


if __name__ == "__main__":
    main()
