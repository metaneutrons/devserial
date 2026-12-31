// SPDX-License-Identifier: GPL-3.0-or-later
#include "../../ios/Driver/USBControl.h"

extern "C" bool allowed(uint16_t vid, uint16_t pid, uint8_t kind, uint8_t request,
                        uint16_t value, uint16_t index, const uint8_t *input,
                        uint16_t size, uint16_t readLength)
{
    return UART::IsAllowedControl(vid, pid, 0, kind, request, value, index,
                                  size, readLength, input, true, 0x7fa5);
}
