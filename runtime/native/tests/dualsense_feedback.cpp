#include "dualsense/feedback.h"
#include "dualsense/qt/app/streaming/input/dualsensetriggers.h"
#include <array>
#include <cassert>

extern "C" void ml_pad_feedback_select(SDL_GameController*, int, uint16_t*, uint64_t*);
extern "C" void ml_pad_feedback_reset();

struct Outputs {
    std::array<uint16_t, 2> motors{}, triggers{};
    std::array<uint8_t, 3> led{};
    DualSenseOutputReport report{};
};

int main() {
    assert(SDL_Init(SDL_INIT_GAMECONTROLLER) == 0);
    Outputs out;
    SDL_VirtualJoystickDesc desc{};
    desc.version = SDL_VIRTUAL_JOYSTICK_DESC_VERSION;
    desc.type = SDL_JOYSTICK_TYPE_GAMECONTROLLER;
    desc.naxes = SDL_CONTROLLER_AXIS_MAX;
    desc.nbuttons = SDL_CONTROLLER_BUTTON_MAX;
    desc.userdata = &out;
    desc.Rumble = [](void* opaque, uint16_t l, uint16_t h) {
        static_cast<Outputs*>(opaque)->motors = {l, h}; return 0;
    };
    desc.RumbleTriggers = [](void* opaque, uint16_t l, uint16_t r) {
        static_cast<Outputs*>(opaque)->triggers = {l, r}; return 0;
    };
    desc.SetLED = [](void* opaque, uint8_t r, uint8_t g, uint8_t b) {
        static_cast<Outputs*>(opaque)->led = {r, g, b}; return 0;
    };
    desc.SendEffect = [](void* opaque, const void* data, int size) {
        assert(size == sizeof(DualSenseOutputReport));
        SDL_memcpy(&static_cast<Outputs*>(opaque)->report, data, size); return 0;
    };
    const int index = SDL_JoystickAttachVirtualEx(&desc);
    assert(index >= 0);
    auto* handle = SDL_GameControllerOpen(index);
    assert(handle);
    uint16_t caps;
    uint64_t owner;
    ml_pad_feedback_select(handle, 1, &caps, &owner);
    assert(caps == (LI_CCAP_RUMBLE | LI_CCAP_TRIGGER_RUMBLE | LI_CCAP_RGB_LED | LI_CCAP_BATTERY_STATE));
    assert(owner == 0); // no speaker endpoint on the virtual fixture
    ml_pad_request_motion(1, LI_MOTION_TYPE_GYRO, 200);
    assert(ml_pad_motion_rate(LI_MOTION_TYPE_GYRO) == 0);
    ml_pad_request_motion(0, LI_MOTION_TYPE_ACCEL, 1);
    ml_pad_request_motion(0, LI_MOTION_TYPE_GYRO, 100);
    ml_pad_request_motion(0, LI_MOTION_TYPE_GYRO, 0);
    assert(ml_pad_motion_rate(LI_MOTION_TYPE_ACCEL) == 1);
    assert(ml_pad_motion_rate(LI_MOTION_TYPE_GYRO) == 0);
    uint8_t left[DS_EFFECT_PAYLOAD_SIZE]{1}, right[DS_EFFECT_PAYLOAD_SIZE]{2};
    ml_pad_adaptive(0, DS_EFFECT_LEFT_TRIGGER, 5, 0, left, right);
    ml_pad_adaptive(0, DS_EFFECT_RIGHT_TRIGGER, 0, 6, left, right);
    ml_pad_rumble(0, 80, 250);
    ml_pad_rumble(1, 0, 0); // feedback for player two is ignored
    ml_pad_trigger_rumble(0, 123, 456);
    ml_pad_light(0, 7, 8, 9);
    assert(out.report.validFlag0 == 0); // the callbacks have not touched SDL
    ml_pad_feedback_select(handle, 1, &caps, &owner);
    assert((out.motors == std::array<uint16_t, 2>{80, 250}));
    assert((out.triggers == std::array<uint16_t, 2>{123, 456}));
    assert((out.led == std::array<uint8_t, 3>{7, 8, 9}));
    assert(out.report.validFlag0 == (DS_EFFECT_LEFT_TRIGGER | DS_EFFECT_RIGHT_TRIGGER));
    assert(out.report.leftTriggerEffectType == 5 && out.report.leftTriggerEffect[0] == 1);
    assert(out.report.rightTriggerEffectType == 6 && out.report.rightTriggerEffect[0] == 2);
    const uint8_t levels[] = {7, 2, 1, 99, 100};
    const uint8_t other[] = {3, 1, 0, 0, 0};
    ml_pad_output(0, 31, levels);
    ml_pad_output(0, 1, other);
    ml_pad_output(1, 31, other);
    assert(out.report.validFlag1 == 0);
    ml_pad_feedback_select(handle, 1, &caps, &owner);
    assert(out.report.validFlag0 == 0x30 && out.report.validFlag1 == 0x11);
    assert(out.report.validFlag2 == 1 && out.report.playerLeds == 3);
    assert(out.report.ledBrightness == 2 && out.report.muteButtonLed == 1);
    assert(out.report.reserved[0] == 100 && out.report.reserved[1] == 99);
    ml_pad_feedback_reset();
    assert(ml_pad_motion_rate(LI_MOTION_TYPE_ACCEL) == 0);
    // SDL2-compat's virtual driver doesn't reflect zero-motor calls back to
    // the fixture. The adaptive clear is observable as a separate HID effect.
    assert(out.report.leftTriggerEffectType == 0 && out.report.rightTriggerEffectType == 0);
    SDL_GameControllerClose(handle);
    SDL_JoystickDetachVirtual(index);
    SDL_Quit();
}
