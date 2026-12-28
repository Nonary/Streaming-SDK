#include "feedback.h"
#include "qt/app/streaming/input/dualsensehaptics.h"
#include "qt/app/streaming/input/dualsensetriggers.h"
#include <ControllerHaptics.h>
#include <ControllerSpeakerPcm.h>
#include <array>
#include <atomic>
#include <mutex>
#include <optional>

namespace {
using Motors = std::array<uint16_t, 2>;
using RGB = std::array<uint8_t, 3>;
struct Pending {
    std::optional<Motors> rumble, triggers;
    std::optional<RGB> rgb;
    DualSenseOutputReport effect{};
};
// Control callbacks only copy the latest state; no SDL or device I/O.
std::mutex mailbox;
Pending pending;
SDL_Gamepad* selected;
bool dualsense, waveform, picked;
bool effectWarningShown, remoteMotors;
uint16_t caps;
uint64_t speakerOwner;
std::atomic<uint16_t> motionRates[2];
constexpr unsigned player = 0;

void retire() {
    if (waveform) DualSenseHaptics::detach(player);
    if (selected && SDL_GamepadConnected(selected)) {
        for (auto sensor : {SDL_SENSOR_ACCEL, SDL_SENSOR_GYRO}) {
            if (SDL_GamepadSensorEnabled(selected, sensor))
                SDL_SetGamepadSensorEnabled(selected, sensor, false);
        }
        if (caps & LI_CCAP_RUMBLE) SDL_RumbleGamepad(selected, 0, 0, 0);
        if (caps & LI_CCAP_TRIGGER_RUMBLE) SDL_RumbleGamepadTriggers(selected, 0, 0, 0);
        if (dualsense) {
            const uint8_t zero[DS_EFFECT_PAYLOAD_SIZE]{};
            const auto clear = makeDualSenseTriggerReport(
                DS_EFFECT_RIGHT_TRIGGER | DS_EFFECT_LEFT_TRIGGER, 0, 0, zero, zero);
            SDL_SendGamepadEffect(selected, &clear, sizeof(clear));
        }
    }
    waveform = dualsense = false;
    effectWarningShown = remoteMotors = false;
    selected = nullptr;
    speakerOwner = caps = 0;
    std::lock_guard<std::mutex> lock(mailbox);
    pending = {};
}
} // namespace

extern "C" void ml_pad_feedback_select(SDL_Gamepad* handle, int isDualSense,
                                       uint16_t* capabilities, uint64_t* owner) {
    if (handle != selected) {
        retire();
        selected = handle;
        if (selected) {
            dualsense = isDualSense != 0;
            const SDL_PropertiesID properties = SDL_GetGamepadProperties(selected);
            if (SDL_GetBooleanProperty(properties, SDL_PROP_GAMEPAD_CAP_RUMBLE_BOOLEAN, false)) caps |= LI_CCAP_RUMBLE;
            if (SDL_GetBooleanProperty(properties, SDL_PROP_GAMEPAD_CAP_TRIGGER_RUMBLE_BOOLEAN, false)) caps |= LI_CCAP_TRIGGER_RUMBLE;
            if (SDL_GetBooleanProperty(properties, SDL_PROP_GAMEPAD_CAP_RGB_LED_BOOLEAN, false)) caps |= LI_CCAP_RGB_LED;
            if (SDL_GamepadHasSensor(selected, SDL_SENSOR_ACCEL)) caps |= LI_CCAP_ACCEL;
            if (SDL_GamepadHasSensor(selected, SDL_SENSOR_GYRO)) caps |= LI_CCAP_GYRO;
            caps |= LI_CCAP_BATTERY_STATE;
            // Arrival is sent once per stream. Never attach a replacement PCM
            // endpoint behind an arrival that was bound to another device.
            if (!picked && dualsense && DualSenseHaptics::attach(player, selected)) {
                waveform = true;
                caps |= LI_CCAP_HAPTICS_PCM;
                if (DualSenseHaptics::speakerReady(player)) {
                    speakerOwner = DualSenseHaptics::speakerOwner(player);
                    if (speakerOwner) caps |= LI_CCAP_PS_SPEAKER_PCM;
                }
            }
            picked = true;
        }
    }
    *capabilities = caps;
    *owner = speakerOwner;
    Pending state;
    {
        std::lock_guard<std::mutex> lock(mailbox);
        state = pending;
        pending = {};
    }
    if (!selected) return;
    if (state.rumble && (caps & LI_CCAP_RUMBLE)) {
        auto [low, high] = *state.rumble;
        remoteMotors = low || high;
        if (!DualSenseHaptics::playing(player))
            SDL_RumbleGamepad(selected, low, high, 30000);
    }
    if (state.triggers && (caps & LI_CCAP_TRIGGER_RUMBLE)) {
        auto [left, right] = *state.triggers;
        SDL_RumbleGamepadTriggers(selected, left, right, 30000);
    }
    if (state.rgb && (caps & LI_CCAP_RGB_LED)) {
        auto [r, g, b] = *state.rgb;
        SDL_SetGamepadLED(selected, r, g, b);
    }
    if (dualsense && (state.effect.validFlag0 || state.effect.validFlag1 || state.effect.validFlag2) &&
        !SDL_SendGamepadEffect(selected, &state.effect, sizeof(state.effect)) &&
        !effectWarningShown) {
        effectWarningShown = true;
        SDL_LogWarn(SDL_LOG_CATEGORY_INPUT, "DualSense output failed: %s", SDL_GetError());
    }
}

// Called only on the device owner thread. Never overwrite current host motors.
extern "C" void ml_pad_local_feedback(uint16_t low, uint16_t high, uint16_t milliseconds) {
    if (selected && (caps & LI_CCAP_RUMBLE) && !remoteMotors && !DualSenseHaptics::playing(player))
        SDL_RumbleGamepad(selected, low, high, milliseconds);
}

extern "C" void ml_pad_feedback_remove(SDL_Gamepad* handle) {
    if (handle == selected) retire();
}

extern "C" void ml_pad_feedback_reset() {
    retire();
    picked = false;
    for (auto& rate : motionRates) rate.store(0, std::memory_order_relaxed);
    DualSenseHaptics::resetSpeakerGenerationFloor();
}

void ml_pad_rumble(uint16_t pad, uint16_t low, uint16_t high) {
    if (pad != player) return;
    std::lock_guard<std::mutex> lock(mailbox);
    pending.rumble = Motors{low, high};
}
void ml_pad_trigger_rumble(uint16_t pad, uint16_t left, uint16_t right) {
    if (pad != player) return;
    std::lock_guard<std::mutex> lock(mailbox);
    pending.triggers = Motors{left, right};
}
void ml_pad_request_motion(uint16_t pad, uint8_t type, uint16_t rate) {
    if (pad != player || type < LI_MOTION_TYPE_ACCEL || type > LI_MOTION_TYPE_GYRO) return;
    motionRates[type - LI_MOTION_TYPE_ACCEL].store(rate, std::memory_order_relaxed);
}
uint16_t ml_pad_motion_rate(uint8_t type) {
    if (type < LI_MOTION_TYPE_ACCEL || type > LI_MOTION_TYPE_GYRO) return 0;
    return motionRates[type - LI_MOTION_TYPE_ACCEL].load(std::memory_order_relaxed);
}
void ml_pad_light(uint16_t pad, uint8_t r, uint8_t g, uint8_t b) {
    if (pad != player) return;
    std::lock_guard<std::mutex> lock(mailbox);
    pending.rgb = RGB{r, g, b};
}
// Merge only fields selected in this update, including any trigger effects
// still waiting for the SDL owner. The first two reserved bytes in the
// original SDL effect layout are the headphone and speaker volume controls.
void ml_pad_output(uint16_t pad, uint16_t mask, const uint8_t *levels) {
    if (pad != player || !levels || !mask || (mask & ~0x1f)) return;
    std::lock_guard<std::mutex> lock(mailbox);
    auto& out = pending.effect;
    if (mask & 1) {
        out.validFlag1 |= 0x10;
        out.playerLeds = levels[0] & 0x1f;
    }
    if ((mask & 2) && levels[1] <= 2) {
        out.validFlag2 |= 0x01;
        out.ledBrightness = levels[1];
    }
    if ((mask & 4) && levels[2] <= 2) {
        out.validFlag1 |= 0x01;
        out.muteButtonLed = levels[2];
    }
    if (mask & 8) {
        out.validFlag0 |= 0x20;
        out.reserved[1] = levels[3];
    }
    if ((mask & 16) && levels[4] <= 127) {
        out.validFlag0 |= 0x10;
        out.reserved[0] = levels[4];
    }
}
void ml_pad_adaptive(uint16_t pad, uint8_t flags, uint8_t leftType, uint8_t rightType,
                     uint8_t* left, uint8_t* right) {
    if (pad != player || !left || !right) return;
    std::lock_guard<std::mutex> lock(mailbox);
    auto& out = pending.effect;
    out.validFlag0 |= flags & (DS_EFFECT_LEFT_TRIGGER | DS_EFFECT_RIGHT_TRIGGER);
    if (flags & DS_EFFECT_RIGHT_TRIGGER) {
        out.rightTriggerEffectType = rightType;
        SDL_memcpy(out.rightTriggerEffect, right, DS_EFFECT_PAYLOAD_SIZE);
    }
    if (flags & DS_EFFECT_LEFT_TRIGGER) {
        out.leftTriggerEffectType = leftType;
        SDL_memcpy(out.leftTriggerEffect, left, DS_EFFECT_PAYLOAD_SIZE);
    }
}
void ml_pad_haptics(uint16_t pad, uint32_t sequence, const uint8_t* pcm, uint16_t frames) {
    if (pad == player) DualSenseHaptics::receive(pad, sequence, pcm, frames);
}
void ml_pad_speaker(uint16_t pad, uint64_t owner, uint32_t generation, uint32_t sequence,
                    uint64_t position, uint16_t flags, const uint8_t* pcm, uint16_t frames) {
    if (pad == player) DualSenseHaptics::receiveSpeaker(pad, owner, generation, sequence, position, flags, pcm, frames);
}
