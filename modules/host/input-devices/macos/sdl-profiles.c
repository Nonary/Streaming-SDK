// Test the game-facing path separately. A working HID report does not guarantee
// that macOS GameController and SDL consume the device's packet format.
#include <SDL3/SDL.h>
#include <stdio.h>
#include <stdlib.h>

// Samples correspond to the two alternating poses in usbip_profiles.rs.
// SDL returns rad/s and m/s². Check the sign and scale of all three axes.
static int motion_seen(SDL_Gamepad *pad) {
    float gyro[3], accel[3];
    if (!SDL_GetGamepadSensorData(pad, SDL_SENSOR_GYRO, gyro, 3) ||
        !SDL_GetGamepadSensorData(pad, SDL_SENSOR_ACCEL, accel, 3))
        return 0;
    for (int sign = -1; sign <= 1; sign += 2) {
        if (SDL_fabsf(gyro[0] - sign * 1.570796f) < 0.04f &&
            SDL_fabsf(gyro[1] + sign * 0.785398f) < 0.025f &&
            SDL_fabsf(gyro[2] - sign * 0.392699f) < 0.02f &&
            SDL_fabsf(accel[0] - sign * 2.5f) < 0.1f &&
            SDL_fabsf(accel[1] - 9.80665f) < 0.1f &&
            SDL_fabsf(accel[2] + sign * 1.25f) < 0.1f)
            return sign < 0 ? 1 : 2;
    }
    return 0;
}

// The exporter waits for SDL to finish enumerating or removing the
// previous device before attaching the next one.
static bool ready(int index) {
    char name[32];
    snprintf(name, sizeof(name), "ready-%d", index);
    FILE *file = fopen(name, "wx");
    return file && fclose(file) == 0;
}

int main(void) {
    setbuf(stdout, NULL);
    SDL_SetHint(SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS, "1");
    SDL_SetHint("SDL_JOYSTICK_HIDAPI_STEAM", "1");
    SDL_SetHint("SDL_JOYSTICK_HIDAPI_STEAM_CONTROLLER", "1");
    if (!SDL_Init(SDL_INIT_GAMEPAD)) {
        fprintf(stderr, "SDL_Init failed: %s\n", SDL_GetError());
        return 1;
    }
    int count = 0;
    SDL_JoystickID *existing = SDL_GetJoysticks(&count);
    if (!existing || count) {
        fprintf(stderr, "This check needs an idle Mac without other gamepads.\n");
        SDL_free(existing);
        SDL_Quit();
        return 1;
    }
    SDL_free(existing);
    if (!ready(0)) {
        SDL_Quit();
        return 1;
    }
    const SDL_GamepadType expected[] = {
        SDL_GAMEPAD_TYPE_XBOXONE, SDL_GAMEPAD_TYPE_XBOXONE,
        SDL_GAMEPAD_TYPE_PS4, SDL_GAMEPAD_TYPE_PS5,
        SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_PRO, SDL_GAMEPAD_TYPE_STEAM,
    };
    SDL_Gamepad *pad = NULL;
    SDL_JoystickID attached_id = 0;
    const bool hotplug = getenv("SDK_TEST_HOTPLUG") != NULL;
    bool pressed = false, released = false, verified = false;
    const Uint16 xbox_products[] = {0x02fd, 0x0b13};
    const Uint16 motors[][2] = {{32768, 0}, {0, 49152}, {65535, 32896}};
    Uint64 attached = 0;
    int passed = 0, poses = 0, pulses = 0;
    const Uint64 until = SDL_GetTicks() + 45000;
    while (passed < SDL_arraysize(expected) && SDL_GetTicks() < until) {
        SDL_Event event;
        while (SDL_PollEvent(&event)) {
            if (event.type == SDL_EVENT_GAMEPAD_REMOVED && attached_id && event.gdevice.which == attached_id) {
                if (!verified || (hotplug && !pad)) {
                    fprintf(stderr, "Controller removed early. Press=%d release=%d pulses=%d motion=%d\n",
                            pressed, released, pulses, poses);
                    goto done;
                }
                if (pad) {
                    SDL_CloseGamepad(pad);
                    pad = NULL;
                }
                attached_id = 0;
                if (!ready(passed + 1)) goto done;
                if (++passed == SDL_arraysize(expected)) break;
            }
            if (event.type == SDL_EVENT_GAMEPAD_ADDED && !attached_id) {
                attached_id = event.gdevice.which;
                pad = SDL_OpenGamepad(event.gdevice.which);
                if (!pad || SDL_GetGamepadType(pad) != expected[passed]) {
                    fprintf(stderr, "Unexpected controller at position %d\n", passed);
                    goto done;
                }
                printf("SDL opened %s\n", SDL_GetGamepadName(pad));
                pressed = released = verified = false;
                attached = SDL_GetTicks();
                poses = pulses = 0;
                if (expected[passed] == SDL_GAMEPAD_TYPE_XBOXONE) {
                    if (SDL_GetGamepadVendor(pad) != 0x045e ||
                        SDL_GetGamepadProduct(pad) != xbox_products[passed] ||
                        SDL_GamepadHasSensor(pad, SDL_SENSOR_GYRO) ||
                        SDL_GamepadHasSensor(pad, SDL_SENSOR_ACCEL)) {
                        fprintf(stderr, "Unexpected Xbox identity or sensors\n");
                        goto done;
                    }
                } else if (!SDL_SetGamepadSensorEnabled(pad, SDL_SENSOR_GYRO, true) ||
                           !SDL_SetGamepadSensorEnabled(pad, SDL_SENSOR_ACCEL, true)) {
                    fprintf(stderr, "Enabling motion failed: %s\n", SDL_GetError());
                    goto done;
                }
            }
        }
        if (pad) {
            if (expected[passed] == SDL_GAMEPAD_TYPE_XBOXONE) {
                if (pulses < SDL_arraysize(motors) && SDL_GetTicks() - attached >= 500 + 750 * pulses) {
                    if (!SDL_RumbleGamepad(pad, motors[pulses][0], motors[pulses][1], 250)) {
                        fprintf(stderr, "Rumble failed: %s\n", SDL_GetError());
                        goto done;
                    }
                    pulses++;
                }
            } else {
                poses |= motion_seen(pad);
            }
            bool south = SDL_GetGamepadButton(pad, SDL_GAMEPAD_BUTTON_SOUTH);
            int x = SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFTX);
            int y = SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFTY);
            int t = SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFT_TRIGGER);
            if (!pressed && south && x > 12000 && y < -12000 && t > 30000) {
                pressed = true;
                printf("South pressed, left X=%d Y=%d trigger=%d\n", x, y, t);
            }
            if (pressed && !south && SDL_abs(x) < 2000 && SDL_abs(y) < 2000 && t < 100)
                released = true;

            // Hotplug exercises the normal game path with an open handle
            // and active sensors throughout detach. Both modes require SDL
            // to report removal of this exact instance.
            bool complete = expected[passed] == SDL_GAMEPAD_TYPE_XBOXONE
                ? pulses == SDL_arraysize(motors) && SDL_GetTicks() - attached >= 2600
                : poses == 3;
            verified = pressed && released && complete;
            if (verified && !hotplug) {
                SDL_CloseGamepad(pad);
                pad = NULL;
            }
        }
        SDL_Delay(5);
    }
done:
    if (pad) SDL_CloseGamepad(pad);
    SDL_Quit();
    printf("SDL profile checks passed for %d of %zu gamepads\n", passed, SDL_arraysize(expected));
    return passed != SDL_arraysize(expected);
}
