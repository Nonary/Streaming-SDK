// Observe only the synthetic devices created by the usbip_profiles example.
// Check OS-side input reports independently of the SDK's USB transfer counts.
#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/hid/IOHIDManager.h>
#include <stdio.h>
#include <string.h>

struct expected {
    int vid, pid, report, length, offset, bit;
    int reads, pressed, released, removed;
    unsigned char buffer[1024];
    IOHIDDeviceRef device;
};
static struct expected pads[] = {
    {0x045e, 0x02ea, 0x20, 36, 4, 0x10},
    {0x045e, 0x0b12, 0x20, 36, 4, 0x10},
    {0x054c, 0x09cc, 1, 64, 5, 0x20},
    {0x054c, 0x0ce6, 1, 64, 8, 0x20},
    {0x057e, 0x2009, 0x30, 64, 3, 4},
    {0x28de, 0x1302, 0x42, 54, 2, 1},
};
static const int count = sizeof(pads) / sizeof(*pads);

// Exercise a real OS output transfer. Only devices with a matching synthetic
// serial ever reach this callback. No physical controller is touched.
static void rumble(struct expected *e) {
    static const unsigned char packets[][64] = {
        {9, 0, 1, 9, 0, 15, 0, 0, 50, 100, 15, 0, 0},
        {9, 0, 1, 9, 0, 15, 0, 0, 50, 100, 15, 0, 0},
        {5, 1, 0, 0, 192, 128},
        {2, 1, 0, 192, 128},
        {0x10, 0, 0, 200, 0, 0x40, 0, 0, 0x80, 0x40},
        {0x80, 0, 0, 0, 0, 128, 0, 0, 192, 0}
    };
    static const int lengths[] = {13, 13, 32, 48, 64, 10};
    int i = (int)(e - pads);
    const unsigned char *data = packets[i];
    IOReturn status = IOHIDDeviceSetReport(e->device, kIOHIDReportTypeOutput,
                                           data[0], data, lengths[i]);
    printf("HID motor output %04x:%04x status=%x\n", e->vid, e->pid, status);
}

static void input(void *ctx, IOReturn result, void *sender, IOHIDReportType type,
                  uint32_t id, uint8_t *bytes, CFIndex length) {
    struct expected *e = ctx;
    if (result || type != kIOHIDReportTypeInput || id != e->report ||
        length != e->length || bytes[0] != id) return;
    e->reads++;
    if (bytes[e->offset] & e->bit) {
        if (++e->pressed == 1) rumble(e);
    }
    else if (e->pressed) e->released++;
}

static struct expected *identify(IOHIDDeviceRef device) {
    CFStringRef serial = IOHIDDeviceGetProperty(device, CFSTR(kIOHIDSerialNumberKey));
    char name[64];
    if (!serial || CFGetTypeID(serial) != CFStringGetTypeID() ||
        !CFStringGetCString(serial, name, sizeof name, kCFStringEncodingASCII)) return NULL;
    for (int i = 0; i < count; ++i) {
        char expected[32];
        snprintf(expected, sizeof expected, "0253504144%02X", i);
        if (strcmp(name, expected) == 0) return &pads[i];
    }
    return NULL;
}

static void attached(void *ctx, IOReturn result, void *sender, IOHIDDeviceRef device) {
    struct expected *e = identify(device);
    if (!result && e) {
        printf("Matched %04x:%04x\n", e->vid, e->pid);
        e->device = device;
        IOHIDDeviceRegisterInputReportCallback(device, e->buffer, sizeof e->buffer, input, e);
    }
}

static void detached(void *ctx, IOReturn result, void *sender, IOHIDDeviceRef device) {
    struct expected *e = identify(device);
    if (!result && e) e->removed++;
}

int main(void) {
    setbuf(stdout, NULL);
    IOHIDManagerRef manager = IOHIDManagerCreate(NULL, 0);
    CFMutableArrayRef filter = CFArrayCreateMutable(NULL, 0, &kCFTypeArrayCallBacks);
    for (int i = 0; i < count; ++i) {
        const void *keys[] = { CFSTR(kIOHIDVendorIDKey), CFSTR(kIOHIDProductIDKey) };
        CFNumberRef vid = CFNumberCreate(NULL, kCFNumberIntType, &pads[i].vid);
        CFNumberRef pid = CFNumberCreate(NULL, kCFNumberIntType, &pads[i].pid);
        const void *values[] = {vid, pid};
        CFDictionaryRef dict = CFDictionaryCreate(NULL, keys, values, 2,
            &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        CFArrayAppendValue(filter, dict);
        CFRelease(dict);
        CFRelease(vid);
        CFRelease(pid);
    }
    IOHIDManagerSetDeviceMatchingMultiple(manager, filter);
    CFRelease(filter);
    IOHIDManagerRegisterDeviceMatchingCallback(manager, attached, NULL);
    IOHIDManagerRegisterDeviceRemovalCallback(manager, detached, NULL);
    IOHIDManagerScheduleWithRunLoop(manager, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
    if (IOHIDManagerOpen(manager, 0) != kIOReturnSuccess) return 2;
    puts("Observing SDK gamepads");
    CFAbsoluteTime end = CFAbsoluteTimeGetCurrent() + 45;
    while (CFAbsoluteTimeGetCurrent() < end && !pads[count-1].removed)
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, false);
    int failed = 0;
    for (int i = 0; i < count; ++i) {
        struct expected *e = &pads[i];
        printf("%04x:%04x reads=%d pressed=%d released=%d removed=%d\n",
            e->vid, e->pid, e->reads, e->pressed, e->released, e->removed);
        if (!(e->pressed && e->released && e->removed)) failed = 1;
    }
    IOHIDManagerClose(manager, 0);
    CFRelease(manager);
    return failed;
}
