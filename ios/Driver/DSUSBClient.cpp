// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

#include <DriverKit/IOLib.h>
#include "USBControl.h"
#include <DriverKit/OSData.h>
#include <USBDriverKit/AppleUSBDefinitions.h>
#include <string.h>

#include "DSUSBClient.h"

namespace {

constexpr uint32_t kMaximumTransfer = 1024;

struct DSUSBClientState {
    DSUSBDriver *driver;
    uint16_t lastCH34xBreakRegister;
    bool hasLastCH34xBreakRegister;
    bool ownsDevice;
};

kern_return_t CopyInputStructure(const IOUserClientMethodArguments *arguments,
                                 uint8_t bytes[kMaximumTransfer],
                                 uint16_t *length)
{
    if (arguments == nullptr || length == nullptr ||
        (arguments->structureInput != nullptr && arguments->structureInputDescriptor != nullptr)) {
        return kIOReturnBadArgument;
    }
    *length = 0;

    if (arguments->structureInput != nullptr) {
        const size_t size = arguments->structureInput->getLength();
        if (size > kMaximumTransfer) {
            return kIOReturnBadArgument;
        }
        if (size != 0) {
            const void *source = arguments->structureInput->getBytesNoCopy();
            if (source == nullptr) {
                return kIOReturnBadArgument;
            }
            memcpy(bytes, source, size);
        }
        *length = static_cast<uint16_t>(size);
        return kIOReturnSuccess;
    }

    return arguments->structureInputDescriptor ? kIOReturnBadArgument : kIOReturnSuccess;
}

kern_return_t CopyOutputStructure(IOUserClientMethodArguments *arguments,
                                  const uint8_t *bytes,
                                  uint16_t length)
{
    if (arguments == nullptr || (length != 0 && bytes == nullptr) ||
        arguments->structureOutput != nullptr) {
        return kIOReturnBadArgument;
    }

    if (arguments->structureOutputDescriptor) return kIOReturnBadArgument;
    if (arguments->structureOutputMaximumSize != kIOUserClientVariableStructureSize &&
        arguments->structureOutputMaximumSize < length) {
        return kIOReturnBadArgument;
    }
    if (arguments->structureOutputMaximumSize > kMaximumTransfer &&
        arguments->structureOutputMaximumSize != kIOUserClientVariableStructureSize) {
        return kIOReturnBadArgument;
    }

    const void *source = length == 0 ? static_cast<const void *>("") : bytes;
    OSData *result = OSData::withBytes(source, length);
    if (result == nullptr) {
        return kIOReturnNoMemory;
    }
    arguments->structureOutput = result;
    return kIOReturnSuccess;
}

} // namespace

struct DSUSBClient_IVars {
    IOLock *lock;
    DSUSBClientState state;
};

bool
DSUSBClient::init()
{
    if (!super::init()) {
        return false;
    }
    ivars = IONewZero(DSUSBClient_IVars, 1);
    if (!ivars) return false;
    ivars->lock = IOLockAlloc();
    return ivars->lock != nullptr;
}

void
DSUSBClient::free()
{
    if (ivars != nullptr) {
        if (ivars->state.ownsDevice && ivars->state.driver != nullptr) {
            ivars->state.driver->ReleaseClient(this);
            ivars->state.ownsDevice = false;
        }
        if (ivars->state.driver != nullptr) {
            ivars->state.driver->release();
            ivars->state.driver = nullptr;
        }
        if (ivars->lock) IOLockFree(ivars->lock);
        IODelete(ivars, DSUSBClient_IVars, 1);
        ivars = nullptr;
    }
    super::free();
}

kern_return_t
IMPL(DSUSBClient, Start)
{
    kern_return_t result = Start(provider, SUPERDISPATCH);
    if (result != kIOReturnSuccess) {
        return result;
    }
    if (ivars == nullptr) {
        return kIOReturnNoMemory;
    }
    DSUSBDriver *driver = OSDynamicCast(DSUSBDriver, provider);
    if (driver == nullptr) {
        return kIOReturnBadArgument;
    }
    driver->retain();
    ivars->state.driver = driver;
    ivars->state.ownsDevice = false;
    ivars->state.hasLastCH34xBreakRegister = false;
    ivars->state.lastCH34xBreakRegister = 0;
    return kIOReturnSuccess;
}

kern_return_t
IMPL(DSUSBClient, Stop)
{
    IOLockLock(ivars->lock);
    if (ivars->state.driver) {
        if (ivars->state.ownsDevice) {
            ivars->state.driver->ReleaseClient(this);
            ivars->state.ownsDevice = false;
        }
        ivars->state.driver->release();
        ivars->state.driver = nullptr;
    }
    IOLockUnlock(ivars->lock);
    return Stop(provider, SUPERDISPATCH);
}

kern_return_t
DSUSBClient::ExternalMethod(uint64_t selector,
                            IOUserClientMethodArguments *arguments,
                            const IOUserClientMethodDispatch *dispatch,
                            OSObject *target,
                            void *reference)
{
    (void)dispatch;
    (void)target;
    (void)reference;
    if (arguments == nullptr || ivars == nullptr || arguments->selector != selector ||
        arguments->completion || arguments->structureInputDescriptor || arguments->structureOutputDescriptor) {
        return kIOReturnBadArgument;
    }

    struct ClientGuard {
        IOLock *lock;
        explicit ClientGuard(IOLock *value) : lock(value) { IOLockLock(lock); }
        ~ClientGuard() { IOLockUnlock(lock); }
    } guard(ivars->lock);
    DSUSBDriver *driver = ivars->state.driver;
    if (driver == nullptr) {
        return kIOReturnNotReady;
    }

    if (selector == 0) {
        if (arguments->scalarInputCount != 0 || arguments->scalarOutputCount != 5 ||
            arguments->scalarOutput == nullptr || arguments->structureInput != nullptr ||
            arguments->structureInputDescriptor != nullptr ||
            arguments->structureOutputDescriptor != nullptr) {
            return kIOReturnBadArgument;
        }
        return driver->GetMetadata(arguments->scalarOutput);
    }

    if (selector > 3) {
        return kIOReturnUnsupported;
    }
    if (arguments->scalarOutputCount != 0) {
        return kIOReturnBadArgument;
    }
    if (!ivars->state.ownsDevice) {
        kern_return_t result = driver->ClaimClient(this);
        if (result != kIOReturnSuccess) {
            return result;
        }
        ivars->state.ownsDevice = true;
    }

    if (selector == 1) {
        if (arguments->scalarInputCount != 5 || arguments->scalarInput == nullptr) {
            return kIOReturnBadArgument;
        }
        for (uint32_t i = 0; i < 5; ++i) {
            if (arguments->scalarInput[i] > (i < 2 ? 0xffu : 0xffffu)) {
                return kIOReturnBadArgument;
            }
        }

        uint8_t input[kMaximumTransfer] = {};
        uint16_t inputLength = 0;
        kern_return_t result = CopyInputStructure(arguments, input, &inputLength);
        if (result != kIOReturnSuccess) {
            return result;
        }

        const uint8_t requestType = static_cast<uint8_t>(arguments->scalarInput[0]);
        const uint8_t request = static_cast<uint8_t>(arguments->scalarInput[1]);
        const uint16_t value = static_cast<uint16_t>(arguments->scalarInput[2]);
        const uint16_t index = static_cast<uint16_t>(arguments->scalarInput[3]);
        const uint16_t readLength = static_cast<uint16_t>(arguments->scalarInput[4]);
        if (readLength > kMaximumTransfer ||
            !UART::IsAllowedControl(driver->VendorID(), driver->ProductID(), driver->ControlInterfaceNumber(),
                              requestType,
                              request,
                              value,
                              index,
                              inputLength,
                              readLength,
                              input,
                              ivars->state.hasLastCH34xBreakRegister,
                              ivars->state.lastCH34xBreakRegister)) {
            return kIOReturnNotPermitted;
        }

        uint8_t output[kMaximumTransfer] = {};
        uint16_t actual = 0;
        result = driver->Control(requestType,
                                 request,
                                 value,
                                 index,
                                 inputLength == 0 ? nullptr : input,
                                 inputLength,
                                 readLength == 0 ? nullptr : output,
                                 readLength,
                                 &actual);
        if (result != kIOReturnSuccess) {
            return result;
        }
        if (readLength != 0) {
            if (actual > readLength) {
                return kIOReturnOverrun;
            }
            result = CopyOutputStructure(arguments, output, actual);
            if (result != kIOReturnSuccess) {
                return result;
            }
            if (UART::IsCH34x(driver->VendorID(), driver->ProductID()) &&
                requestType == 0xc0 && request == 0x95 && actual == 2) {
                ivars->state.lastCH34xBreakRegister =
                    static_cast<uint16_t>(output[0] | (static_cast<uint16_t>(output[1]) << 8));
                ivars->state.hasLastCH34xBreakRegister = true;
            }
        } else if (UART::IsCH34x(driver->VendorID(), driver->ProductID()) &&
                   requestType == 0x40 && request == 0x9a && value == 0x1805) {
            ivars->state.lastCH34xBreakRegister = index;
            ivars->state.hasLastCH34xBreakRegister = true;
        }
        return kIOReturnSuccess;
    }

    if (selector == 2) {
        if (arguments->scalarInputCount != 0 || arguments->structureInput != nullptr ||
            arguments->structureInputDescriptor != nullptr ||
            arguments->structureOutput != nullptr) {
            return kIOReturnBadArgument;
        }
        uint64_t capacity = arguments->structureOutputMaximumSize;
        if (capacity == kIOUserClientVariableStructureSize) {
            capacity = kMaximumTransfer;
        }
        if (capacity == 0 || capacity > kMaximumTransfer) {
            return kIOReturnBadArgument;
        }

        uint8_t output[kMaximumTransfer] = {};
        uint32_t actual = 0;
        kern_return_t result = driver->BulkRead(output,
                                                static_cast<uint32_t>(capacity),
                                                &actual);
        if (result != kIOReturnSuccess) {
            return result;
        }
        if (actual > capacity) {
            return kIOReturnOverrun;
        }
        return CopyOutputStructure(arguments, output, static_cast<uint16_t>(actual));
    }

    if (arguments->scalarInputCount != 0 || arguments->structureOutputMaximumSize != 0 ||
        arguments->structureOutputDescriptor != nullptr ||
        arguments->structureOutput != nullptr) {
        return kIOReturnBadArgument;
    }
    uint8_t input[kMaximumTransfer] = {};
    uint16_t length = 0;
    kern_return_t result = CopyInputStructure(arguments, input, &length);
    if (result != kIOReturnSuccess) {
        return result;
    }
    uint32_t actual = 0;
    result = driver->BulkWrite(input, length, &actual);
    if (result == kIOReturnSuccess && actual != length) {
        return kIOReturnUnderrun;
    }
    return result;
}

kern_return_t
IMPL(DSUSBClient, CopyClientMemoryForType)
{
    (void)type;
    if (options != nullptr) {
        *options = 0;
    }
    if (memory != nullptr) {
        *memory = nullptr;
    }
    return kIOReturnUnsupported;
}

void
IMPL(DSUSBClient, AsyncCompletion)
{
    (void)action;
    (void)status;
    (void)asyncData;
    (void)asyncDataCount;
}
