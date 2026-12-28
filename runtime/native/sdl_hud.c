// Composite the classic stats after video repair, before the viewer's single swap.
#include <SDL3/SDL.h>
#include <inttypes.h>
#include <stdlib.h>
#include <string.h>
#include <ft2build.h>
#include FT_FREETYPE_H
#include "../../modules/client/hud_format.h"
#include "pacing_text.h"
#include "sdl_snapshot.h"

// Keep these dimensions in sync with the PyroWave HUD buffer. A custom
// layout can request the full stream block plus a graph and four more rows.
enum { WIDTH = 1180, STEP = 23, GRAPH_H = 120, ROWS = 24, HEIGHT = GRAPH_H + ROWS * STEP + 4 };
typedef struct {
    unsigned count;
    char text[ROWS][256];
    int graph;
} HudRows;
static const uint8_t classic[6] = {100, 6, 10, 11, 0, 0};
typedef struct {
    FT_Library library;
    FT_Face face;
    SDL_Texture *texture;
    SDL_Rect area;
    uint64_t refresh, revision;
    SdlTiming *timing; // Borrowed from the session, including when stats are hidden.
    uint8_t layout[6];
    int custom;
    M7HudFormatV1 format;
    M7CompactText compact;
    uint64_t swaps, presented;
    uint64_t matched_swaps, matched, accepted, worst_us;
    M7StreamStats previous;
    M7RemoteStats remote;
    // Rasterize each ModeSeven glyph only once. Numeric refreshes must not
    // run hundreds of FreeType loads on the presentation thread.
    uint32_t glyph[128][STEP][20];
    uint8_t advance[128];
    uint32_t pixels[HEIGHT][WIDTH];
} SdlHud;

void ml_sdl_hud_bind(SdlHud *h, M7HudFormatV1 format) {
    h->format = format;
}

void ml_sdl_hud_close(SdlHud *h) {
    if (!h) return;
    if (h->texture) SDL_DestroyTexture(h->texture);
    if (h->face) FT_Done_Face(h->face);
    if (h->library) FT_Done_FreeType(h->library);
    free(h);
}

SdlHud *ml_sdl_hud_create(SDL_Renderer *renderer, const uint8_t *font, int length,
                          SdlTiming *timing, const uint8_t layout[6]) {
    SdlHud *h = calloc(1, sizeof *h);
    if (!h) return NULL;
    h->timing = timing;
    memcpy(h->layout, layout, sizeof h->layout);
    h->custom = memcmp(layout+1, classic+1, 5) != 0;
    if (!h->timing) goto fail;
    if (FT_Init_FreeType(&h->library) ||
        FT_New_Memory_Face(h->library, font, length, 0, &h->face) ||
        FT_Set_Pixel_Sizes(h->face, 0, 20)) {
        SDL_SetError("Could not load ModeSeven");
        goto fail;
    }
    if (!renderer) return h; // Vulkan samples the cached raster directly.
    h->texture = SDL_CreateTexture(renderer, SDL_PIXELFORMAT_ARGB8888,
                                   SDL_TEXTUREACCESS_STREAMING, WIDTH, HEIGHT);
    if (!h->texture || !SDL_SetTextureBlendMode(h->texture, SDL_BLENDMODE_BLEND))
        goto fail;
    SDL_SetTextureScaleMode(h->texture, SDL_SCALEMODE_LINEAR);
    return h;
fail:
    ml_sdl_hud_close(h);
    return NULL;
}

static void cache_glyph(SdlHud *h, unsigned code) {
    uint8_t alpha[STEP+4][24] = {0};
    int advance = 12;
    if (code == 127) { // ModeSeven lacks U+00B1.
        for (int i=0; i<10; ++i) {
            memset(&alpha[9+i][7],255,2);
            memset(&alpha[13][3+i],255,1);
            memset(&alpha[14][3+i],255,1);
            memset(&alpha[19][3+i],255,1);
            memset(&alpha[20][3+i],255,1);
        }
    } else if (!FT_Load_Char(h->face, code, FT_LOAD_RENDER)) {
        FT_GlyphSlot g = h->face->glyph;
        advance = SDL_clamp((int)(g->advance.x>>6),1,20);
        for (int j=0; j<(int)g->bitmap.rows; ++j) {
            int y = 20-g->bitmap_top+j;
            if (y<2 || y>=STEP+2) continue;
            for (int i=0; i<(int)g->bitmap.width; ++i) {
                int x = 2+g->bitmap_left+i;
                if (x>=2 && x<advance+2) alpha[y][x] = g->bitmap.buffer[j*g->bitmap.pitch+i];
            }
        }
    }
    h->advance[code] = advance;
    for (int y=2; y<STEP+2; ++y) {
        for (int x=2; x<advance+2; ++x) {
            unsigned a = alpha[y][x], edge = alpha[y-2][x-2];
            for (int dy=-1; dy<=1; ++dy)
                for (int dx=-1; dx<=1; ++dx)
                    edge = SDL_max(edge,alpha[y+dy][x+dx]);
            if (edge)
                h->glyph[code][y-2][x-2] = (edge<<24) | ((212*a/edge)<<16) | ((255*a/edge)<<8);
        }
    }
}

// One horizontal point per accepted frame. Missing lane samples leave holes,
// particularly when the compositor supplies only a software timestamp.
static int graph(SdlHud *h) {
    M7GraphFrame points[64];
    unsigned n = ml_sdl_points(h->timing, points, SDL_arraysize(points));
    for (int y=0; y<GRAPH_H; ++y)
        for (int x=0; x<768; ++x)
            h->pixels[y][x] = 0xd0101520;
    for (unsigned i=0; i<n; ++i) {
        int x = (64 - n + i) * 12;
        const uint64_t values[] = {points[i].target_interval_us,
                                   points[i].submit_interval_us,
                                   points[i].display_interval_us};
        const uint32_t colors[] = {0xffbfc7d2, 0xff41d7fa, 0xfff56edc};
        for (unsigned lane=0; lane<3; ++lane) {
            if (!values[lane]) continue;
            int y = GRAPH_H - 1 - (int)(SDL_min(values[lane], 40000u)*(GRAPH_H-2)/40000);
            for (int k=0; k<4; ++k)
                h->pixels[y][x+4*lane+k] = h->pixels[y-1][x+4*lane+k] = colors[lane];
        }
    }
    return 768;
}

static int raster(SdlHud *h, const HudRows *lines) {
    const int offset = lines->graph ? GRAPH_H : 0;
    memset(h->pixels,0,(offset+lines->count*STEP+4)*sizeof h->pixels[0]);
    int width = lines->graph ? graph(h) : 0;
    for (unsigned row=0; row<lines->count; ++row) {
        int pen = 2;
        for (const unsigned char *p=(const unsigned char *)lines->text[row]; *p; ++p) {
            unsigned c = *p;
            if (c==0xc2 && p[1]==0xb1) { ++p; c=127; }
            if (c>127) continue;
            if (!h->advance[c]) cache_glyph(h,c);
            int advance = h->advance[c];
            if (pen+advance>WIDTH) break;
            for (int y=0; y<STEP; ++y)
                memcpy(&h->pixels[offset+row*STEP+y][pen],h->glyph[c][y],advance*sizeof(uint32_t));
            pen += advance;
        }
        width = SDL_max(width,pen+4);
    }
    h->area = (SDL_Rect){0,0,SDL_min(width,WIDTH),offset+lines->count*STEP+4};
    ++h->revision;
    if (!h->texture) return 0;
    return SDL_UpdateTexture(h->texture,&h->area,h->pixels,sizeof h->pixels[0]) ? 0 : -1;
}

static void append_line(HudRows *rows, const char *line) {
    if (*line && rows->count < ROWS)
        SDL_strlcpy(rows->text[rows->count++],line,sizeof rows->text[0]);
}

static void append_block(HudRows *rows, const char *text) {
    while (*text && rows->count < ROWS) {
        const char *end = strchr(text, '\n');
        size_t n = end ? (size_t)(end-text) : strlen(text);
        SDL_strlcpy(rows->text[rows->count++], text, SDL_min(n+1,sizeof rows->text[0]));
        if (!end) break;
        text = end+1;
    }
}

static void metric_row(HudRows *rows, const char *name, M7TimingMetric m) {
    char line[128];
    if (m.samples)
        snprintf(line,sizeof line,"%s: median %.2f / p95 %.2f ms",name,m.median_us/1000.,m.p95_us/1000.);
    else snprintf(line,sizeof line,"%s: N/A",name);
    append_line(rows,line);
}

// StatsLayout::renderer_bytes() is validated by the SDK before this call.
// The frame graph leads the display. Text blocks retain the supplied order.
static HudRows arrange(const SdlHud *h, const M7StreamLines *stream,
                       const M7CompactText *compact, const M7TimingSnapshot *s) {
    HudRows rows = {0};
    for (int i=1; i<=5 && h->layout[i]; ++i) {
        char line[256];
        switch (h->layout[i]) {
        case 1: metric_row(&rows,"Display interval",s->flip); break;
        case 2: metric_row(&rows,"Display minus target",s->error); break;
        case 3: metric_row(&rows,"CPU submit interval",s->submit); break;
        case 4: metric_row(&rows,"CPU render prep",s->prep); break;
        case 5: append_line(&rows,"No free presentation buffer: N/A"); break;
        case 6:
            for (unsigned j=0; j<stream->count; ++j) append_line(&rows,stream->text[j]);
            break;
        case 7:
            if (s->policy.active) {
                const M7PolicyStats *p = &s->policy;
                snprintf(line,sizeof line,"VRR budget: %.2f ms | Requested %.2f ms | Retiming %.2f ms",
                         p->applied_us/1000.,p->requested_us/1000.,p->extra_us/1000.);
                append_line(&rows,line);
                snprintf(line,sizeof line,"Input misses: %" PRIu64 "/%" PRIu64 " | Display hitches: %" PRIu64 "/%" PRIu64,
                         p->coverage_misses,p->coverage_frames,p->present_hitches,p->present_intervals);
                append_line(&rows,line);
            } else append_line(&rows,"VRR pacing: inactive");
            break;
        case 8: rows.graph = 1; break;
        case 9:
        case 11:
            if (*compact->latency) append_line(&rows,compact->latency);
            else if (h->custom) append_line(&rows,"Capture latency: N/A");
            if (h->layout[i]==9 && s->capture.eligible) {
                snprintf(line,sizeof line,"Clock-mapped captures: %" PRIu64 " | Matched display: %" PRIu64,
                         s->capture.eligible, s->capture.displayed);
                append_line(&rows,line);
            }
            break;
        case 10:
            if (*compact->policy) append_block(&rows,compact->policy);
            else if (h->custom) append_line(&rows,"VRR pacing: inactive");
            break;
        }
    }
    if (rows.graph && rows.count < ROWS) {
        memmove(rows.text+1,rows.text,rows.count*sizeof rows.text[0]);
        SDL_strlcpy(rows.text[0],"0-40 ms | Planned (grey) | Submit (blue) | Display (pink)",sizeof rows.text[0]);
        ++rows.count;
    }
    return rows;
}

// Session motion diagnostics include replacement flips and count misses per pair.
static void append_motion(char *out, size_t size, M7DisplayPacing display) {
    const uint64_t possible = display.presented ? display.presented-1 : 0;
    snprintf(out,size," | Motion misses %" PRIu64 " | Pairs %" PRIu64 "/%" PRIu64,
             display.misses,display.pairs,possible);
}

static void append_replay_score(M7StreamLines *lines, const M7PacingScore *score) {
    char *row = lines->text[lines->count++];
    char worst[32] = "N/A";
    if (score->eligible || score->unavoidable)
        snprintf(worst, sizeof worst, "%.3f ms", score->worst_us / 1000.);
    snprintf(row, sizeof lines->text[0],
             "Raw misses %" PRIu64 "/%" PRIu64 " | Worst error %s | Display matched %" PRIu64 "/%" PRIu64 " accepted",
             score->failed+score->unavoidable, score->eligible+score->unavoidable, worst,
             score->matched,score->accepted);
}

int ml_sdl_hud_draw(SdlHud *h, SDL_Renderer *renderer, uint64_t now,
                    uint32_t width, uint32_t height, int fps, const char *codec, void *tracker) {
    if (!h->area.w || now >= h->refresh) {
        M7StreamStats stats;
        ml_stats_read(now, &stats);
        M7RemoteStats remote;
        ml_stats_remote_read(now, &remote);
        M7PolicyStats policy = {0};
        M7PacingScore score = {0};
        int32_t flip = -1;
        M7RepaintStats repaint = ml_stats_repaint();
        int fixed = ml_feedback_snapshot(tracker,now,&policy,&flip,&repaint,&score);
        const M7DisplayHud displayHud = ml_feedback_display_hud(tracker,now);
        M7CompactText compact;
        ml_timing_compact(h->timing,now,&policy,&score,&displayHud,flip,&compact);
        if (fixed) SDL_strlcpy(compact.policy,"Fixed ULLM: one pending frame maximum\n",sizeof compact.policy);
        ml_stats_append_repaint(compact.policy,sizeof compact.policy,&repaint,0);
        const M7DisplayPacing display = ml_feedback_display_pacing(tracker);
        const uint64_t swaps = display.swaps, frames = display.presented;
        if (h->custom || !h->refresh || h->swaps != swaps || h->presented != frames ||
            h->matched_swaps != display.matched_swaps || h->matched != score.matched ||
            h->accepted != score.accepted || h->worst_us != score.worst_us ||
            memcmp(&stats, &h->previous, sizeof stats) ||
            memcmp(&remote, &h->remote, sizeof remote) ||
            strcmp(compact.policy,h->compact.policy) || strcmp(compact.latency,h->compact.latency)) {
            M7StreamLines lines;
            m7_stream_layout(&lines, &stats, &remote, width, height, fps, codec, policy.active && policy.goal_ppm);
            h->matched = score.matched;
            h->accepted = score.accepted;
            h->worst_us = score.worst_us;
            h->swaps = swaps;
            h->presented = frames;
            const int replay = !stats.live && display.fifo_version && stats.duration_us;
            if (replay) {
                // Local replay has no host or network.
                lines.count = 3;
                snprintf(lines.text[0], sizeof lines.text[0], "Replay v%u  %ux%u  %.1f decoded FPS",
                         display.fifo_version, width, height, stats.decoded * 1000000. / stats.duration_us);
                size_t used = strlen(lines.text[0]);
                append_motion(lines.text[0]+used, sizeof lines.text[0]-used, display);
                snprintf(lines.text[1], sizeof lines.text[1],
                         "Displayed %" PRIu64 "  |  FSR swaps %" PRIu64 "  |  Retimed %" PRIu64,
                         frames, swaps, display.retimed);
                snprintf(lines.text[2], sizeof lines.text[2], "GPU decode %.2f ms  |  Draw %.2f ms  |  Matched %.1f s",
                         stats.decode_samples ? stats.decode_us / (1000. * stats.decode_samples) : 0.,
                         stats.gpu_draw_us / 1000., display.evaluated_us / 1000000.);
            } else if (frames && stats.duration_us && lines.count >= 2) {
                char *row = lines.text[lines.count-1];
                size_t used = strlen(row);
                snprintf(row+used,sizeof lines.text[0]-used," | FSR swaps %" PRIu64 "/%" PRIu64 " (%.1f%%)",
                         swaps,frames,100.*swaps/frames);
                if (display.retimed) {
                    used = strlen(row);
                    snprintf(row+used, sizeof lines.text[0]-used, " | Retimed %" PRIu64, display.retimed);
                }
                if (frames > 1) {
                    // Keep coverage visible even when frame counts reach six digits.
                    char *rate = lines.text[1]; // received bitrate, also on local fixtures
                    used = strlen(rate);
                    append_motion(rate+used, sizeof lines.text[1]-used, display);
                }
            }
            h->matched_swaps = display.matched_swaps;
            if (display.fifo_version && display.matched_swaps && lines.count >= 3) {
                char *row = lines.text[2];
                size_t used = strlen(row);
                snprintf(row+used, sizeof lines.text[2]-used,
                         " | Swap phase misses %" PRIu64 "/%" PRIu64,
                         display.phase_misses, display.matched_swaps);
            }
            if (replay && !fixed && policy.active && policy.goal_ppm && score.window_us)
                append_replay_score(&lines, &score);
            h->compact = compact;
            if (!m7_hud_present(h->format,&stats,&remote,width,height,fps,codec,&lines,&compact)) {
                fprintf(stderr,"[stats] Invalid HUD output, using bundled text for this session\n");
                h->format = NULL;
            }
            M7TimingSnapshot snapshot = {0};
            if (h->custom)
                ml_sdl_snapshot(h->timing,now,tracker,fps,0,&snapshot,sizeof snapshot);
            HudRows rows = arrange(h,&lines,&compact,&snapshot);
            if (raster(h, &rows)) return -1;
            h->previous = stats;
            h->remote = remote;
        }
        h->refresh = now + 250000;
    }
    if (!renderer) return 0;
    int w, v;
    if (!SDL_GetCurrentRenderOutputSize(renderer, &w, &v)) return -1;
    if (w <= 16 || v <= 16) return 0;
    float scale = w >= 3840 && v >= 2160 ? 1.3f : 1.f;
    scale *= h->layout[0] / 100.f;
    scale = SDL_min(scale, (float)(w-16)/h->area.w);
    scale = SDL_min(scale, (float)(v-16)/h->area.h);
    SDL_Rect dst = {8, 8, h->area.w*scale, h->area.h*scale};
    SDL_FRect from, to;
    SDL_RectToFRect(&h->area, &from);
    SDL_RectToFRect(&dst, &to);
    if (!SDL_RenderTexture(renderer, h->texture, &from, &to)) return -1;
    return dst.y + dst.h;
}

const uint32_t *ml_sdl_hud_pixels(SdlHud *h, int *width, int *height, int *stride, uint64_t *revision) {
    *width = h->area.w;
    *height = h->area.h;
    *stride = WIDTH;
    *revision = h->revision;
    return &h->pixels[0][0];
}
