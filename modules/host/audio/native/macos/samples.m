// Offscreen Core Media fixture. No display access or stream startup.
#import "capture.h"

void *vs_mac_audio_test_receiver(uint32_t frames) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            return (__bridge_retained void *)[[VSDesktopAudio alloc] initWithFrames:frames];
        }
        return NULL;
    }
}

int vs_mac_audio_test_emit(void *handle, uint32_t count, uint32_t rate, int planar) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            if (!count || count > 4096) return 0;
            AudioStreamBasicDescription format = {
                .mSampleRate = rate,
                .mFormatID = kAudioFormatLinearPCM,
                .mFormatFlags = kAudioFormatFlagIsPacked | (planar ?
                    kAudioFormatFlagIsFloat | kAudioFormatFlagIsNonInterleaved :
                    kAudioFormatFlagIsSignedInteger),
                .mFramesPerPacket = 1,
                .mBytesPerPacket = 4,
                .mBytesPerFrame = 4,
                .mChannelsPerFrame = 2,
                .mBitsPerChannel = planar ? 32 : 16,
            };
            float left[4096], right[4096];
            int16_t stereo[4096 * 2];
            for (uint32_t i = 0; i < count; i++) {
                left[i] = 0.5f;
                right[i] = -1.25f;
                stereo[i * 2] = 1234;
                stereo[i * 2 + 1] = -2345;
            }
            struct { UInt32 count; AudioBuffer buffers[2]; } data = {0};
            if (planar) {
                data.count = 2;
                data.buffers[0] = (AudioBuffer){1, 4 * count, left};
                data.buffers[1] = (AudioBuffer){1, 4 * count, right};
            } else {
                data.count = 1;
                data.buffers[0] = (AudioBuffer){2, 4 * count, stereo};
            }
            CMAudioFormatDescriptionRef desc = NULL;
            if (CMAudioFormatDescriptionCreate(NULL, &format, 0, NULL, 0, NULL, NULL, &desc)) return 0;
            CMSampleTimingInfo timing = {CMTimeMake(1, rate), kCMTimeZero, kCMTimeInvalid};
            CMSampleBufferRef sample = NULL;
            // A stereo frame is contiguous only for interleaved PCM.
            size_t frameBytes = format.mBytesPerFrame;
            OSStatus result = CMSampleBufferCreate(NULL, NULL, false, NULL, NULL, desc, count,
                                                    1, &timing, planar ? 0 : 1,
                                                    planar ? NULL : &frameBytes, &sample);
            CFRelease(desc);
            if (result) return 0;
            result = CMSampleBufferSetDataBufferFromAudioBufferList(
                sample, NULL, NULL, 0, (const AudioBufferList *)&data);
            if (!result) result = CMSampleBufferSetDataReady(sample);
            if (!result) {
                VSDesktopAudio *receiver = (__bridge VSDesktopAudio *)handle;
                [receiver stream:(SCStream *)receiver didOutputSampleBuffer:sample
                          ofType:SCStreamOutputTypeAudio];
            }
            CFRelease(sample);
            return !result;
        }
        return 0;
    }
}
