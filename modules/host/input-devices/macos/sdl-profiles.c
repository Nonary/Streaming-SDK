// Test the game-facing path separately. A working HID report does not guarantee
// that macOS GameController and SDL consume the device's packet format.
#include <SDL3/SDL.h>
#include <stdio.h>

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
    const SDL_GamepadType expected[] = {
        SDL_GAMEPAD_TYPE_XBOXONE, SDL_GAMEPAD_TYPE_XBOXONE,
        SDL_GAMEPAD_TYPE_PS4, SDL_GAMEPAD_TYPE_PS5,
        SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_PRO, SDL_GAMEPAD_TYPE_STEAM,
    };
    SDL_Gamepad *pad = NULL;
    bool pressed = false, released = false;
    int passed = 0;
    const Uint64 until = SDL_GetTicks() + 45000;
    while (passed < SDL_arraysize(expected) && SDL_GetTicks() < until) {
        SDL_Event event;
        while (SDL_PollEvent(&event)) {
            if (event.type == SDL_EVENT_GAMEPAD_ADDED && !pad) {
                pad = SDL_OpenGamepad(event.gdevice.which);
                if (!pad || SDL_GetGamepadType(pad) != expected[passed]) {
                    fprintf(stderr, "Unexpected controller at position %d\n", passed);
                    goto done;
                }
                printf("SDL opened %s\n", SDL_GetGamepadName(pad));
                pressed = released = false;
            }
        }
        if (pad && !SDL_GamepadConnected(pad)) {
            if (!pressed || !released) {
                fprintf(stderr, "Input not observed. Press=%d release=%d\n", pressed, released);
                goto done;
            }
            SDL_CloseGamepad(pad);
            pad = NULL;
            passed++;
        }
        if (pad) {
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
        }
        SDL_Delay(5);
    }
done:
    if (pad) SDL_CloseGamepad(pad);
    SDL_Quit();
    printf("SDL input and removal passed for %d of %zu gamepads\n", passed, SDL_arraysize(expected));
    return passed != SDL_arraysize(expected);
}
