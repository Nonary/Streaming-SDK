// In-process checks. Do not install a HAL driver to run these.
#include "Driver.cpp"
#include <cassert>
#include <iostream>

int main() {
    Output output;
    std::array<Frame, 3> frames = {{
        {1,2,3,4,0,0,0,0}, {1,2,3,4,5,6,7,8}, {0,0,0,0,9,10,11,12}
    }};
    output.OnWriteMixedOutput({}, 0, 0, frames.data(), sizeof(frames));
    auto data = output.drain(false);
    assert(CFDataGetLength(data) == sizeof(frames));
    for (auto& frame : frames) std::fill_n(frame.begin(), 4, 0);
    assert(!memcmp(CFDataGetBytePtr(data), frames.data(), sizeof(frames)));
    CFRelease(data);
    output.OnWriteMixedOutput({}, 0, 0, frames.data(), sizeof(frames));
    data = output.drain(true);
    assert(!CFDataGetLength(data));
    CFRelease(data);
    std::cout << "Front muted, rear intact, stale samples dropped\n";

    auto context = std::make_shared<aspl::Context>();
    auto plugin = std::make_shared<Plugin>(context);
    const AudioObjectPropertyAddress addr = {selector, kAudioObjectPropertyScopeGlobal, 0};
    auto request = [&](UInt8 operation, UInt8 key, pid_t pid) {
        UInt8 bytes[18] = { operation, 0, key };
        auto token = CFDataCreate(nullptr, bytes, sizeof(bytes));
        CFDataRef result = nullptr;
        UInt32 actual = 0;
        auto status = plugin->GetPropertyData(plugin->GetID(), pid, &addr,
            sizeof(token), &token, sizeof(result), &actual, &result);
        CFRelease(token);
        if (result) CFRelease(result);
        return status == noErr && actual == sizeof(result);
    };
    auto wait = [&](size_t count) {
        for (int i = 0; i < 300; ++i) {
            if (plugin->GetDeviceIDs().size() == count) return;
            std::this_thread::sleep_for(10ms);
        }
        assert(false && "device graph did not settle");
    };
    assert(request(1, 1, 12));
    assert(!request(1, 1, 12));
    assert(!request(2, 2, 12));
    assert(!request(2, 1, 13));
    assert(request(1, 2, 13));
    wait(2);
    assert(request(3, 1, 12));
    assert(!request(2, 1, 12));
    wait(1);
    assert(request(2, 2, 13));
    wait(0);
    std::cout << "Reader isolation, close and expiry passed\n";
}
