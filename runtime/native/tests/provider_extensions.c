// Independent consumer of the installed headers. No client-private symbols.
#include "provider_extensions.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void record(const char *event) {
#ifdef RESULT
    FILE *f = fopen(RESULT, "a");
    if (!f) abort();
    fprintf(f, "%s\n", event);
    fclose(f);
#else
    (void)event;
#endif
}

static void *start(const M7OpenV1 *info) {
    static int step;
    if (info->size < sizeof(*info)) return NULL;
    step = 0;
    record("open");
    return &step;
}
static void finish(void *p) { (void)p; record("close"); }
static void reset(void *p) { (void)p; }
static int32_t map(void *p, const M7FocusedEventV1 *e, M7InputReportV1 *out, uint32_t n) {
    if (e->base.kind != M7_FOCUSED_POLL) return M7_DESKTOP_DEFAULT;
    if (getenv("M7_TEST_HELD_KEY")) {
        if (!n || *(int*)p) return 0;
        *(int*)p=1;
        out[0].base=(M7DesktopReportV1){M7_SEND_KEY,0,65,1};
        return 1;
    }
    if (e->now_us == 456 && n >= 7 && e->contacts_supported) {
        out[0].base=(M7DesktopReportV1){M7_SEND_BUTTON,0,1,1};
        out[1].base=(M7DesktopReportV1){M7_SEND_RELATIVE,0,9,-5};
        out[2]=(M7InputReportV1){.base={M7_SEND_TOUCH,0,70,30},.pointer_id=1,.phase=1,.pressure=0.7f};
        out[3]=(M7InputReportV1){.base={M7_SEND_PEN,0,90,40},.tool=1,.phase=1,.tilt=30};
        out[4].base=(M7DesktopReportV1){M7_SET_POINTER,0,1,0};
        out[5].base=(M7DesktopReportV1){M7_LOCAL_ACTION,0,M7_LOCAL_FULLSCREEN,0};
        out[6].base=(M7DesktopReportV1){M7_PAD_BUTTONS,0,0x1000,0};
        return 7;
    }
    if (n < 8 || e->now_us != 123 || e->viewport.source[2] != 1) return -1;
    for (int i=0; i<8; i++)
        out[i].base = (M7DesktopReportV1){M7_SEND_KEY, 0, 65 + (i<4 ? i : 7-i), i<4};
    return 8;
}
static int32_t audio(void *p, const int16_t *data, uint32_t n) {
    (void)data;
    if (getenv("M7_TEST_PULSE") && *(int*)p) return 1; // drop the second CHUNK
    *(int*)p += n;
    return 0;
}
static int32_t audio_view(void *p, const M7DataViewV1 *v) {
    if (v->event != M7_DATA_CHUNK) return 0;
    return audio(p, NULL, (uint32_t)(v->bytes / v->frame_bytes));
}
static int32_t position(void *p, uint64_t now, M7AudioClockV1 *out) {
    *out = (M7AudioClockV1){*(int*)p,now,48000,7};
    return 1;
}
#ifndef OMIT_FEEDBACK
M7_MEDIA_EXPORT int32_t m7_poll_local_feedback_v1(void *p, uint64_t now, M7LocalFeedbackV1 *out) {
    (void)now;
    if (!strcmp(SLOT,"desktop-input")) {
        if (getenv("M7_TEST_HELD_KEY") && *(int*)p != 1) return 0;
        if (getenv("M7_TEST_HELD_KEY")) *(int*)p = 2; // one pulse per press
        *out = (M7LocalFeedbackV1){3,4,15};
    } else {
        if (getenv("M7_TEST_PULSE")) record("poll");
        if (!*(int*)p) return 0;
        *out = (M7LocalFeedbackV1){8,9,25};
    }
    if (getenv("M7_TEST_PULSE")) out->duration_ms = 250;
    return 1;
}
#endif
static int32_t attributes(void *p, uint8_t index, uint8_t *out, uint32_t n) {
    (void)p;
    // The device plugin owns this particular native descriptor layout.
    if (index || n != 76) return -1;
    if (getenv("M7_TEST_BAD_ATTRIBUTES")) return (int32_t)n - 1;
    memset(out, 0, n);
    out[75] = 13;
    return (int32_t)n;
}
static int32_t attached(void *p, uint8_t index) {
    (void)p;
    return index == 1 || index == 2;
}
static int32_t battery_at(void *p, uint8_t index, uint8_t *state, uint8_t *percent) {
    (void)p;
    if (index != 1) return 0;
    *state = 2; *percent = getenv("M7_TEST_BAD_BATTERY") ? 101 : 77;
    return 1;
}
static int32_t controllers(void *p, M7ControllerV1 *out, uint32_t n) {
    (void)p;
    if (n < 3) return -1;
    out->family = 4;
    if (getenv("M7_TEST_PRIMARY")) out->state.buttons=0x1000;
    out[1].family = 2;
    out[2].family = 1;
    return 3;
}
static int32_t details(void *p, M7PadDetailsV2 *d) {
    (void)p;
    d->device = 123;
    d->capabilities = 0xc93a;
    d->fingers = d->motion = 1;
    d->contact[0][1] = 0.25f;
    d->sensor[0][0] = -0.5f;
    return 1;
}
static int32_t surface(void *p, uint8_t index, M7SurfaceV1 *s) {
    (void)p;
    if (index != 1) return 0;
    s->fingers = 2;
    s->contact[1][0] = 0.75f;
    return 1;
}
static void payload(void *p, uint32_t kind, uint32_t seq, const M7DataViewV1 *v) {
    (void)p; (void)seq;
    if (v->size < sizeof(*v) || v->event != M7_DATA_CHUNK || !v->bytes ||
        v->bytes != v->record_bytes || v->offset || v->data[v->bytes-1] != 3) abort();
    if (kind == M7_WAVEFORM && v->channels == 2 && v->rate == 48000 && v->frame_bytes == 4 &&
        !strcmp(v->encoding,"pcm_s16le")) record("wave");
    if (kind == M7_DEVICE_REPORT && !v->channels && !v->rate && !v->frame_bytes)
        record(v->bytes > 960 ? "wide" : "device");
}
static void feedback(void *p, const M7FeedbackV1 *e) {
    (void)p;
    if (e->kind == M7_FEEDBACK_RESET) record("reset");
    if (e->kind == M7_MOTORS && e->low == 7) record("motors");
    if (e->kind == M7_WAVEFORM && e->bytes == 960 && e->data[959] == 3) record("wave");
    if (e->kind == M7_LOCAL_MOTORS && e->duration_ms) {
        if (getenv("M7_TEST_HELD_KEY") && e->low == 3) record("desktop");
        else if (getenv("M7_TEST_PULSE") && e->low == 8) record("audio");
        else record("local");
    }
    if (e->kind == M7_DEVICE_REPORT && e->bytes == 1 && e->data[0] == 3) record("device");
}
static int32_t filter(void *p, uint8_t *b, size_t n, const M7FrameMeta *meta) {
    (void)p; (void)meta;
    if (!n) return -1;
    b[0] = 43;
    return 0;
}
static void viewport(void *p, M7ViewportV1 *v) { (void)p; v->source[2] = 0.5f; }
static int32_t schedule(void *p, const M7FrameMeta *meta, uint32_t interval,
                        uint32_t *offsets, uint32_t capacity) {
    (void)p; (void)meta;
    if (capacity < 2 || interval < 4) return 0;
    offsets[0] = interval / 4;
    offsets[1] = interval * 3 / 4;
    return 2;
}
static int32_t extra(void *p, uint8_t *b, size_t n, const M7FrameMeta *meta, uint64_t now, uint32_t index) {
    (void)p; (void)meta;
    (void)now; // A process-relative clock may start at zero.
    if (!n || b[0] != 43) return -1;
    if (index > 1) return -1;
    b[0] += 1 + index;
    return 1;
}
static int32_t redraw(void *p, uint64_t now) {
    (void)p;
    return now != 0;
}
static void submission(void *p, uint32_t generated, uint32_t ok) {
    (void)p;
    if (generated && ok) record("extra");
}

static void connected(void *p, const uint8_t *data, size_t n) {
    (void)p;
    if (n && data[0]=='{') record("connected");
}
static void block(void *p, const M7BlockV1 *b) {
    (void)p;
    if (b->frame==42 && b->outcome==M7_BLOCK_RECOVERED) record("block");
}
static void arrival(void *p, const M7ArrivalV1 *a, const uint8_t *data) {
    (void)p;
    if (a->frame==42 && a->rtp==90 && a->bytes==2 && a->rtt_ms==15)
        record(!data ? "no bytes" : data[1]==99 ? "unit" : "invalid");
}
static void decoded(void *p, const M7DecodedV1 *d) {
    (void)p;
    if (d->frame==42 && d->output_us) record("decoded");
}
static void presentation(void *p, const M7PresentationV1 *s) {
    (void)p;
    if (s->kind==M7_DISJOINT) record("disjoint");
    if (s->kind==M7_PRESENT_CALL && s->time_us==80) record("present");
    if (s->id==77 && s->kind==M7_SUBMISSION && s->frame==42 && s->accepted) record("submitted");
    if (s->id==77 && s->kind==M7_DISPLAY && s->time_us==88) record("display");
}
static void audio_clock(void *p, const M7AudioClockV1 *a) {
    (void)p;
    if (a->position==240 && a->rate==48000 && a->discontinuity==7) record("clock");
}
static void message(void *p, uint32_t id, const uint8_t *data, size_t len) {
    (void)p;
    record(id==24576 && len==2 && data[0]==1 ? "received" : "invalid");
}
static int32_t poll(void *p, uint64_t now, M7ProposalV1 *out, uint8_t *data, uint32_t capacity) {
    const char request[] = "{\"operation\":\"sample\"}";
    if (!now || capacity < sizeof(request)) return M7_HOOK_IDLE;
    int *step=p;
    if (*step==0) {
        (*step)++;
        *out=(M7ProposalV1){1,24576,2}; // receive-only
        return M7_HOOK_MESSAGE;
    }
    if (*step==1) {
        (*step)++;
        *out=(M7ProposalV1){2,0,sizeof(request)-1};
        memcpy(data,request,out->length);
        return M7_HOOK_REQUEST;
    }
    if (*step==2) {
        (*step)++;
        *out=(M7ProposalV1){3,24577,2};
        data[0]=17; data[1]=18;
        return M7_HOOK_MESSAGE;
    }
    // Exercise both delivery variants without teaching the host a payload.
    if (*step==3) {
        (*step)++;
        *out=(M7ProposalV1){4,24577 | (1u<<16),2};
        data[0]=17; data[1]=18;
        return M7_HOOK_MESSAGE;
    }
    if (*step==4 || *step==5) {
        *out=(M7ProposalV1){(uint32_t)++*step,24578,1};
        data[0]=8; // index into the advertised nine-element list
        return M7_HOOK_MESSAGE;
    }
    if (*step==6) {
        (*step)++;
        *out=(M7ProposalV1){7,24579,72};
        memset(data,0,72);
        return M7_HOOK_MESSAGE;
    }
    return M7_HOOK_IDLE;
}
static void result(void *p, uint32_t tag, int32_t accepted, const uint8_t *data, size_t len) {
    (void)p;
    if (tag==1 && !accepted) record("refused");
    if (tag==5 && accepted) record("selection");
    if (tag==6 && !accepted) record("changed");
    if (tag==7 && accepted) record("datagram");
    if (tag==4 && accepted && !len) record("variant");
    if (tag==3 && accepted && !len) record("sent");
    if (tag==2 && accepted && len && data[0]=='{') record("reply");
}
static void gap(void *p, uint64_t n) { (void)p; if (n) record("gap"); }

// This disposable peer sends exactly these two documents. Compare the
// complete hex body, including session_id. No private client parser needed.
static int32_t prepare(void *p, const uint8_t *json, size_t len) {
    (void)p;
    const char expected[] = "\"body\":\"7b226f6b223a747275652c2273657373696f6e5f6964223a22616263227d\"";
    for (size_t i=0; i+sizeof(expected)-1<=len; ++i)
        if (!memcmp(json+i,expected,sizeof(expected)-1)) return 1;
    return 0;
}
static void counters(void *p, const M7CountersV1 *c) {
    if (*(int*)p) return;
    const M7BlockTotalsV1 *r = &c->outcomes[M7_BLOCK_RECOVERED];
    if (r->blocks==1 && r->data==6 && r->parity==2 && r->received_data==5 &&
        r->received_parity==1 && c->outcomes[M7_BLOCK_COMPLETE].blocks==10 &&
        c->frames_recovered==1 && c->wire_bytes==1420 && c->datagrams==1 &&
        c->invalid==1 && c->late==1 && c->reordered==1 && c->duplicates==1 &&
        c->idr_requests==1 && c->rfi_requests==1 && c->queue_depth==3 &&
        c->queue_drops==2 && c->assembled==1 && c->decoded==1) record("totals");
}

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static M7MapperV1 mapper;
    static M7AudioOutputV2 sink;
    static M7PadSourceV2 pad;
    static M7VideoLayerV2 layer;
    static M7SessionHooksExV1 hooks;
    M7MediaV1 base={.version=M7_MEDIA_ABI,.id="core." SLOT ".test",.contract=SLOT "/1",
        .open=start,.close=finish,.reset=reset,.capabilities=M7_ROLE_V2};
    if (getenv("M7_TEST_STALE") && !strcmp(SLOT,getenv("M7_TEST_STALE"))) base.capabilities=M7_EXTENDED_ROLE;
    if (!strcmp(SLOT,"desktop-input")) {
        base.size=sizeof(mapper); base.capabilities=M7_EXTENDED_ROLE|M7_LOCAL_FEEDBACK_SOURCE;
        mapper=(M7MapperV1){base,map};
        return &mapper.base;
    }
    if (!strcmp(SLOT,"audio-output")) {
        base.size=sizeof(sink); base.audio=audio;
        if (!getenv("M7_TEST_CLOCK_ONLY")) base.capabilities |= M7_LOCAL_FEEDBACK_SOURCE;
        if (getenv("M7_TEST_PULSE_ONLY")) {
            base.size=sizeof(base); base.capabilities=M7_LOCAL_FEEDBACK_SOURCE;
        }
        if (getenv("M7_TEST_VIEW_PULSE")) {
            static M7AudioOutputExV2 ext;
            base.size=sizeof(ext);
            base.capabilities |= M7_DATA_VIEW;
            base.audio=NULL;
            ext=(M7AudioOutputExV2){{base,position},audio_view};
            return &ext.output.base;
        }
        sink=(M7AudioOutputV2){base,position};
        return &sink.base;
    }
    if (!strcmp(SLOT,"controller-source")) {
        base.size=sizeof(pad); base.controllers=controllers;
        pad=(M7PadSourceV2){{base,NULL},details,feedback,surface,attached,battery_at,attributes};
        if (getenv("M7_TEST_NO_BATTERY")) pad.battery_at=NULL;
        if (!getenv("M7_TEST_LEGACY_PAD")) {
            static M7PadSourceExV2 ext;
            pad.controller.base.size=sizeof(ext);
            pad.controller.base.capabilities |= M7_DATA_VIEW;
            ext=(M7PadSourceExV2){pad,payload};
            return &ext.source.controller.base;
        }
        return &pad.controller.base;
    }
    if (!strcmp(SLOT,"video-filter")) {
        base.size=sizeof(layer); base.filter=filter;
        layer=(M7VideoLayerV2){base,viewport,schedule,extra,submission,NULL};
        if (getenv("M7_TEST_REDRAW")) {
            layer.schedule=NULL; layer.extra=NULL; layer.redraw=redraw;
        }
        if (getenv("M7_TEST_BAD_LAYER")) layer.schedule=NULL;
        return &layer.base;
    }
    base.size=sizeof(hooks); base.capabilities=M7_EXTENDED_FACTS;
    hooks.prepare=prepare; hooks.counters=counters;
    hooks.hooks=(M7SessionHooksV1){base,connected,block,arrival,decoded,presentation,audio_clock,message,poll,result,gap};
    return &hooks.hooks.base;
}
