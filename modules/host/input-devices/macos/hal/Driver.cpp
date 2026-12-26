// Output only. Publish one CoreAudio device per live SDK controller. The HAL
// never opens a socket and never receives a microphone or desktop mix.
#include <aspl/Driver.hpp>
#include <CoreAudio/AudioServerPlugIn.h>
#include <array>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstring>
#include <map>
#include <mutex>
#include <thread>

namespace {
using Clock = std::chrono::steady_clock;
using namespace std::chrono_literals;
constexpr UInt32 selector = 'dsh1';
using Key = std::array<UInt8, 16>;
constexpr UInt32 capacity = 2048; // at most 43 ms
using Frame = std::array<UInt8, 8>;
static_assert(std::atomic<UInt32>::is_always_lock_free);

// One producer (HAL mix thread), one serialized property reader. The render
// callback never allocates, takes a lock, calls CoreAudio or waits for the SDK.
class Output final : public aspl::IORequestHandler {
    std::array<Frame, capacity> queue{};
    std::atomic<UInt32> head{0}, tail{0};

public:
    void OnWriteMixedOutput(const std::shared_ptr<aspl::Stream>&, Float64, Float64,
                            const void* bytes, UInt32 count) override {
        if (!bytes || count % sizeof(Frame)) return;
        const auto* src = static_cast<const UInt8*>(bytes);
        auto write = head.load(std::memory_order_relaxed);
        const auto available = capacity - (write - tail.load(std::memory_order_acquire));
        const auto n = std::min<UInt32>(available, count / sizeof(Frame));
        for (UInt32 i = 0; i < n; ++i) {
            // Only the rear pair crosses the HAL boundary. The zero-initialized
            // front pair is deliberately never overwritten.
            std::memcpy(queue[write++ % capacity].data() + 4, src + 8 * i + 4, 4);
        }
        head.store(write, std::memory_order_release);
    }

    CFDataRef drain(bool stale) {
        auto read = tail.load(std::memory_order_relaxed);
        const auto stop = head.load(std::memory_order_acquire);
        std::array<Frame, capacity> frames;
        UInt32 n = 0;
        if (!stale) {
            while (read != stop) frames[n++] = queue[read++ % capacity];
        }
        tail.store(stop, std::memory_order_release);
        return CFDataCreate(nullptr, reinterpret_cast<const UInt8*>(frames.data()), n * 8);
    }
};

class Controller final : public aspl::Device {
public:
    using Device::Device;
    std::vector<AudioChannelDescription> GetPreferredChannels() const override {
        std::vector<AudioChannelDescription> result(4);
        result[0].mChannelLabel = kAudioChannelLabel_Left;
        result[1].mChannelLabel = kAudioChannelLabel_Right;
        result[2].mChannelLabel = kAudioChannelLabel_LeftSurround;
        result[3].mChannelLabel = kAudioChannelLabel_RightSurround;
        return result;
    }
};

struct Slot {
    std::shared_ptr<Output> audio;
    std::shared_ptr<Controller> device;
    Clock::time_point last;
    pid_t owner;
    UInt8 pad;
};

class Plugin final : public aspl::Plugin {
    mutable std::mutex mutex;
    mutable std::map<Key, Slot> slots;
    mutable std::condition_variable changed;
    bool stopping = false;
    std::thread worker;

    std::shared_ptr<Controller> publish(const std::shared_ptr<Output>& audio, UInt8 pad) {
        aspl::DeviceParameters p;
        p.Name = "DualSense Wireless Controller";
        if (pad != 0) p.Name += " " + std::to_string(pad + 1);
        p.Manufacturer = "Streaming SDK";
        p.ModelUID = "org.streaming-sdk.dualsense";
        // The public UID must not contain the private reader key. A fresh UID
        // also prevents an old writer following a pad into another session.
        p.DeviceUID = p.ModelUID + "." + std::to_string(Clock::now().time_since_epoch().count());
        p.SampleRate = 48000;
        p.ChannelCount = 4;
        p.EnableMixing = true;
        p.CanBeDefault = p.CanBeDefaultForSystemSounds = false;
        auto device = std::make_shared<Controller>(GetContext(), p);
        aspl::StreamParameters stream;
        stream.Direction = aspl::Direction::Output;
        stream.Format = {48000, kAudioFormatLinearPCM,
                         kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
                         8, 1, 8, 4, 16, 0};
        device->AddStreamAsync(stream);
        device->SetIOHandler(audio);
        AddDevice(device);
        return device;
    }

    // Never mutate the device graph in the property or audio callbacks.
    void manage() {
        std::unique_lock lock(mutex);
        while (!stopping) {
            for (auto i = slots.begin(); i != slots.end();) {
                auto& s = i->second;
                if (Clock::now() - s.last > 2s) {
                    auto device = std::move(s.device);
                    slots.erase(i);
                    lock.unlock();
                    if (device) RemoveDevice(device);
                    lock.lock();
                    i = slots.begin();
                } else if (!s.device) {
                    auto audio = s.audio;
                    auto pad = s.pad;
                    lock.unlock();
                    auto device = publish(audio, pad);
                    lock.lock();
                    s.device = std::move(device);
                    i = slots.begin();
                } else {
                    ++i;
                }
            }
            changed.wait_for(lock, 200ms);
        }
    }

public:
    explicit Plugin(std::shared_ptr<aspl::Context> context) : aspl::Plugin(context) {
        RegisterCustomProperty(selector, std::function<CFPropertyListRef()>([] {
            return CFDataCreate(nullptr, nullptr, 0);
        }), std::function<void(CFPropertyListRef)>());
        worker = std::thread([this] { manage(); });
    }
    ~Plugin() override {
        {
            std::lock_guard lock(mutex);
            stopping = true;
            changed.notify_one();
        }
        worker.join();
    }

    std::vector<AudioServerPlugInCustomPropertyInfo> GetCustomProperties() const override {
        auto info = aspl::Plugin::GetCustomProperties();
        for (auto& entry : info) {
            if (entry.mSelector == selector)
                entry.mQualifierDataType = kAudioServerPlugInCustomPropertyDataTypeCFPropertyList;
        }
        return info;
    }

    // The property qualifier is a CFData containing operation, pad and a
    // per-attachment 128-bit reader key. The reply is a bounded CFData.
    OSStatus GetPropertyData(AudioObjectID obj, pid_t pid, const AudioObjectPropertyAddress* addr,
        UInt32 qsize, const void* qualifier, UInt32 size, UInt32* used, void* value) const override {
        if (addr->mSelector != selector)
            return aspl::Plugin::GetPropertyData(obj, pid, addr, qsize, qualifier, size, used, value);
        if (obj != GetID() || qsize != sizeof(CFDataRef) || !qualifier ||
            size < sizeof(CFDataRef) || !used || !value)
            return kAudioHardwareBadPropertySizeError;
        const auto command = *static_cast<const CFDataRef*>(qualifier);
        if (!command || CFGetTypeID(command) != CFDataGetTypeID() || CFDataGetLength(command) != 18)
            return kAudioHardwareIllegalOperationError;
        const auto* bytes = CFDataGetBytePtr(command);
        if (bytes[1] >= 16) return kAudioHardwareIllegalOperationError;
        Key key;
        std::memcpy(key.data(), bytes + 2, key.size());
        std::lock_guard lock(mutex);
        auto i = slots.find(key);
        auto now = Clock::now();
        CFDataRef reply = nullptr;
        if (bytes[0] == 1) {
            if (i != slots.end() || slots.size() >= 16) return kAudioHardwareIllegalOperationError;
            slots.emplace(key, Slot{std::make_shared<Output>(), {}, now, pid, bytes[1]});
            changed.notify_one();
        } else {
            if (i == slots.end() || i->second.owner != pid || i->second.pad != bytes[1])
                return kAudioHardwareIllegalOperationError;
            auto& s = i->second;
            if (bytes[0] == 2 && now - s.last < 2s) {
                reply = s.audio->drain(now - s.last > 45ms);
                s.last = now;
            } else if (bytes[0] == 3) {
                s.last = Clock::time_point{};
                s.owner = -1;
                changed.notify_one();
            } else {
                return kAudioHardwareIllegalOperationError;
            }
        }
        if (!reply) reply = CFDataCreate(nullptr, nullptr, 0);
        if (!reply) return kAudioHardwareUnspecifiedError;
        *static_cast<CFDataRef*>(value) = reply;
        *used = sizeof(CFDataRef);
        return noErr;
    }
};
}

extern "C" __attribute__((visibility("default"))) void* StreamingHapticsMain(CFAllocatorRef, CFUUIDRef type) {
    if (!CFEqual(type, kAudioServerPlugInTypeUUID)) return nullptr;
    static auto context = std::make_shared<aspl::Context>();
    static auto driver = std::make_shared<aspl::Driver>(context, std::make_shared<Plugin>(context));
    return driver->GetReference();
}
