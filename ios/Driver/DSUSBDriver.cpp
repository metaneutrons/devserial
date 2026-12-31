// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

#include <DriverKit/IOLib.h>
#include <DriverKit/IOBufferMemoryDescriptor.h>
#include <DriverKit/OSData.h>
#include <DriverKit/OSDictionary.h>
#include <DriverKit/OSString.h>
#include <USBDriverKit/AppleUSBDescriptorParsing.h>
#include <string.h>

#include "DSUSBDriver.h"

struct DSUSBDriver_IVars {
    IOLock *lock;
    IOUSBHostInterface *_interface;
    IOUSBHostDevice *_device;
    IOUSBHostPipe *_bulkInPipe;
    IOUSBHostPipe *_bulkOutPipe;
    uint16_t _vendorID;
    uint16_t _productID;
    uint8_t _interfaceNumber;
    uint8_t _controlInterfaceNumber;
    uint16_t _bulkInMaxPacketSize;
    uint64_t _registryEntryID;
    bool _interfaceOpen;
    IOUserClient *_owner;
};

bool DSUSBDriver::init()
{
    if (!IOService::init()) return false;
    ivars = IONewZero(DSUSBDriver_IVars, 1);
    if (!ivars) return false;
    ivars->lock = IOLockAlloc();
    return ivars->lock != nullptr;
}

void DSUSBDriver::free()
{
    if (ivars && ivars->lock) IOLockFree(ivars->lock);
    if (ivars) IODelete(ivars, DSUSBDriver_IVars, 1);
    IOService::free();
}

namespace {

// DriverKit can deliver Stop on a different queue from a client transaction.
// Never release a pipe or the interface during a bounded synchronous transfer.
struct ScopedLock {
    IOLock *lock;
    explicit ScopedLock(IOLock *value) : lock(value) { IOLockLock(lock); }
    ~ScopedLock() { IOLockUnlock(lock); }
    ScopedLock(const ScopedLock &) = delete;
    ScopedLock &operator=(const ScopedLock &) = delete;
};

constexpr uint32_t kMaximumTransfer = 4096;
constexpr uint32_t kControlTimeoutMs = 500;
constexpr uint32_t kBulkReadTimeoutMs = 35;
constexpr uint32_t kBulkWriteTimeoutMs = 500;

bool IsSupportedDevice(uint16_t vendorID, uint16_t productID)
{
    return (vendorID == 0x10c4 && productID == 0xea60) ||
           (vendorID == 0x1a86 && (productID == 0x7523 || productID == 0x5523)) ||
           (vendorID == 0x0403 && (productID == 0x6001 || productID == 0x6015)) ||
           (vendorID == 0x2e8a && productID == 0x000a);
}

bool IsPicoCDC(uint16_t vendorID, uint16_t productID)
{
    return vendorID == 0x2e8a && productID == 0x000a;
}

void ReleaseDescriptor(const IOUSBConfigurationDescriptor *descriptor)
{
    if (descriptor != nullptr) {
        IOFree(const_cast<IOUSBConfigurationDescriptor *>(descriptor), descriptor->wTotalLength);
    }
}

void ReleaseDescriptor(const IOUSBDeviceDescriptor *descriptor)
{
    if (descriptor != nullptr) {
        IOFree(const_cast<IOUSBDeviceDescriptor *>(descriptor), sizeof(IOUSBDeviceDescriptor));
    }
}

} // namespace

kern_return_t
IMPL(DSUSBDriver, Start)
{
    kern_return_t result = Start(provider, SUPERDISPATCH);
    if (result != kIOReturnSuccess) {
        return result;
    }

    ivars->_interface = OSDynamicCast(IOUSBHostInterface, provider);
    if (ivars->_interface == nullptr) {
        return kIOReturnBadArgument;
    }

    result = ivars->_interface->Open(this, 0, nullptr);
    if (result != kIOReturnSuccess) {
        return result;
    }
    ivars->_interfaceOpen = true;

    result = ivars->_interface->CopyDevice(&ivars->_device);
    if (result != kIOReturnSuccess || ivars->_device == nullptr) {
        ReleaseUSBResources();
        return result == kIOReturnSuccess ? kIOReturnNoDevice : result;
    }

    const IOUSBDeviceDescriptor *deviceDescriptor = ivars->_device->CopyDeviceDescriptor();
    if (deviceDescriptor == nullptr) {
        ReleaseUSBResources();
        return kIOReturnNoDevice;
    }

    ivars->_vendorID = deviceDescriptor->idVendor;
    ivars->_productID = deviceDescriptor->idProduct;
    const uint8_t serialDescriptorIndex = deviceDescriptor->iSerialNumber;
    ReleaseDescriptor(deviceDescriptor);

    if (!IsSupportedDevice(ivars->_vendorID, ivars->_productID)) {
        ReleaseUSBResources();
        return kIOReturnUnsupported;
    }

    const IOUSBConfigurationDescriptor *configuration = ivars->_interface->CopyConfigurationDescriptor();
    if (configuration == nullptr) {
        ReleaseUSBResources();
        return kIOReturnNotReady;
    }

    const IOUSBInterfaceDescriptor *interfaceDescriptor =
        ivars->_interface->GetInterfaceDescriptor(configuration);
    if (interfaceDescriptor == nullptr) {
        ReleaseDescriptor(configuration);
        ReleaseUSBResources();
        return kIOReturnBadMessageID;
    }

    ivars->_interfaceNumber = interfaceDescriptor->bInterfaceNumber;
    if (IsPicoCDC(ivars->_vendorID, ivars->_productID)) {
        if (ivars->_interfaceNumber != 1 || interfaceDescriptor->bInterfaceClass != 0x0a) {
            ReleaseDescriptor(configuration);
            ReleaseUSBResources();
            return kIOReturnUnsupported;
        }
        // CDC ACM requests target the control interface. The data interface
        // owns the bulk endpoints and remains this service's USB provider.
        ivars->_controlInterfaceNumber = 0;
    } else {
        if (interfaceDescriptor->bInterfaceClass != 0xff || ivars->_interfaceNumber != 0) {
            ReleaseDescriptor(configuration);
            ReleaseUSBResources();
            return kIOReturnUnsupported;
        }
        ivars->_controlInterfaceNumber = ivars->_interfaceNumber;
    }

    const IOUSBEndpointDescriptor *endpoint = nullptr;
    while ((endpoint = IOUSBGetNextEndpointDescriptor(configuration,
                                                       interfaceDescriptor,
                                                       reinterpret_cast<const IOUSBDescriptorHeader *>(endpoint))) != nullptr) {
        if ((endpoint->bmAttributes & 0x03) != kIOUSBEndpointTypeBulk) {
            continue;
        }

        const uint8_t address = endpoint->bEndpointAddress;
        IOUSBHostPipe **pipeSlot = (address & 0x80) != 0 ? &ivars->_bulkInPipe : &ivars->_bulkOutPipe;
        if (*pipeSlot != nullptr) {
            continue;
        }

        result = ivars->_interface->CopyPipe(address, pipeSlot);
        if (result != kIOReturnSuccess || *pipeSlot == nullptr) {
            ReleaseDescriptor(configuration);
            ReleaseUSBResources();
            return result == kIOReturnSuccess ? kIOReturnNoDevice : result;
        }
        if (pipeSlot == &ivars->_bulkInPipe) {
            ivars->_bulkInMaxPacketSize = endpoint->wMaxPacketSize & 0x07ff;
        }
    }
    ReleaseDescriptor(configuration);

    if (ivars->_bulkInPipe == nullptr || ivars->_bulkOutPipe == nullptr || ivars->_bulkInMaxPacketSize == 0) {
        ReleaseUSBResources();
        return kIOReturnUnsupported;
    }

    result = GetRegistryEntryID(&ivars->_registryEntryID);
    if (result != kIOReturnSuccess) {
        ReleaseUSBResources();
        return result;
    }

    result = SetName("DSUSBDriver");
    if (result != kIOReturnSuccess) {
        ReleaseUSBResources();
        return result;
    }

    (void)PublishSerialNumber(serialDescriptorIndex);
    result = RegisterService();
    if (result != kIOReturnSuccess) {
        ReleaseUSBResources();
        return result;
    }

    return kIOReturnSuccess;
}

kern_return_t
IMPL(DSUSBDriver, Stop)
{
    ReleaseUSBResources();
    return Stop(provider, SUPERDISPATCH);
}

kern_return_t
IMPL(DSUSBDriver, NewUserClient)
{
    if (type != 0 || userClient == nullptr) {
        return kIOReturnUnsupported;
    }

    kern_return_t result;
    IOService *clientService = nullptr;
    result = Create(this, "IOUserClientProperties", &clientService);
    if (result != kIOReturnSuccess || clientService == nullptr) {
        return result == kIOReturnSuccess ? kIOReturnNoMemory : result;
    }

    IOUserClient *client = OSDynamicCast(IOUserClient, clientService);
    if (client == nullptr) {
        clientService->release();
        return kIOReturnBadArgument;
    }
    *userClient = client;
    return kIOReturnSuccess;
}

void
DSUSBDriver::ReleaseUSBResources()
{
    ScopedLock guard(ivars->lock);
    if (ivars->_bulkInPipe != nullptr) {
        ivars->_bulkInPipe->release();
        ivars->_bulkInPipe = nullptr;
    }
    if (ivars->_bulkOutPipe != nullptr) {
        ivars->_bulkOutPipe->release();
        ivars->_bulkOutPipe = nullptr;
    }
    if (ivars->_device != nullptr) {
        ivars->_device->release();
        ivars->_device = nullptr;
    }
    if (ivars->_interfaceOpen && ivars->_interface != nullptr) {
        (void)ivars->_interface->Close(this, 0);
        ivars->_interfaceOpen = false;
    }
    ivars->_owner = nullptr;
    ivars->_interface = nullptr;
    ivars->_bulkInMaxPacketSize = 0;
}

kern_return_t
DSUSBDriver::GetMetadata(uint64_t values[5])
{
    ScopedLock guard(ivars->lock);
    if (values == nullptr || ivars->_interface == nullptr || ivars->_bulkInPipe == nullptr) {
        return kIOReturnNotReady;
    }
    values[0] = ivars->_vendorID;
    values[1] = ivars->_productID;
    values[2] = ivars->_controlInterfaceNumber;
    values[3] = ivars->_bulkInMaxPacketSize;
    values[4] = ivars->_registryEntryID;
    return kIOReturnSuccess;
}

kern_return_t
DSUSBDriver::Control(uint8_t requestType,
            uint8_t request,
            uint16_t value,
            uint16_t index,
            const uint8_t *input,
            uint16_t inputLength,
            uint8_t *output,
            uint16_t outputCapacity,
            uint16_t *bytesTransferred)
{
    ScopedLock guard(ivars->lock);
    if (ivars->_interface == nullptr || !ivars->_interfaceOpen || bytesTransferred == nullptr ||
        inputLength > kMaximumTransfer || outputCapacity > kMaximumTransfer ||
        (inputLength != 0 && input == nullptr) || (outputCapacity != 0 && output == nullptr)) {
        return kIOReturnBadArgument;
    }

    const bool deviceToHost = (requestType & 0x80) != 0;
    if (deviceToHost && inputLength != 0) {
        return kIOReturnBadArgument;
    }
    if (!deviceToHost && outputCapacity != 0) {
        return kIOReturnBadArgument;
    }

    const uint16_t transferLength = deviceToHost ? outputCapacity : inputLength;
    IOBufferMemoryDescriptor *buffer = nullptr;
    if (transferLength != 0) {
        const IOOptionBits direction = deviceToHost ? kIOMemoryDirectionIn : kIOMemoryDirectionOut;
        kern_return_t result = IOBufferMemoryDescriptor::Create(direction,
                                                                 transferLength,
                                                                 0,
                                                                 &buffer);
        if (result != kIOReturnSuccess || buffer == nullptr) {
            return result == kIOReturnSuccess ? kIOReturnNoMemory : result;
        }
        result = buffer->SetLength(transferLength);
        if (result != kIOReturnSuccess) {
            buffer->release();
            return result;
        }

        IOAddressSegment range = {};
        result = buffer->GetAddressRange(&range);
        if (result != kIOReturnSuccess || range.address == 0 || range.length < transferLength) {
            buffer->release();
            return result == kIOReturnSuccess ? kIOReturnNoMemory : result;
        }
        if (!deviceToHost) {
            memcpy(reinterpret_cast<void *>(range.address), input, transferLength);
        }
    }

    uint16_t actual = 0;
    kern_return_t result = ivars->_interface->DeviceRequest(requestType,
                                                      request,
                                                      value,
                                                      index,
                                                      transferLength,
                                                      buffer,
                                                      &actual,
                                                      kControlTimeoutMs);
    if (result == kIOReturnSuccess && actual > transferLength) {
        result = kIOReturnOverrun;
    }
    if (result == kIOReturnSuccess && !deviceToHost && actual != transferLength) {
        result = kIOReturnUnderrun;
    }
    if (result == kIOReturnSuccess && deviceToHost && actual != 0) {
        IOAddressSegment range = {};
        result = buffer->GetAddressRange(&range);
        if (result == kIOReturnSuccess && range.address != 0 && actual <= range.length) {
            memcpy(output, reinterpret_cast<const void *>(range.address), actual);
        } else if (result == kIOReturnSuccess) {
            result = kIOReturnOverrun;
        }
    }

    if (buffer != nullptr) {
        buffer->release();
    }
    if (result == kIOReturnSuccess) {
        *bytesTransferred = actual;
    }
    return result;
}

kern_return_t
DSUSBDriver::BulkRead(uint8_t *output,
             uint32_t capacity,
             uint32_t *bytesTransferred)
{
    ScopedLock guard(ivars->lock);
    if (ivars->_bulkInPipe == nullptr || bytesTransferred == nullptr || output == nullptr ||
        capacity == 0 || capacity > kMaximumTransfer) {
        return kIOReturnBadArgument;
    }

    IOBufferMemoryDescriptor *buffer = nullptr;
    kern_return_t result = IOBufferMemoryDescriptor::Create(kIOMemoryDirectionIn,
                                                             capacity,
                                                             0,
                                                             &buffer);
    if (result != kIOReturnSuccess || buffer == nullptr) {
        return result == kIOReturnSuccess ? kIOReturnNoMemory : result;
    }
    result = buffer->SetLength(capacity);
    if (result != kIOReturnSuccess) {
        buffer->release();
        return result;
    }

    uint32_t actual = 0;
    result = ivars->_bulkInPipe->IO(buffer, capacity, &actual, kBulkReadTimeoutMs);
    if (result == kIOReturnTimeout) {
        // A timeout may still return complete USB packets.
        result = kIOReturnSuccess;
    }
    if (result == kIOReturnSuccess && actual > capacity) {
        result = kIOReturnOverrun;
    }
    if (result == kIOReturnSuccess && actual != 0) {
        IOAddressSegment range = {};
        result = buffer->GetAddressRange(&range);
        if (result == kIOReturnSuccess && range.address != 0 && actual <= range.length) {
            memcpy(output, reinterpret_cast<const void *>(range.address), actual);
        } else if (result == kIOReturnSuccess) {
            result = kIOReturnOverrun;
        }
    }
    if (result == kIOReturnSuccess) {
        *bytesTransferred = actual;
    }
    buffer->release();
    return result;
}

kern_return_t
DSUSBDriver::BulkWrite(const uint8_t *input,
              uint32_t length,
              uint32_t *bytesTransferred)
{
    ScopedLock guard(ivars->lock);
    if (ivars->_bulkOutPipe == nullptr || bytesTransferred == nullptr ||
        (length != 0 && input == nullptr) || length > kMaximumTransfer) {
        return kIOReturnBadArgument;
    }
    if (length == 0) {
        *bytesTransferred = 0;
        return kIOReturnSuccess;
    }

    IOBufferMemoryDescriptor *buffer = nullptr;
    kern_return_t result = IOBufferMemoryDescriptor::Create(kIOMemoryDirectionOut,
                                                             length,
                                                             0,
                                                             &buffer);
    if (result != kIOReturnSuccess || buffer == nullptr) {
        return result == kIOReturnSuccess ? kIOReturnNoMemory : result;
    }
    result = buffer->SetLength(length);
    if (result != kIOReturnSuccess) {
        buffer->release();
        return result;
    }

    IOAddressSegment range = {};
    result = buffer->GetAddressRange(&range);
    if (result != kIOReturnSuccess || range.address == 0 || range.length < length) {
        buffer->release();
        return result == kIOReturnSuccess ? kIOReturnNoMemory : result;
    }
    memcpy(reinterpret_cast<void *>(range.address), input, length);

    uint32_t actual = 0;
    result = ivars->_bulkOutPipe->IO(buffer, length, &actual, kBulkWriteTimeoutMs);
    if (result == kIOReturnSuccess && actual != length) {
        result = kIOReturnUnderrun;
    }
    if (result == kIOReturnSuccess) {
        *bytesTransferred = actual;
    }
    buffer->release();
    return result;
}

kern_return_t
DSUSBDriver::ClaimClient(IOUserClient *client)
{
    ScopedLock guard(ivars->lock);
    if (!ivars->_interface || !client) return kIOReturnNotReady;
    if (ivars->_owner && ivars->_owner != client) return kIOReturnExclusiveAccess;
    ivars->_owner = client;
    return kIOReturnSuccess;
}

void DSUSBDriver::ReleaseClient(IOUserClient *client)
{
    ScopedLock guard(ivars->lock);
    if (ivars->_owner == client) ivars->_owner = nullptr;
}

uint16_t
DSUSBDriver::VendorID() const
{
    return ivars->_vendorID;
}

uint16_t
DSUSBDriver::ProductID() const
{
    return ivars->_productID;
}

uint8_t
DSUSBDriver::ControlInterfaceNumber() const
{
    return ivars->_controlInterfaceNumber;
}

kern_return_t
DSUSBDriver::PublishSerialNumber(uint8_t descriptorIndex)
{
    if (ivars->_device == nullptr || descriptorIndex == 0) {
        return kIOReturnSuccess;
    }

    const IOUSBStringDescriptor *usbString = ivars->_device->CopyStringDescriptor(descriptorIndex);
    if (usbString == nullptr) {
        return kIOReturnSuccess;
    }

    char serial[65] = {};
    uint32_t serialLength = 0;
    bool valid = usbString->bLength >= 4 && usbString->bLength <= 255 &&
                 (usbString->bLength & 1) == 0;
    const uint32_t stringByteLength = valid ? usbString->bLength - 2 : 0;
    for (uint32_t offset = 0; valid && offset < stringByteLength; offset += 2) {
        const uint8_t low = usbString->bString[offset];
        const uint8_t high = usbString->bString[offset + 1];
        const bool allowed = (low >= 'a' && low <= 'z') || (low >= 'A' && low <= 'Z') ||
                             (low >= '0' && low <= '9') || low == '-' || low == '_';
        if (high != 0 || !allowed || serialLength >= sizeof(serial) - 1) {
            valid = false;
            break;
        }
        serial[serialLength++] = static_cast<char>(low);
    }
    IOFree(const_cast<IOUSBStringDescriptor *>(usbString), usbString->bLength);
    if (!valid || serialLength == 0) {
        return kIOReturnSuccess;
    }

    OSDictionary *properties = OSDictionary::withCapacity(1);
    OSString *key = OSString::withCString("DSUSBSerial");
    OSString *value = OSString::withCString(serial);
    if (properties == nullptr || key == nullptr || value == nullptr) {
        if (properties != nullptr) properties->release();
        if (key != nullptr) key->release();
        if (value != nullptr) value->release();
        return kIOReturnNoMemory;
    }

    const bool inserted = properties->setObject(key, value);
    key->release();
    value->release();
    kern_return_t result = inserted ? SetProperties(properties) : kIOReturnNoMemory;
    properties->release();
    return result;
}
