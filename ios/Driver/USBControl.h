// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
#pragma once
#include <stdint.h>

// Pure checks shared by the DriverKit user client and cross-language tests.
namespace UART {
inline bool IsCp210x(uint16_t vendorID, uint16_t productID)
{
    return vendorID == 0x10c4 && productID == 0xea60;
}

inline bool IsCH34x(uint16_t vendorID, uint16_t productID)
{
    return vendorID == 0x1a86 && (productID == 0x7523 || productID == 0x5523);
}

inline bool IsFTDI(uint16_t vendorID, uint16_t productID)
{
    return vendorID == 0x0403 && (productID == 0x6001 || productID == 0x6015);
}

inline bool IsCDC(uint16_t vendorID, uint16_t productID)
{
    return vendorID == 0x2e8a && productID == 0x000a;
}

inline bool IsCp210xLineControl(uint16_t value)
{
    const uint8_t bits = static_cast<uint8_t>(value >> 8);
    const uint8_t framing = static_cast<uint8_t>(value & 0xff);
    const bool validFraming = framing == 0 || framing == 2 || framing == 0x10 ||
                              framing == 0x12 || framing == 0x20 || framing == 0x22;
    return bits >= 5 && bits <= 8 && validFraming;
}

inline bool IsModemControl(uint16_t value)
{
    return (value & 0xfffc) == 0x0300;
}

inline bool IsCH34xLineControl(uint16_t value)
{
    if ((value & 0x00c0) != 0x00c0 || (value & 0xff00) != 0) {
        return false;
    }
    const uint16_t dataBits = value & 0x0003;
    const uint16_t parity = value & 0x0018;
    const uint16_t stop = value & 0x0004;
    return dataBits <= 3 && (parity == 0 || parity == 0x0008 || parity == 0x0018) &&
           (stop == 0 || stop == 0x0004) && (value & ~0x00df) == 0;
}

inline bool IsCH34xSignals(uint16_t value)
{
    return value == 0xffff || value == 0xffdf || value == 0xffbf || value == 0xff9f;
}

inline bool IsFTDILineControl(uint16_t value)
{
    if ((value & ~static_cast<uint16_t>(0x530f)) != 0) {
        return false;
    }
    const uint16_t dataBits = value & 0x000f;
    const uint16_t parity = value & 0x0300;
    const uint16_t stop = value & 0x1000;
    return (dataBits == 7 || dataBits == 8) &&
           (parity == 0 || parity == 0x0100 || parity == 0x0200) &&
           (stop == 0 || stop == 0x1000);
}

inline bool IsAllowedControl(uint16_t vid, uint16_t pid, uint16_t interfaceNumber,
                      uint8_t requestType,
                      uint8_t request,
                      uint16_t value,
                      uint16_t index,
                      uint16_t inputLength,
                      uint16_t readLength,
                      const uint8_t *input,
                      bool hasLastCH34xBreakRegister,
                      uint16_t lastCH34xBreakRegister)
{
    if (IsCp210x(vid, pid)) {
        if (requestType != 0x41 || index != interfaceNumber || readLength != 0) {
            return false;
        }
        switch (request) {
            case 0x00:
                return value == 1 && inputLength == 0;
            case 0x03:
                return IsCp210xLineControl(value) && inputLength == 0;
            case 0x05:
                return value <= 1 && inputLength == 0;
            case 0x07:
                return IsModemControl(value) && inputLength == 0;
            case 0x09: // CP210x SET_XON after enabling software flow control
                return value == 0 && inputLength == 0;
            case 0x13:
                return value == 0 && inputLength == 16;
            case 0x19:
                return value == 0 && inputLength == 6 && input != nullptr &&
                       input[0] == 0 && input[1] == 0 && input[2] == 0 &&
                       input[3] == 0 && input[4] == 0x11 && input[5] == 0x13;
            case 0x1e:
                return value == 0 && inputLength == 4;
            default:
                return false;
        }
    }

    if (IsCH34x(vid, pid)) {
        if (requestType == 0xc0) {
            return request == 0x95 && value == 0x1805 && index == 0 &&
                   inputLength == 0 && readLength == 2;
        }
        if (requestType != 0x40 || readLength != 0 || inputLength != 0) {
            return false;
        }
        switch (request) {
            case 0xa1:
                return (value == 0 && index == 0) ||
                       (value == 0x501f && index == 0xd90a);
            case 0xa4:
                return index == 0 && IsCH34xSignals(value);
            case 0x9a:
                if (value == 0x1312 || value == 0x0f2c) {
                    return true;
                }
                if (value == 0x2518) {
                    return IsCH34xLineControl(index);
                }
                if (value == 0x2727) {
                    return index == 0 || index == 0x0101;
                }
                if (value == 0x1805 && hasLastCH34xBreakRegister) {
                    const uint16_t enableValue =
                        static_cast<uint16_t>(lastCH34xBreakRegister & ~0x4001u);
                    const uint16_t disableValue =
                        static_cast<uint16_t>(lastCH34xBreakRegister | 0x4001u);
                    return index == enableValue || index == disableValue;
                }
                return false;
            default:
                return false;
        }
    }

    if (IsFTDI(vid, pid)) {
        if (requestType == 0xc0) {
            return request == 0x05 && value == 0 && index == 1 &&
                   inputLength == 0 && readLength == 2;
        }
        if (requestType != 0x40 || readLength != 0 || inputLength != 0) {
            return false;
        }
        switch (request) {
            case 0x01:
                return index == 1 && IsModemControl(value);
            case 0x02:
                return (value == 0 && (index == 1 || index == 0x0101)) ||
                       (value == 0x1311 && index == 0x0401);
            case 0x03:
                return index <= 1;
            case 0x04:
                return index == 1 && IsFTDILineControl(value);
            default:
                return false;
        }
    }

    if (IsCDC(vid, pid)) {
        if (index != interfaceNumber) {
            return false;
        }
        if (requestType == 0x21) {
            switch (request) {
                case 0x20:
                    return value == 0 && inputLength == 7 && readLength == 0;
                case 0x22:
                    return (value & ~static_cast<uint16_t>(0x0003)) == 0 &&
                           inputLength == 0 && readLength == 0;
                case 0x23:
                    return (value == 0 || value == 0xffff) &&
                           inputLength == 0 && readLength == 0;
                default:
                    return false;
            }
        }
        return requestType == 0xa1 && request == 0x21 && value == 0 &&
               inputLength == 0 && readLength == 7;
    }

    return false;
}
} // namespace UART
