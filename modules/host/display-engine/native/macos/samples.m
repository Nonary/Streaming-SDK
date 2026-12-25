// Linked only into tests and explicit test-capture builds.
#import "capture.h"
#include <string.h>

void *vs_mac_test_receiver(uint32_t width, uint32_t height) {
    if (@available(macOS 12.3, *)) {
        @autoreleasepool {
            if (![VSDesktopCapture frameStatusKey]) return NULL;
            return (__bridge_retained void *)[[VSDesktopCapture alloc] initWithWidth:width height:height];
        }
    }
    return NULL;
}

// Pass the same kind of sample buffer and status attachment as ScreenCaptureKit.
// Release every reference prior to returning, as the desktop producer would.
int vs_mac_test_emit(void *handle, uint32_t width, uint32_t height, int status,
                     int64_t timestamp, uint32_t format) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            CVPixelBufferRef pixel;
            NSDictionary *options = @{ (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{} };
            if (CVPixelBufferCreate(NULL, width, height, format,
                                    (__bridge CFDictionaryRef)options, &pixel)) return 0;
            // Use a neutral, limited-range black/white test pattern for native
            // encode checks. Invalid-format fixtures are rejected before use.
            if (format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange) {
                if (CVPixelBufferLockBaseAddress(pixel, 0)) {
                    CVPixelBufferRelease(pixel);
                    return 0;
                }
                for (size_t plane = 0; plane < 2; plane++) {
                    uint8_t *row = CVPixelBufferGetBaseAddressOfPlane(pixel, plane);
                    size_t stride = CVPixelBufferGetBytesPerRowOfPlane(pixel, plane);
                    for (size_t y = 0; y < CVPixelBufferGetHeightOfPlane(pixel, plane); y++) {
                        memset(row, plane ? 128 : 16, stride);
                        if (!plane) memset(row + width / 2, 235, width - width / 2);
                        row += stride;
                    }
                }
                if (CVPixelBufferUnlockBaseAddress(pixel, 0)) {
                    CVPixelBufferRelease(pixel);
                    return 0;
                }
            }
            CMVideoFormatDescriptionRef desc;
            if (CMVideoFormatDescriptionCreateForImageBuffer(NULL, pixel, &desc)) {
                CVPixelBufferRelease(pixel);
                return 0;
            }
            CMSampleTimingInfo timing = { kCMTimeInvalid, CMTimeMake(timestamp, NSEC_PER_SEC),
                                          kCMTimeInvalid };
            CMSampleBufferRef sample;
            OSStatus result = CMSampleBufferCreateReadyWithImageBuffer(NULL, pixel, desc,
                                                                      &timing, &sample);
            CFRelease(desc);
            CVPixelBufferRelease(pixel);
            if (result) return 0;
            NSArray *metadata = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, true);
            NSMutableDictionary *attributes = metadata.firstObject;
            if (attributes) {
                attributes[[VSDesktopCapture frameStatusKey]] = @(status);
                VSDesktopCapture *receiver = (__bridge VSDesktopCapture *)handle;
                SCStream *unused = nil;
                [receiver stream:unused didOutputSampleBuffer:sample ofType:SCStreamOutputTypeScreen];
            }
            CFRelease(sample);
            return attributes != nil;
        }
        return 0;
    }
}
