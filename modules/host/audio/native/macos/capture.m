#import "capture.h"
#import <CoreGraphics/CoreGraphics.h>
#include <dlfcn.h>
#include <math.h>

// Keep the provider optional even for applications targeting older macOS.
static Class contentClass, configurationClass, filterClass, streamClass;

static BOOL loadScreenCaptureKit(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        if (!dlopen("/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit",
                    RTLD_NOW | RTLD_LOCAL)) return;
        contentClass = NSClassFromString(@"SCShareableContent");
        configurationClass = NSClassFromString(@"SCStreamConfiguration");
        filterClass = NSClassFromString(@"SCContentFilter");
        streamClass = NSClassFromString(@"SCStream");
    });
    return contentClass && configurationClass && filterClass && streamClass;
}

// Keep in sync with src/macos.rs. Framework diagnostics can include
// desktop identifiers, so only a status code crosses the provider boundary.
enum {
    VSOk, VSUnavailable, VSDenied, VSNoContent, VSTimedOut, VSCancelled,
    VSCouldNotAttach, VSCouldNotStart, VSStopped, VSBadFormat, VSIdle
};

typedef struct {
    int (*check)(const void *);
    const void *context;
} VSStartup;

// Borrow the SDK cancellation token only on the provider's startup thread.
static int waitForStartup(dispatch_semaphore_t ready, VSStartup startup) {
    for (;;) {
        int status = startup.check(startup.context);
        if (status != VSOk) return status;
        dispatch_time_t slice = dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_MSEC);
        if (!dispatch_semaphore_wait(ready, slice)) return startup.check(startup.context);
    }
}

enum { VSChannels = 2, VSMaxFrames = 480, VSPackets = 8 };

@interface VSDesktopAudio () {
    SCStream *_stream;
    NSCondition *_condition;
    BOOL _starting, _started, _closed;
    int _status;
    // Only complete packets enter the queue, even if a single callback
    // straddles multiple Opus intervals. The oldest packet expires first.
    uint32_t _frames, _partialFrames;
    uint64_t _produced, _consumed;
    int16_t _partial[VSMaxFrames * VSChannels];
    int16_t _packets[VSPackets][VSMaxFrames * VSChannels];
}
- (int)start:(SCDisplay *)display startup:(VSStartup)startup;
- (int)take:(int16_t *)pcm sequence:(uint64_t *)sequence timeout:(uint32_t)timeout;
- (BOOL)close;
@end

static int16_t sampleAt(const AudioBuffer *buffer, size_t index, BOOL floating) {
    if (!floating) return ((const int16_t *)buffer->mData)[index];
    float value = ((const float *)buffer->mData)[index];
    if (!isfinite(value)) return 0;
    if (value <= -1.0f) return INT16_MIN;
    if (value >= 1.0f) return INT16_MAX;
    return (int16_t)(value * 32767.0f);
}

@implementation VSDesktopAudio
- (instancetype)initWithFrames:(uint32_t)frames {
    if (frames != 240 && frames != VSMaxFrames) return nil;
    self = [super init];
    if (self) {
        _frames = frames;
        _condition = [NSCondition new];
    }
    return self;
}

- (int)start:(SCDisplay *)display startup:(VSStartup)startup {
    // Recheck consent after enumeration, without ever requesting access.
    if (!CGPreflightScreenCaptureAccess()) return VSDenied;
    int status = startup.check(startup.context);
    if (status != VSOk) return status;
    SCContentFilter *filter = [[filterClass alloc] initWithDisplay:display excludingWindows:@[]];
    SCStreamConfiguration *config = [configurationClass new];
    config.capturesAudio = YES;
    config.sampleRate = 48000;
    config.channelCount = VSChannels;
    config.excludesCurrentProcessAudio = NO;
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 150000
    if (@available(macOS 15.0, *)) config.captureMicrophone = NO;
#endif
    // ScreenCaptureKit requires a display filter for system audio. No
    // screen output or microphone output is registered on this stream.
    config.width = 2;
    config.height = 2;
    config.minimumFrameInterval = CMTimeMake(1, 1);
    SCStream *stream = [[streamClass alloc] initWithFilter:filter configuration:config delegate:self];
    dispatch_queue_t queue = dispatch_queue_create("org.vibeshine.desktop-audio", DISPATCH_QUEUE_SERIAL);
    if (![stream addStreamOutput:self type:SCStreamOutputTypeAudio
              sampleHandlerQueue:queue error:NULL]) return VSCouldNotAttach;
    _stream = stream;
    _starting = YES;
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __weak SCStream *startingStream = stream;
    [stream startCaptureWithCompletionHandler:^(NSError *error) {
        [self->_condition lock];
        self->_starting = NO;
        self->_started = error == nil;
        BOOL late = self->_closed;
        [self->_condition unlock];
        if (late && !error) [startingStream stopCaptureWithCompletionHandler:nil];
        dispatch_semaphore_signal(ready);
    }];
    status = waitForStartup(ready, startup);
    if (status != VSOk) return status;
    [_condition lock];
    status = _started ? _status : VSCouldNotStart;
    [_condition unlock];
    return status;
}

// Called only with _condition locked, on the serial sample queue.
- (BOOL)append:(CMSampleBufferRef)sample {
    if (!sample || !CMSampleBufferDataIsReady(sample)) return NO;
    CMItemCount count = CMSampleBufferGetNumSamples(sample);
    if (!count) return YES;
    CMFormatDescriptionRef desc = CMSampleBufferGetFormatDescription(sample);
    if (count < 0 || count > 8192 || !desc ||
        CMFormatDescriptionGetMediaType(desc) != kCMMediaType_Audio) return NO;
    const AudioStreamBasicDescription *format = CMAudioFormatDescriptionGetStreamBasicDescription(desc);
    if (!format || format->mFormatID != kAudioFormatLinearPCM ||
        format->mSampleRate != 48000 || format->mChannelsPerFrame != VSChannels ||
        (format->mFormatFlags & kAudioFormatFlagIsBigEndian)) return NO;
    BOOL planar = (format->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    BOOL floating = (format->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    if (!floating && !(format->mFormatFlags & kAudioFormatFlagIsSignedInteger)) return NO;
    uint32_t bytes = floating ? sizeof(float) : sizeof(int16_t);
    uint32_t channels = planar ? 1 : VSChannels;
    if (format->mBitsPerChannel != bytes * 8 || format->mBytesPerFrame != channels * bytes) return NO;

    // Ask Core Media to copy a single Opus interval at a time. This works
    // for both contiguous and discontiguous buffers without retaining any
    // input or depending on the allocator's plane alignment.
    union {
        float f32[VSMaxFrames * VSChannels];
        int16_t s16[VSMaxFrames * VSChannels];
    } scratch = {0};
    for (int32_t offset = 0; offset < count;) {
        uint32_t chunk = MIN(_frames - _partialFrames, (uint32_t)(count - offset));
        struct { UInt32 count; AudioBuffer buffers[VSChannels]; } list = {0};
        list.count = planar ? VSChannels : 1;
        uint32_t length = chunk * format->mBytesPerFrame;
        for (uint32_t i = 0; i < list.count; i++) {
            list.buffers[i] = (AudioBuffer){channels, length, (uint8_t *)&scratch + length * i};
        }
        if (CMSampleBufferCopyPCMDataIntoAudioBufferList(sample, offset, chunk,
                                                       (AudioBufferList *)&list)) return NO;
        if (list.count != (planar ? VSChannels : 1)) return NO;
        for (uint32_t i = 0; i < list.count; i++) {
            if (!list.buffers[i].mData || list.buffers[i].mDataByteSize < length ||
                list.buffers[i].mNumberChannels != channels) return NO;
        }
        for (uint32_t frame = 0; frame < chunk; frame++) {
            for (size_t ch = 0; ch < VSChannels; ch++) {
                _partial[(_partialFrames + frame) * VSChannels + ch] = sampleAt(
                    &list.buffers[planar ? ch : 0], planar ? frame : frame * VSChannels + ch, floating);
            }
        }
        _partialFrames += chunk;
        offset += chunk;
        if (_partialFrames == _frames) {
            memcpy(_packets[_produced % VSPackets], _partial, _frames * VSChannels * sizeof(int16_t));
            _partialFrames = 0;
            _produced++;
            if (_produced - _consumed > VSPackets) _consumed = _produced - VSPackets;
        }
    }
    return YES;
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeAudio) return;
    @autoreleasepool {
        [_condition lock];
        if (!_closed && _status == VSOk && ![self append:sample]) _status = VSBadFormat;
        [_condition signal];
        [_condition unlock];
    }
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    [_condition lock];
    if (_status == VSOk) _status = VSStopped;
    [_condition signal];
    [_condition unlock];
}

- (int)take:(int16_t *)pcm sequence:(uint64_t *)sequence timeout:(uint32_t)timeout {
    NSDate *deadline = timeout ? [NSDate dateWithTimeIntervalSinceNow:timeout / 1000000.0] : nil;
    [_condition lock];
    while (!_closed && _status == VSOk && _consumed == _produced && deadline) {
        if (![_condition waitUntilDate:deadline]) break;
    }
    int status = _closed ? VSStopped : _status;
    if (status == VSOk) {
        if (_consumed == _produced) {
            status = VSIdle;
        } else {
            memcpy(pcm, _packets[_consumed % VSPackets], _frames * VSChannels * sizeof(int16_t));
            *sequence = _consumed++;
        }
    }
    [_condition unlock];
    return status;
}

- (BOOL)close {
    [_condition lock];
    _closed = YES;
    SCStream *stream = _stream;
    _stream = nil;
    BOOL started = _started;
    BOOL starting = _starting;
    [_condition broadcast];
    [_condition unlock];
    if (!stream) return YES;
    // A slow framework stop must not strand the layer worker. The blocks
    // own all their resources, including after a deadline expires.
    dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
    __block BOOL clean = NO;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        BOOL detached = [stream removeStreamOutput:self type:SCStreamOutputTypeAudio error:NULL];
        if (started) {
            [stream stopCaptureWithCompletionHandler:^(NSError *error) {
                clean = detached && !error;
                dispatch_semaphore_signal(stopped);
            }];
        } else {
            // A late completion owns the corresponding late stop.
            clean = detached && !starting;
            dispatch_semaphore_signal(stopped);
        }
    });
    return !dispatch_semaphore_wait(stopped, dispatch_time(DISPATCH_TIME_NOW, 150 * NSEC_PER_MSEC))
           && clean;
}
@end

int vs_mac_audio_open(uint32_t frames, int (*check)(const void *), const void *context,
                      void **handle) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            if (!loadScreenCaptureKit()) return VSUnavailable;
            if (!CGPreflightScreenCaptureAccess()) return VSDenied;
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
            for (SCDisplay *display in content.displays) {
                if (display.displayID != CGMainDisplayID()) continue;
                VSDesktopAudio *session = [[VSDesktopAudio alloc] initWithFrames:frames];
                if (!session) return VSBadFormat;
                *handle = (__bridge_retained void *)session;
                return [session start:display startup:startup];
            }
            return VSNoContent;
        }
        return VSUnavailable;
    }
}

int vs_mac_audio_take(void *handle, int16_t *pcm, uint64_t *sequence, uint32_t timeout_us) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            return [(__bridge VSDesktopAudio *)handle take:pcm sequence:sequence timeout:timeout_us];
        }
        return VSUnavailable;
    }
}

int vs_mac_audio_close(void *handle) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            VSDesktopAudio *session = (__bridge_transfer VSDesktopAudio *)handle;
            return [session close];
        }
        return 0;
    }
}
