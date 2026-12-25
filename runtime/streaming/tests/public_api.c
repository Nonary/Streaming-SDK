/* This test includes only the standalone header, as a third-party client would. */
#include "stream_compat.h"
#include <assert.h>
#include <string.h>

static void check(void *arg, const VsFrameV1 *frame) {
    unsigned *calls = arg;
    assert(frame->version == 1 && frame->size >= sizeof(*frame));
    assert(frame->bytes == 3 && !memcmp(frame->data, "abc", 3));
    assert(frame->count == 1 && frame->critical == 1);
    assert(frame->packets[0].size == 3 && frame->packets[0].flags == VS_RECORD_START);
    assert(frame->sequence == *calls + 1);
    assert(frame->source_us == *calls * 1000);
    ++*calls;
}

int main(void) {
    const uint8_t offer[] =
        "v=0\r\ns=Desktop\r\na=rtpmap:99 PYROWAVE/90000\r\n"
        "a=x-ss-pyrowave.bitstream:186f0393\r\n";
    char attributes[512];
    assert(!vs_pyrowave_announce(0x800000, 0, 0, 0, offer, sizeof(offer)-1, attributes, 2));
    assert(!attributes[0]);
    unsigned kind = vs_pyrowave_announce(0x800000, 0, 0, 975, offer,
                                         sizeof(offer)-1, attributes, sizeof(attributes));
    assert(kind == VS_RECORDS);
    assert(strstr(attributes, "bitStreamFormat:3 "));
    assert(strstr(attributes, "pyrowavePaceMbps:975 "));
    assert(!vs_receiver_create(99, 256, 0));
    VsReceiver *rx = vs_receiver_create(kind, 256, 0);
    assert(rx);
    unsigned calls = 0;
    uint8_t packet[272] = {
        0x90, 0, 0, 1, 0xff, 0xff, 0xff, 0xf0,
        [20]=1, [24]=7, [25]=0x80, [30]=0x40,
        [32]=1, 0, 0, 2, 11, 0, 1, 0, 'a', 'b', 'c'
    };
    assert(vs_receiver_push(rx, packet, sizeof(packet), 1, 0, check, &calls) == 1);
    assert(vs_receiver_push(rx, packet, sizeof(packet), 2, 0, check, &calls) == 0);
    packet[3] = packet[20] = 2;
    memset(packet + 4, 0, 3);
    packet[7] = 74; /* 90 ticks, crossing the RTP clock wrap */
    assert(vs_receiver_push(rx, packet, sizeof(packet), 1001, 0, check, &calls) == 1);
    assert(vs_receiver_push(rx, NULL, 0, 1002, 0, check, &calls) == 0);
    assert(calls == 2);
    vs_receiver_destroy(rx);

    uint8_t out[128], descriptor[76] = {1}, opus[2] = {1,2};
    assert(!vs_controller_binding(-1, 3, out, sizeof(out)));
    assert(vs_controller_binding(0, 3, out, sizeof(out)) == 20);
    assert(out[4] == 9 && out[7] == 0x55 && out[12] == 3);
    assert(vs_controller_attributes(2, descriptor, 76, out, sizeof(out)) == 84);
    assert(out[4] == 8 && out[8] == 2);
    assert(vs_controller_status(3, 5, out, sizeof(out)) == 12);
    assert(!vs_controller_status(3, 5, out, 11));
    assert(vs_controller_opus(2, 1, 480, opus, 2, out, sizeof(out)) == 14);
    assert(vs_controller_feedback(0x5502, (const uint8_t[]){2,0,3,4,5}, 5) == 2);
    assert(vs_controller_feedback(0x5502, (const uint8_t[]){16,0,3,4,5}, 5) == -1);
    return 0;
}
