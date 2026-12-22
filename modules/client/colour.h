// ST 2084 EOTF, BT.2020 to BT.709 linear primaries, luminance-preserving
// Reinhard shoulder (203 nit diffuse reference), then SDR gamma 2.2.
#include <math.h>
#include <stdint.h>
typedef struct {
  float pq[1024];
  uint16_t gamma[4096];
} ToneMap;
static void tone_init(ToneMap *t) {
  for (int i = 0; i < 1024; i++) {
    double x = pow(i / 1023., 32. / 2523.);
    t->pq[i] = (float)(10000. / 203. *
                       pow(fmax(x - 3424. / 4096., 0.) /
                               (2413. / 128. - 2392. / 128. * x),
                           16384. / 2610.));
  }
  for (int i = 0; i < 4096; i++)
    t->gamma[i] = (uint16_t)lrint(1023 * pow(i / 4095., 1. / 2.2));
}
static uint32_t tone_channel(ToneMap *t, float v) {
  int n = (int)(v * 4095.f + .5f);
  return t->gamma[n < 0 ? 0 : n > 4095 ? 4095 : n];
}
static uint32_t tone_pixel(ToneMap *t, uint32_t c) {
  float r = t->pq[c & 1023], g = t->pq[(c >> 10) & 1023],
        b = t->pq[(c >> 20) & 1023];
  float k = 1.f / (1.f + .2627f * r + .678f * g + .0593f * b);
  return 0xc0000000u |
         tone_channel(t, k * (1.6605f * r - .5876f * g - .0729f * b)) |
         (tone_channel(t, k * (-.1246f * r + 1.1329f * g - .0083f * b)) << 10) |
         (tone_channel(t, k * (-.0182f * r - .1006f * g + 1.1188f * b)) << 20);
}
