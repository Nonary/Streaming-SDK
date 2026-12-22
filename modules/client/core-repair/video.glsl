// Both adapters estimate motion between unmodified, pre-HUD originals.
#ifdef SOOKI_VULKAN
layout(binding=2) uniform sampler2D history[3];
layout(binding=3) uniform sampler2D field;
ivec2 MotionSize() { return textureSize(planes[0], 0); }
ivec2 DisplaySize() { return outputSize; }
#define LoadPreviousBackbuffer(p) sampleRgb(history, (vec2(p)+.5)/MotionSize())
#define LoadCurrentBackbuffer(p) sampleRgb(planes, (vec2(p)+.5)/MotionSize())
#define FFX_SAMPLE_VIDEO(current,coords) ((current) ? currentSample(coords) : sampleRgb(history,coords))
bool videoMatch(vec3 a, vec3 b) {
    return all(lessThanEqual(abs(a-b),vec3(.14)));
}
#else
layout(binding=0) uniform sampler2D previous;
layout(binding=1) uniform sampler2D following;
layout(binding=2) uniform sampler2D field;
uniform float phase;
out vec4 color;
ivec2 DisplaySize() { return textureSize(previous, 0); }
ivec2 MotionSize() { return DisplaySize(); }
#define LoadPreviousBackbuffer(p) texelFetch(previous,p,0).rgb
#define LoadCurrentBackbuffer(p) texelFetch(following,p,0).rgb
#endif
int tileSize() {
    ivec2 s = MotionSize();
    return s.x > 1920 || s.y > 1080 ? 32 : 16;
}

#ifdef MOTION
#ifndef SOOKI_VULKAN
float errorAt(ivec2 center, ivec2 d) {
    float sum = 0;
    ivec2 limit = MotionSize()-1;
    for (int y=-1; y<=0; ++y)
    for (int x=-1; x<=0; ++x) {
        ivec2 p = center + ivec2(x,y);
        vec3 a = LoadPreviousBackbuffer(clamp(p+d,ivec2(0),limit));
        vec3 b = LoadCurrentBackbuffer(clamp(p-d,ivec2(0),limit));
        sum += dot(abs(a-b), vec3(.25,.5,.25));
    }
    return sum/4 + .0005 * dot(abs(vec2(d)),vec2(1));
}
void main() {
    ivec2 center = ivec2(gl_FragCoord.xy)*tileSize()+tileSize()/2;
    ivec2 best = ivec2(0);
    float base = errorAt(center,best);
    float cost = base;
    if (base >= .01 && base <= .22) {
        for (int stepSize=4; stepSize>0 && cost>.003; stepSize/=2) {
            ivec2 origin = best;
            for (int j=-1; j<=1; ++j)
            for (int i=-1; i<=1; ++i) {
                if (i==0 && j==0) continue;
                ivec2 d = origin + stepSize*ivec2(i,j);
                float score = errorAt(center,d);
                if (score < cost) { best=d; cost=score; }
            }
        }
    }
    color = vec4(best,cost,base);
}
#endif
#else
#define FfxFloat32 float
#define FfxFloat32x2 vec2
#define FfxFloat32x3 vec3
#define FfxFloat32x4 vec4
#define FfxInt32x2 ivec2
#define FfxUInt32x2 ivec2
#define FfxBoolean bool
#define ffxMax max
#define ffxMin min
#define ffxLerp mix
#define ffxSaturate(x) clamp(x,0.,1.)
#define ffxPow pow
#define FFX_EQUAL equal
#define FFX_FRAMEINTERPOLATION_EPSILON 1e-6
#define ColorRectBase() ivec2(0)
#define ColorRectSize DisplaySize
#define InterpolationRectBase ColorRectBase
#define InterpolationRectSize DisplaySize
#define RenderSize DisplaySize
#define GetMaxRenderSize DisplaySize
#define RawRGBToLinear(c) ((c)*(c))
#define SampleDisocclusionMask(uv) vec2(1)
#define FrameIndexSinceLastReset() 10
#define StoreFrameinterpolationOutput(p,v) color=v
#define SampleOpticalFlowMotionVectorField LoadInpaintedGameFieldMv
struct VectorFieldEntry { vec2 fMotionVector; bool bPosOutside, bNegOutside; };
vec2 flow;
void LoadInpaintedGameFieldMv(vec2 uv, out VectorFieldEntry mv) {
    vec2 d = flow/MotionSize();
    mv.fMotionVector = d;
    mv.bPosOutside = any(greaterThan(abs(uv+d*(2*phase)-.5),vec2(.5)));
    mv.bNegOutside = any(greaterThan(abs(uv-d*(2-2*phase)-.5),vec2(.5)));
}
bool IsInRect(ivec2 p, ivec2 origin, ivec2 extent) {
    return all(greaterThanEqual(p,origin)) && all(lessThan(p,origin+extent));
}
float NormalizedDot3(vec3 a, vec3 b) {
    float len = max(length(a),length(b));
    return len>0 ? dot(a/len,b/len) : 1.;
}
#ifdef SOOKI_VULKAN
// On each axis add twice the four-point Lagrange correction to
// the linear sample. Fade it out across high contrast. Bound each
// correction by its central pair, then limit their sum so that
// diagonal travel cannot push a stroke beyond the local range.
// At integer offsets the correction is zero.
float detailCorrection(vec2 src, vec2 shift, float luma) {
    vec2 f = fract(shift);
    vec2 outer = (1.+f)/MotionSize();
    vec2 nextTap = (2.-f)/MotionSize();
    vec2 left = luma-vec2(textureLod(planes[0],src-vec2(outer.x,0.),0.).r,
                          textureLod(planes[0],src-vec2(0.,outer.y),0.).r);
    vec2 right = luma-vec2(textureLod(planes[0],src+vec2(nextTap.x,0.),0.).r,
                           textureLod(planes[0],src+vec2(0.,nextTap.y),0.).r);
    vec2 detail = f*(1.-f)*((2.-f)*left+(1.+f)*right)/3.;
    vec4 taps = textureGather(planes[0],src+(.5-f)/MotionSize());
    // Opposite columns interpolated at f.y, and rows at f.x.
    vec2 start = mix(taps.ww,taps.xz,f.yx);
    vec2 end = mix(taps.zx,taps.yy,f.yx);
    vec2 lo = min(start,end)-luma;
    vec2 hi = max(start,end)-luma;
    detail *= 1.-smoothstep(.18,.36,hi-lo);
    vec2 bounded = clamp(detail,lo,hi);
    return clamp(bounded.x+bounded.y,min(lo.x,lo.y),max(hi.x,hi.y));
}

vec3 currentSample(vec2 at) {
    vec3 source = vec3(textureLod(planes[0],at,0).r,
                       textureLod(planes[1],at,0).r,
                       textureLod(planes[2],at,0).r);
    if (textureSize(planes[1],0)==MotionSize() && DisplaySize()==MotionSize()) {
        // At native resolution the fractional offset is the same
        // for every output sample with this displacement.
        vec2 shift = (2.*phase-2.)*flow;
        source.x = clamp(source.x+detailCorrection(at,shift,source.x),0.,1.);
    }
    return toRgb(source);
}
#endif
#include "ffx_frameinterpolation.h"

#ifdef SOOKI_VULKAN
// A repeating color edge can match both positions. Prefer the decoded
// pixel on a tie, but let a moving color pattern win even at flat luma.
bool stationaryChroma(vec2 uv, vec2 d, bool stillLuma) {
    vec4 u = textureGather(planes[1],uv);
    vec4 v = textureGather(planes[2],uv);
    vec3 contrast = max(abs(u.xyz-u.w),abs(v.xyz-v.w));
    if (!stillLuma && !any(greaterThan(contrast,vec3(.032)))) return false;

    vec4 fixedError = max(abs(u-textureGather(history[1],uv)),
                          abs(v-textureGather(history[2],uv)));
    vec4 movedError = max(abs(u-textureGather(history[1],uv+d)),
                          abs(v-textureGather(history[2],uv+d)));
    // If a fine color band changes markedly between decodes, a
    // displaced patch must actually match before we move the pattern.
    float fixedUV = dot(fixedError,vec4(.25));
    float movedUV = dot(movedError,vec4(.25));
    return (movedUV>.012 && fixedUV>.09) || fixedUV<=1.75*movedUV+.02;
}
#endif

bool reconstruct(ivec2 p, vec2 coords) {
    vec4 v = texelFetch(field,p/tileSize(),0);
#ifdef SOOKI_VULKAN
    if (v.w<=0. || v.xy==vec2(0)) return false;
    flow = .5*v.xy;
    // A retimed prediction can reach past the second source interval.
    // Both the current sample and its history match must stay on screen.
    float reach = phase>1.5 ? 4. : phase>1. ? 3. : 2.;
    ivec2 border = ivec2(ceil(reach*abs(flow)));
    // Beyond a whole step, both extra samples travel in the *same*
    // direction. Reject newly exposed pixels at the leading edge only.
    // A symmetric border would freeze a second band on the trailing edge.
    if (phase>2.) {
        vec2 farTap = coords+phase*v.xy/MotionSize();
        if (any(greaterThan(abs(farTap-.5),.5-1./MotionSize()))) return false;
    }
#else
    if (v.z>.065 || v.z+.008>=v.w*.8 || v.xy==vec2(0)) return false;
    flow = v.xy;
    ivec2 d = ivec2(flow);
    ivec2 border = (phase>1.5 ? 4 : phase>1 ? 3 : 2)*abs(d);
#endif
    if (any(lessThan(p,border)) || any(greaterThanEqual(p+border,MotionSize()))) return false;
#ifdef SOOKI_VULKAN
    float here = texelFetch(planes[0],p,0).r;
    vec2 uv = (vec2(p)+.5)/MotionSize();
    vec2 d = v.xy/MotionSize();
    float back = textureLod(history[0],uv+d,0.).r;
    if (abs(here-back)>.085) return false;
    bool fixedRun = false;
    // A scaled output pixel can straddle a one-texel fixed stroke even
    // when its nearest source texel follows the pan. Check the complete
    // bilinear footprint for interpolation and forward projection alike.
    if (DisplaySize()!=MotionSize()) {
        vec4 taps = textureGather(planes[0],coords);
        vec4 fixedDelta = abs(taps-textureGather(history[0],coords));
        vec4 movedDelta = abs(taps-textureGather(history[0],coords+d));
        if (any(greaterThan(movedDelta,min(fixedDelta+.044,vec4(.085))))) return false;
        // Two adjacent, nearly identical taps that persist in place are
        // stronger evidence for a line than one coincident pan sample.
        vec4 stable = max(fixedDelta,abs(taps-here));
        fixedRun = any(lessThan(max(stable,stable.yzwx),vec4(.032)));
        // The opposite side of the same texel can contain the rest of a
        // thin stroke. Keep it if that side fits the fixed hypothesis better.
        vec2 otherSide = 2.*uv-coords;
        vec4 neighbors = textureGather(planes[0],otherSide);
        vec4 fixedEdge = abs(neighbors-textureGather(history[0],otherSide));
        vec4 movedEdge = abs(neighbors-textureGather(history[0],otherSide+d));
        if (any(lessThan(fixedEdge+.044,movedEdge))) return false;
    }
    vec2 src = uv+(phase-1.)*d;
    float y = textureLod(planes[0],src,0.).r;
    float sampleError = abs(y-textureLod(history[0],src+d,0.).r);
    float same = abs(here-texelFetch(history[0],p,0).r);
    const float noise = .044;
    if (same<noise) {
        if (phase>1. && fixedRun && abs(y-here)>.125 && same<=abs(here-back)+.016)
            return false;
        if (same<.003 && (abs(here-back)>.024 || abs(here-textureLod(planes[0],uv-d,0.).r)>.024))
            return false;

        // Compare the endpoints and their neighborhood against the
        // motion hypothesis. Small changes alone also occur on dim pans.
        // Gather inside the footprint to keep rounding off tap boundaries.
        vec2 patchUV = (vec2(p)+.75)/MotionSize();
        float other = abs(y-textureLod(history[0],src,0.).r);
        float motion = abs(here-back)+sampleError;
        vec4 probe = textureGather(planes[0],patchUV);
        vec4 fixedDelta = abs(probe-textureGather(history[0],patchUV));
        vec4 movedDelta = abs(probe-textureGather(history[0],patchUV+d));
        // At native size one texel can be an entire stroke. Check the
        // opposite edges of a thin ridge that persisted in both originals.
        // A single similar neighbor is also common on a moving gradient.
        if (phase>1. && DisplaySize()==MotionSize()) {
            vec2 a = here-probe.xz;
            vec2 b = here-textureGather(planes[0],uv-.25/MotionSize()).xz;
            if (any(greaterThan(a*b.yx,vec2(.016)))) return false;
        }
        float temporal = dot(fixedDelta,vec4(.25));
        float projected = dot(movedDelta,vec4(.25));
        // A nearly stationary patch and a short pan look alike.
        // Within four source pixels, require a closer match to
        // the original before holding this point fixed.
        float fixedLimit = clamp(noise*dot(v.xy,v.xy)/16.,.003,noise);
        bool still = other<noise && temporal<fixedLimit &&
                     same+other+2.*temporal<=3.*(motion+2.*projected)+.002;
        // A pan can project past the edge of a fixed color panel.
        if (stationaryChroma(patchUV,d,still))
            return false;
    }
    // Even a clean tile can contain a thin, fixed stroke. Inspect
    // the taps used for the warp. Allow decode noise only on a strong
    // edge with a poor match. A moving stroke can also have fixed taps.
    if (v.z>.018 || sampleError>.018) {
        vec2 samplePos = coords+(phase-1.)*d;
        float agreement = (sampleError>noise && abs(y-here)>.20) ? noise : .00012;
        if (any(lessThan(abs(textureGather(planes[0],samplePos) -
                             textureGather(history[0],samplePos)),vec4(agreement)))) return false;
    }
#else
    if (any(greaterThan(abs(LoadPreviousBackbuffer(p+d)-LoadCurrentBackbuffer(p-d)),vec3(.14)))) return false;
#endif
    if (phase>1) {
        vec2 pos = coords+(2*phase-2)*flow/MotionSize();
#ifdef SOOKI_VULKAN
        color = vec4(currentSample(pos),1);
        return videoMatch(color.rgb,sampleRgb(history,coords+2*phase*flow/MotionSize()));
#else
        color = vec4(textureLod(following,pos,0).rgb,1);
        return true;
#endif
    }
    computeFrameinterpolation(ivec2(gl_FragCoord.xy));
    if (color.a>0) return false;
    color.a=1;
    return true;
}
#ifndef SOOKI_VULKAN
void main() {
    if (!reconstruct(ivec2(gl_FragCoord.xy), gl_FragCoord.xy/DisplaySize())) discard;
}
#endif
#endif
