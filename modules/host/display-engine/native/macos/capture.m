// ARC owns the stream and dispatch blocks. A pixel buffer is separately
// retained until superseded, discarded, or transferred to the Rust lease.
#import <CoreGraphics/CoreGraphics.h>
#import "capture.h"
#include <dlfcn.h>

// A hard framework link would prevent apps supplying their own capture
// provider from launching before macOS 12.3. Keep the system framework
// loaded for the process lifetime, including any outstanding callbacks.
static Class contentClass, filterClass, configurationClass, streamClass;
static NSString *frameStatusKey;

static BOOL loadScreenCaptureKit(void) {
    if (@available(macOS 12.3, *)) {
        static dispatch_once_t once;
        dispatch_once(&once, ^{
            void *kit = dlopen("/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit",
                              RTLD_NOW | RTLD_LOCAL);
            if (!kit) return;
            const CFStringRef *key = dlsym(kit, "SCStreamFrameInfoStatus");
            if (!key || !*key) return;
            contentClass = NSClassFromString(@"SCShareableContent");
            filterClass = NSClassFromString(@"SCContentFilter");
            configurationClass = NSClassFromString(@"SCStreamConfiguration");
            streamClass = NSClassFromString(@"SCStream");
            if (contentClass && filterClass && configurationClass && streamClass) {
                frameStatusKey = (__bridge NSString *)*key;
            }
        });
        return frameStatusKey != nil;
    }
    return NO;
}

typedef struct {
    uint32_t display_id, width, height;
    uint32_t vendor, model, serial, unit;
} VSDisplay;

// Return codes and layouts are shared with src/macos.rs.
enum {
    VSOk = 0, VSUnavailable, VSDenied, VSDisplayChanged, VSTimedOut,
    VSNoContent, VSCouldNotAttach, VSCouldNotStart, VSStopped,
    VSInvalidFrame, VSBlank, VSSuspended
};

// Check the owner's cancellation and shared deadline on this thread. The
// borrowed context must never be captured by a framework completion block.
typedef struct {
    int (*check)(const void *);
    const void *context;
} VSStartup;

static int waitForStartup(dispatch_semaphore_t ready, VSStartup startup) {
    for (;;) {
        int status = startup.check(startup.context);
        if (status != VSOk) return status;
        dispatch_time_t slice = dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_MSEC);
        if (!dispatch_semaphore_wait(ready, slice)) return startup.check(startup.context);
    }
}

uint64_t vs_mac_capture_clock_ns(void) {
    CMTime now = CMTimeConvertScale(CMClockGetTime(CMClockGetHostTimeClock()),
                                    NSEC_PER_SEC, kCMTimeRoundingMethod_Default);
    return CMTIME_IS_NUMERIC(now) && now.value > 0 ? (uint64_t)now.value : 0;
}

int vs_mac_preflight(void) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            return CGPreflightScreenCaptureAccess() && loadScreenCaptureKit();
        }
        return 0;
    }
}

int vs_mac_display(uint32_t requested, VSDisplay *out) {
    CGDirectDisplayID id = requested ? requested : CGMainDisplayID();
    if (!id || !CGDisplayIsOnline(id) || !CGDisplayIsActive(id)) {
        return VSDisplayChanged;
    }
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(id);
    if (!mode) return VSDisplayChanged;
    size_t width = CGDisplayModeGetPixelWidth(mode);
    size_t height = CGDisplayModeGetPixelHeight(mode);
    CGDisplayModeRelease(mode);
    if (!width || !height || width > UINT32_MAX || height > UINT32_MAX) {
        return VSDisplayChanged;
    }
    *out = (VSDisplay){ id, (uint32_t)width, (uint32_t)height,
                        CGDisplayVendorNumber(id), CGDisplayModelNumber(id),
                        CGDisplaySerialNumber(id), CGDisplayUnitNumber(id) };
    return VSOk;
}

static BOOL matches(VSDisplay pinned) {
    VSDisplay current;
    return vs_mac_display(pinned.display_id, &current) == VSOk &&
           current.display_id == pinned.display_id && current.width == pinned.width &&
           current.height == pinned.height && current.vendor == pinned.vendor &&
           current.model == pinned.model && current.serial == pinned.serial &&
           current.unit == pinned.unit;
}

@interface VSDesktopCapture () {
    SCStream *_stream;
    uint32_t _width, _height;
    BOOL _starting, _started, _closed;
    int _status;
    CVPixelBufferRef _latest;
    uint64_t _timestamp;
}
- (int)start:(SCDisplay *)display fps:(uint32_t)fps startup:(VSStartup)startup;
- (int)take:(uintptr_t *)pixel timestamp:(uint64_t *)timestamp;
- (BOOL)close;
@end

@implementation VSDesktopCapture
+ (NSString *)frameStatusKey {
    return loadScreenCaptureKit() ? frameStatusKey : nil;
}

- (instancetype)initWithWidth:(uint32_t)width height:(uint32_t)height {
    self = [super init];
    if (self) {
        _width = width;
        _height = height;
    }
    return self;
}

- (int)start:(SCDisplay *)display fps:(uint32_t)fps startup:(VSStartup)startup {
    // Enumeration is asynchronous. Consent or the owning session may
    // have changed while waiting for the selected display.
    if (!CGPreflightScreenCaptureAccess()) return VSDenied;
    int status = startup.check(startup.context);
    if (status != VSOk) return status;
    SCContentFilter *filter = [[filterClass alloc] initWithDisplay:display excludingWindows:@[]];
    SCStreamConfiguration *config = [configurationClass new];
    config.width = _width;
    config.height = _height;
    config.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);
    config.scalesToFit = YES;
    config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    config.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
    config.colorSpaceName = kCGColorSpaceITUR_709;
    config.queueDepth = 4;
    config.showsCursor = YES;
    SCStream *stream = [[streamClass alloc] initWithFilter:filter configuration:config delegate:self];
    dispatch_queue_t queue = dispatch_queue_create("org.vibeshine.capture", DISPATCH_QUEUE_SERIAL);
    if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen
             sampleHandlerQueue:queue error:NULL]) return VSCouldNotAttach;
    _stream = stream;
    _starting = YES;
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __weak SCStream *startingStream = stream;
    [stream startCaptureWithCompletionHandler:^(NSError *error) {
        BOOL late;
        @synchronized (self) {
            self->_starting = NO;
            self->_started = error == nil;
            late = self->_closed;
        }
        // A timeout can race a successful start. Whichever observes both
        // flags set is responsible for stopping the stream, exactly once.
        if (late && !error) [startingStream stopCaptureWithCompletionHandler:nil];
        dispatch_semaphore_signal(ready);
    }];
    status = waitForStartup(ready, startup);
    if (status != VSOk) return status;
    @synchronized (self) {
        return _started ? VSOk : VSCouldNotStart;
    }
}

- (void)publish:(CVPixelBufferRef)pixel time:(uint64_t)time status:(int)status {
    CVPixelBufferRef prior;
    @synchronized (self) {
        if (_closed || _status == VSStopped) return;
        prior = _latest;
        _latest = pixel ? CVPixelBufferRetain(pixel) : NULL;
        _timestamp = time;
        _status = status;
    }
    if (prior) CVPixelBufferRelease(prior);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    [self publish:NULL time:0 status:VSStopped];
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen) return;
    @autoreleasepool {
        NSArray *metadata = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        NSNumber *status = metadata.firstObject[frameStatusKey];
        switch (status ? status.integerValue : -1) {
        case SCFrameStatusIdle:
            // An unchanged desktop must not displace an as-yet unread frame.
            return;
        case SCFrameStatusBlank:     [self publish:NULL time:0 status:VSBlank]; return;
        case SCFrameStatusSuspended: [self publish:NULL time:0 status:VSSuspended]; return;
        case SCFrameStatusStopped:   [self publish:NULL time:0 status:VSStopped]; return;
        case SCFrameStatusStarted:
        case SCFrameStatusComplete:
            break;
        default:
            [self publish:NULL time:0 status:VSInvalidFrame];
            return;
        }
        CVPixelBufferRef pixel = CMSampleBufferGetImageBuffer(sample);
        // Some systems announce stream startup before delivering an image.
        if (status.integerValue == SCFrameStatusStarted && !pixel) return;
        CMTime time = CMTimeConvertScale(CMSampleBufferGetPresentationTimeStamp(sample),
                                         NSEC_PER_SEC, kCMTimeRoundingMethod_Default);
        if (!CMSampleBufferDataIsReady(sample) || !pixel ||
            CVPixelBufferGetPixelFormatType(pixel) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
            CVPixelBufferGetPlaneCount(pixel) != 2 ||
            CVPixelBufferGetWidth(pixel) != _width || CVPixelBufferGetHeight(pixel) != _height ||
            !CMTIME_IS_NUMERIC(time) || time.value < 0) {
            [self publish:NULL time:0 status:VSInvalidFrame];
            return;
        }
        [self publish:pixel time:(uint64_t)time.value status:VSOk];
    }
}

- (int)take:(uintptr_t *)pixel timestamp:(uint64_t *)timestamp {
    @synchronized (self) {
        *pixel = (uintptr_t)_latest;
        _latest = NULL;
        *timestamp = _timestamp;
        return _status;
    }
}

- (BOOL)close {
    SCStream *stream;
    BOOL starting, started;
    CVPixelBufferRef prior;
    @synchronized (self) {
        _closed = YES;
        stream = _stream;
        _stream = nil;
        starting = _starting;
        started = _started;
        prior = _latest;
        _latest = NULL;
    }
    if (prior) CVPixelBufferRelease(prior);
    if (!stream) return YES;
    // Detach on a separate queue so a slow framework teardown cannot trap
    // the provider's owner thread. No block ever holds a pointer into Rust.
    dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
    __block BOOL clean = NO;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        BOOL detached = [stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:NULL];
        if (started) {
            [stream stopCaptureWithCompletionHandler:^(NSError *error) {
                clean = detached && !error;
                dispatch_semaphore_signal(stopped);
            }];
        } else {
            // A late start will request stop in its completion handler.
            // Detaching alone does not confirm that the stream has ended.
            clean = detached && !starting;
            dispatch_semaphore_signal(stopped);
        }
    });
    return !dispatch_semaphore_wait(stopped, dispatch_time(DISPATCH_TIME_NOW, 150 * NSEC_PER_MSEC))
           && clean;
}
@end

int vs_mac_open(const VSDisplay *pinned, uint32_t width, uint32_t height, uint32_t fps,
                int (*check)(const void *), const void *context, void **handle) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!loadScreenCaptureKit()) return VSUnavailable;
            if (!CGPreflightScreenCaptureAccess()) return VSDenied;
            if (!matches(*pinned)) return VSDisplayChanged;
            VSStartup startup = { check, context };
            int status = check(context);
            if (status != VSOk) return status;
            dispatch_semaphore_t ready = dispatch_semaphore_create(0);
            __block SCShareableContent *content;
            [contentClass getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
                                 completionHandler:^(SCShareableContent *value, NSError *error) {
                content = error ? nil : value;
                dispatch_semaphore_signal(ready);
            }];
            status = waitForStartup(ready, startup);
            if (status != VSOk) return status;
            if (!content) return VSNoContent;
            for (SCDisplay *display in content.displays) {
                if (display.displayID != pinned->display_id) continue;
                if (!matches(*pinned)) return VSDisplayChanged;
                VSDesktopCapture *session = [[VSDesktopCapture alloc] initWithWidth:width height:height];
                // Transfer even a partial start so the provider can distinguish
                // the original failure from any warning during rollback.
                *handle = (__bridge_retained void *)session;
                status = [session start:display fps:fps startup:startup];
                if (status != VSOk) return status;
                return matches(*pinned) ? VSOk : VSDisplayChanged;
            }
            return VSDisplayChanged;
        }
        return VSUnavailable;
    }
}

int vs_mac_take(void *handle, uintptr_t *pixel, uint64_t *timestamp) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            return [(__bridge VSDesktopCapture *)handle take:pixel timestamp:timestamp];
        }
        return VSUnavailable;
    }
}

int vs_mac_close(void *handle) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            VSDesktopCapture *session = (__bridge_transfer VSDesktopCapture *)handle;
            return [session close];
        }
        return 0;
    }
}

void vs_mac_release_pixel(uintptr_t pixel) {
    CVPixelBufferRelease((CVPixelBufferRef)pixel);
}
