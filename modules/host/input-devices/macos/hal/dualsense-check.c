// clang -std=gnu11 -O2 -Wall -Wextra -Werror dualsense-check.c -framework CoreAudio -framework CoreFoundation -o dualsense-check
// ./dualsense-check           enumerate only the matching SDK virtual output
// ./dualsense-check --play    produce four seconds of channel diagnostics
#include <CoreAudio/CoreAudio.h>
#include <CoreFoundation/CoreFoundation.h>
#include <math.h>
#include <stdbool.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

enum { rate = 48000, total = 4 * rate, duration = 38400 };
static const unsigned begin[3] = {12000, 69600, 127200};
static float pcm[total][4];
static atomic_uint delivered, drained, malformed;
static AudioDeviceID target;
static unsigned sample_size = sizeof(float);

static AudioObjectPropertyAddress key(AudioObjectPropertySelector selector, AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress address = {selector, scope, kAudioObjectPropertyElementMain};
    return address;
}

static bool read_property(AudioObjectID object, AudioObjectPropertySelector selector,
                          void *value, UInt32 length) {
    AudioObjectPropertyAddress address = key(selector, kAudioObjectPropertyScopeGlobal);
    UInt32 size = length;
    return AudioObjectGetPropertyData(object, &address, 0, NULL, &size, value) == noErr && size == length;
}

static bool exact_output(AudioDeviceID id) {
    CFStringRef uid = NULL, name = NULL;
    if (id == kAudioObjectUnknown ||
        !read_property(id, kAudioDevicePropertyDeviceUID, &uid, sizeof(uid)) || !uid) return false;
    CFStringRef prefix = CFSTR("org.streaming-sdk.dualsense.");
    const bool candidate = CFStringHasPrefix(uid, prefix) &&
                           CFStringGetLength(uid) > CFStringGetLength(prefix);
    CFRelease(uid);
    if (!candidate || !read_property(id, kAudioObjectPropertyName, &name, sizeof(name)) || !name)
        return false;
    const bool matches = CFEqual(name, CFSTR("DualSense Wireless Controller"));
    CFRelease(name);
    if (!matches) return false;

    // Inspect stream counts only. Do not open or read any input stream.
    AudioObjectPropertyAddress streams = key(kAudioDevicePropertyStreams, kAudioDevicePropertyScopeInput);
    UInt32 size = 0;
    if (AudioObjectHasProperty(id, &streams) &&
        (AudioObjectGetPropertyDataSize(id, &streams, 0, NULL, &size) != noErr || size != 0))
        return false;
    streams.mScope = kAudioDevicePropertyScopeOutput;
    AudioStreamID out;
    if (AudioObjectGetPropertyDataSize(id, &streams, 0, NULL, &size) != noErr || size != sizeof(out) ||
        AudioObjectGetPropertyData(id, &streams, 0, NULL, &size, &out) != noErr || size != sizeof(out))
        return false;
    Float64 nominal = 0;
    UInt32 alive = 0;
    AudioStreamBasicDescription f;
    if (!read_property(id, kAudioDevicePropertyDeviceIsAlive, &alive, sizeof(alive)) || !alive ||
        !read_property(id, kAudioDevicePropertyNominalSampleRate, &nominal, sizeof(nominal)) ||
        !read_property(out, kAudioStreamPropertyVirtualFormat, &f, sizeof(f))) return false;
    const bool planar = (f.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    if (nominal != rate || f.mSampleRate != rate || f.mChannelsPerFrame != 4 ||
        f.mFormatID != kAudioFormatLinearPCM || (f.mFormatFlags & kAudioFormatFlagIsBigEndian))
        return false;
    if (f.mBitsPerChannel == 32 && (f.mFormatFlags & kAudioFormatFlagIsFloat))
        sample_size = sizeof(float);
    else if (f.mBitsPerChannel == 16 && (f.mFormatFlags & kAudioFormatFlagIsSignedInteger))
        sample_size = sizeof(int16_t);
    else return false;
    return f.mBytesPerFrame == sample_size * (planar ? 1 : 4);
}

static int select_output(void) {
    AudioObjectPropertyAddress prop = key(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
    const AudioObjectID sys = kAudioObjectSystemObject;
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(sys, &prop, 0, NULL, &size) != noErr ||
        size % sizeof(AudioDeviceID)) return -1;
    if (!size) return 0;
    AudioDeviceID *devices = malloc(size);
    if (!devices) return -1;
    if (AudioObjectGetPropertyData(sys, &prop, 0, NULL, &size, devices) != noErr) {
        free(devices);
        return -1;
    }
    int matches = 0;
    for (unsigned i = 0; i < size / sizeof(*devices); ++i) {
        if (exact_output(devices[i])) {
            target = devices[i];
            ++matches;
        }
    }
    free(devices);
    return matches;
}

static void prepare_signal(void) {
    // Each active window is 800 ms with 10 ms ramps. All other channels are zero.
    const unsigned hz[3] = {100, 80, 120};
    for (unsigned j = 0; j < 3; j++) {
        for (unsigned i = 0; i < duration; i++) {
            double ramp = fmin(1.0, fmin(i, duration - i - 1) / 480.0);
            float sample = (float)(0.0625 * ramp * sin(6.283185307179586 * hz[j] * i / rate));
            float *frame = pcm[begin[j] + i];
            if (j == 0) frame[0] = frame[1] = sample;
            else frame[1+j] = sample;
        }
    }
}

static OSStatus render(AudioDeviceID device, const AudioTimeStamp *now,
                       const AudioBufferList *unused, const AudioTimeStamp *in_time,
                       AudioBufferList *out, const AudioTimeStamp *out_time, void *context) {
    (void)now; (void)unused; (void)in_time; (void)out_time; (void)context;
    if (device != target || !out || (out->mNumberBuffers != 1 && out->mNumberBuffers != 4))
        goto bad;
    const unsigned channels = 4 / out->mNumberBuffers;
    const unsigned stride = channels * sample_size;
    const unsigned frames = out->mBuffers[0].mDataByteSize / stride;
    if (!frames || frames > rate) goto bad;
    for (unsigned n = 0; n < out->mNumberBuffers; n++) {
        AudioBuffer *b = &out->mBuffers[n];
        if (!b->mData || b->mNumberChannels != channels || b->mDataByteSize != frames * stride)
            goto bad;
    }
    const unsigned base = atomic_load(&delivered);
    const unsigned count = frames < total - base ? frames : total - base;
    for (unsigned n = 0; n < out->mNumberBuffers; n++) {
        unsigned char *bytes = out->mBuffers[n].mData;
        if (sample_size == sizeof(float)) {
            float *dst = (float *)bytes;
            if (channels == 4 && count) memcpy(dst, pcm[base], count * stride);
            if (channels == 1) {
                for (unsigned i = 0; i < count; i++) dst[i] = pcm[base+i][n];
            }
        } else {
            int16_t *dst = (int16_t *)bytes;
            for (unsigned i = 0; i < count; i++) for (unsigned j = 0; j < channels; j++)
                dst[i*channels+j] = (int16_t)(pcm[base+i][n*channels+j] * 32768.0f);
        }
        memset(bytes + count * stride, 0, (frames - count) * stride);
    }
    atomic_store(&delivered, base + count);
    if (base == total) atomic_store(&drained, 1);
    return noErr;
bad:
    atomic_store(&malformed, 1);
    return kAudioHardwareIllegalOperationError;
}

int main(int argc, char **argv) {
    const bool play = argc == 2 && !strcmp(argv[1],"--play");
    if (argc != 1 && !play) return 64;
    int matches = select_output();
    if (matches < 0) return 2;
    printf("SDK DualSense Wireless Controller outputs (4ch 48000 Hz): %d\n", matches);
    if (!play) return 0;
    if (matches != 1) return 3;
    prepare_signal();
    AudioDeviceIOProcID io = NULL;
    if (!exact_output(target) || AudioDeviceCreateIOProcID(target, render, NULL, &io) != noErr)
        return 4;
    if (!exact_output(target) || AudioDeviceStart(target, io) != noErr) {
        AudioDeviceDestroyIOProcID(target, io);
        return 5;
    }
    printf("CoreAudio sample format %s\n", sample_size == sizeof(float) ? "float32" : "s16");
    unsigned phase = 0;
    const char *labels[] = {"front only", "rear left", "rear right"};
    for (int polls = 0; polls < 800 && !atomic_load(&malformed) && !atomic_load(&drained); polls++) {
        unsigned n = atomic_load(&delivered);
        while (phase < 3 && n > begin[phase]) {
            printf("%s at %.2f s\n", labels[phase], (double)begin[phase] / rate);
            fflush(stdout);
            phase++;
        }
        usleep(10000);
    }
    OSStatus stopped = AudioDeviceStop(target, io);
    OSStatus released = AudioDeviceDestroyIOProcID(target, io);
    const unsigned frames = atomic_load(&delivered);
    printf("CoreAudio submitted %u/%u diagnostic frames, drain=%u, format error=%u\n",
           frames, (unsigned)total, atomic_load(&drained), atomic_load(&malformed));
    return frames == total && atomic_load(&drained) && !atomic_load(&malformed) &&
           stopped == noErr && released == noErr && exact_output(target) ? 0 : 6;
}
