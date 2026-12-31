// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
// Synchronous, bounded IOKit boundary. Called only by the Rust transport.
#include <TargetConditionals.h>
#include <stdint.h>
#include <stddef.h>

#if DS_USB_DRIVER && !TARGET_OS_SIMULATOR
#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <mach/mach.h>

int32_t ds_usb_iterator(uint32_t *iterator) {
    CFMutableDictionaryRef query = IOServiceNameMatching("DSUSBDriver");
    if (!query) return kIOReturnNoMemory;
    return IOServiceGetMatchingServices(kIOMainPortDefault, query, iterator);
}

// Returns 0 with connection == 0 at the end. Iterator and connection ownership
// are transferred to Rust, which closes them on every return path.
int32_t ds_usb_next(uint32_t iterator, uint32_t *connection, uint64_t info[5], char serial[128]) {
    *connection = 0;
    io_service_t service = IOIteratorNext(iterator);
    if (!service) return 0;
    io_connect_t handle = IO_OBJECT_NULL;
    kern_return_t result = IOServiceOpen(service, mach_task_self(), 0, &handle);
    if (result == KERN_SUCCESS) {
        uint32_t count = 5;
        result = IOConnectCallScalarMethod(handle, 0, NULL, 0, info, &count);
        if (result == KERN_SUCCESS && count == 5) {
            CFTypeRef value = IORegistryEntryCreateCFProperty(service, CFSTR("DSUSBSerial"), NULL, 0);
            if (value) {
                if (CFGetTypeID(value) == CFStringGetTypeID() &&
                    !CFStringGetCString((CFStringRef)value, serial, 128, kCFStringEncodingUTF8))
                    serial[0] = 0;
                CFRelease(value);
            }
            // Never use a hub location as a persistent identity. A replacement
            // adapter at that location could receive writes meant for its predecessor.
            result = IORegistryEntryGetRegistryEntryID(service, &info[4]);
            if (result == KERN_SUCCESS) *connection = handle;
        } else if (result == KERN_SUCCESS) result = kIOReturnBadMessageID;
        if (result != KERN_SUCCESS) IOServiceClose(handle);
    }
    IOObjectRelease(service);
    return result;
}

void ds_usb_release(uint32_t iterator) { IOObjectRelease(iterator); }
void ds_usb_close(uint32_t connection) { IOServiceClose(connection); }
int32_t ds_usb_call(uint32_t connection, uint32_t selector, const uint64_t *params,
                    const void *input, size_t in_len, void *output, size_t *out_len) {
    return IOConnectCallMethod(connection, selector, params, params ? 5 : 0,
        in_len ? input : NULL, in_len, NULL, NULL, *out_len ? output : NULL,
        *out_len ? out_len : NULL);
}
#else
// The same Rust static library is linked into the ordinary iPhone/iPad app.
int32_t ds_usb_iterator(uint32_t *iterator) { *iterator = 0; return 0; }
int32_t ds_usb_next(uint32_t i, uint32_t *c, uint64_t info[5], char serial[128]) { *c = 0; return 0; }
void ds_usb_release(uint32_t i) {}
void ds_usb_close(uint32_t c) {}
int32_t ds_usb_call(uint32_t c, uint32_t s, const uint64_t *p, const void *i, size_t n, void *o, size_t *l) { return -1; }
#endif
