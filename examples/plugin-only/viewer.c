// Existing viewer. Its decoder pipes 720p I420 pictures into this loop.
// The consumer of stdout stands in for the application's usual frame sink.
#include "plugin_manager.h"
#include <stdio.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

#ifdef WITH_DRAW
int draw(M7PluginManager *manager, const M7OpenV1 *video);
#endif

static int play(M7PluginManager *manager, const M7OpenV1 *video) {
    static uint8_t pixels[1280 * 720 * 3 / 2];
    M7PluginSession *filters = m7_plugins_open(manager, "video-filter/1", video);
    if (!filters) {
        fprintf(stderr, "Cannot open filters: %s\n", m7_plugins_error());
        return 2;
    }

    int status = 0;
    uint32_t sequence = 0;
    for (;;) {
        size_t n = fread(pixels, 1, sizeof(pixels), stdin);
        if (!n && feof(stdin) && !ferror(stdin)) break;
        if (n != sizeof(pixels)) { status = 3; break; }

        M7FrameMeta meta = {.tags = {++sequence}};
        if (m7_plugins_filter(filters, pixels, n, &meta) < 0) {
            fprintf(stderr, "Filter failed: %s\n", m7_plugins_error());
            status = 4;
            break;
        }

        if (fwrite(pixels, 1, n, stdout) != n || fflush(stdout)) { status = 5; break; }
    }
    m7_plugins_close(filters);
    return status;
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "Usage: viewer PRIVATE_DATA TRUSTED_PACKAGE [state | other manager command]\n");
        return 1;
    }
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    M7PluginManager *manager = m7_plugins_create("org.example.viewer", "1.0.0", argv[1], argv[2]);
    if (!manager) {
        fprintf(stderr, "Cannot initialize plugins: %s\n", m7_plugins_error());
        return 1;
    }

    const M7OpenV1 video = {.size = sizeof(video), .width = 1280, .height = 720,
                            .fps = 240, .format = 1 /* VIDEO_FORMAT_H264 */};
    int status = 0;
    if (argc == 3) {
        status = play(manager, &video);
#ifdef WITH_DRAW
    } else if (argc == 4 && !strcmp(argv[3], "--draw")) {
        status = draw(manager, &video);
#endif
    } else {
        char *reply = m7_plugins_request(manager, argc - 3, (const char *const *)(argv + 3));
        if (reply) {
            if (fputs(reply, stdout) < 0) status = 5;
            m7_plugins_free(reply);
        } else {
            fprintf(stderr, "Plugin request failed (%s): %s\n", m7_plugins_error_code(), m7_plugins_error());
            status = 6;
        }
    }

    m7_plugins_destroy(manager);
    return fflush(stdout) ? 5 : status;
}
