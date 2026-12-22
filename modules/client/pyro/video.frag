#version 450
#extension GL_GOOGLE_include_directive : require
#ifdef MEASURE
#extension GL_KHR_shader_subgroup_ballot : require
#endif
#if !defined(MOTION) || defined(RESOLVE)
layout(location=0) in vec2 uv;
layout(location=0) out vec4 color;
#endif
layout(binding=0) uniform sampler2D planes[3];
#ifdef MEASURE
layout(std430,binding=1) buffer Hud {
    uint luma[1024];
    uint pixels[1180*372+100];
    uint changed[256];
};
#else
layout(std430,binding=1) readonly buffer Hud { uint luma[1024]; uint pixels[]; };
#endif
layout(constant_id=0) const uint desaturate = 0;
layout(constant_id=1) const uint useLut = 0;
layout(push_constant) uniform Settings {
    int ten;
    int pq;
    int hdrOutput;
    float hudScale;
    ivec2 hudSize;
    int graphCount;
    float phase;
    ivec2 outputSize;
    float intervalRatio;
    int fieldUse;
    vec2 fieldSpan;
};

#ifndef MOTION
vec3 sdrToPq(vec3 rgb) {
    // Linear BT.709 to BT.2020, 203 nit diffuse white, then ST 2084.
    vec3 linear = pow(clamp(rgb, 0, 1), vec3(2.2));
    vec3 wide = mat3(0.627404,0.069097,0.016392,
                     0.329283,0.919540,0.088013,
                     0.043313,0.011362,0.895595) * linear;
    vec3 p = pow(wide * 0.0203, vec3(2610.0/16384.0));
    return pow((3424.0/4096.0 + (2413.0/128.0)*p) /
               (1.0 + (2392.0/128.0)*p), vec3(2523.0/32.0));
}

vec3 toRgb(vec3 v) {
    if (useLut != 0) {
        float codes = ten != 0 ? 1023.0 : 255.0;
        v.x = float(luma[uint(round(v.x*codes))])/codes;
    }
    // PyroWave's R16 planes contain normalized samples, not 10-bit integers.
    vec3 c = (v * (ten != 0 ? 1023.0/4.0 : 255.0) - vec3(16,128,128)) / vec3(219,224,224);
    if ((pq & 2) != 0) c = v - vec3(0.0, vec2(ten != 0 ? 512.0/1023.0 : 128.0/255.0));
    c.yz *= 1.0 - float(desaturate)*.01;
    return c.x + ((pq & 1) != 0
        ? vec3(1.4746*c.z, -0.164553*c.y-0.571353*c.z, 1.8814*c.y)
        : vec3(1.5748*c.z, -0.187324*c.y-0.468124*c.z, 1.8556*c.y));
}

vec3 sampleRgb(sampler2D source[3], vec2 coords) {
    return toRgb(vec3(textureLod(source[0],coords,0).r, textureLod(source[1],coords,0).r,
                      textureLod(source[2],coords,0).r));
}

vec3 original() {
    // Preserve single-pixel chroma at 1:1. Interpolated texture coordinates
    // can land just off the texel center on a 4K target.
    if (textureSize(planes[1],0) == outputSize && textureSize(planes[0],0) == outputSize) {
        ivec2 p = ivec2(gl_FragCoord.xy);
        return toRgb(vec3(texelFetch(planes[0],p,0).r,texelFetch(planes[1],p,0).r,
                          texelFetch(planes[2],p,0).r));
    }
    return sampleRgb(planes,uv);
}
#endif

#if defined(MOTION) || defined(REPAIR)
#define SOOKI_VULKAN
#include "../core-repair/video.glsl"
#endif

#ifdef MOTION
#include "motion.glsl"
#else
#ifdef REPAIR
// A whole step has only one source and one check position. Use the
// resolved tile directly. Compare the moving sample against the previous
// original and keep fixed overlays at their current output coordinates.
bool projectWholeFrame(ivec2 p) {
    ivec2 size = MotionSize();
    vec4 motion = texelFetch(field,p/tileSize(),0);
    if (motion.w<=0. || motion.xy==vec2(0.) || motion.z>.05) return false;
    ivec2 edge = ivec2(ceil(phase*abs(motion.xy)));
    if (any(lessThan(p,edge)) || any(greaterThanEqual(p+edge,size))) return false;
    vec2 d = motion.xy/size;
    float here = textureLod(planes[0],uv,0.).r;
    float fixedError = abs(here-textureLod(history[0],uv,0.).r);
    float movedError = abs(here-textureLod(history[0],uv+d,0.).r);
    if (movedError>.085 || (fixedError<.044 && fixedError+.002<movedError))
        return false;
    // Always sample the two real pictures. Feeding a projected frame back
    // into this path would smear edges and move stationary overlays.
    vec2 src = uv+(phase-1.)*d;
    float y = textureLod(planes[0],src,0.).r;
    // A stationary stroke can fluctuate as the background moves under
    // the upscaler. Reject a large overwrite with weak motion evidence.
    float change = abs(y-here);
    if (change>.20 && fixedError<.5*change && movedError>.015) return false;
    vec3 moved = toRgb(vec3(y,textureLod(planes[1],src,0.).r,
                              textureLod(planes[2],src,0.).r));
    if (!videoMatch(moved,sampleRgb(history,uv+phase*d))) return false;
    color = vec4(moved,1.);
    return true;
}
#endif
void main() {
#ifdef REPAIR
    ivec2 p = ivec2(uv*MotionSize());
    // A variable-rate projection can also land *beyond* the next whole
    // step. Keep the fractional shader's stationary chroma and stroke
    // checks on both sides of 2.0.
    bool replaced = phase == 2.
        ? projectWholeFrame(p) : reconstruct(p,uv);
    vec3 rgb = replaced ? color.rgb : original();
#else
    vec3 rgb = original();
#endif
    if (hdrOutput != 0 && (pq & 1) == 0) rgb = sdrToPq(rgb);
#ifdef MEASURE
    // Count video differences at output precision, before either overlay.
    // Stall predictions reuse this slot and must not change its counters.
    if (intervalRatio >= 0.) {
        bool different = false;
        if (replaced) {
            vec3 base = original();
            if (hdrOutput != 0 && (pq & 1) == 0) base = sdrToPq(base);
            float codes = hdrOutput != 0 ? 1023. : 255.;
            different = any(notEqual(roundEven(clamp(base,0.,1.)*codes),
                                     roundEven(clamp(rgb,0.,1.)*codes)));
        }
        uint n = subgroupBallotBitCount(subgroupBallot(different && !gl_HelperInvocation));
        if (n != 0u && subgroupElect()) {
            uvec2 p = uvec2(gl_FragCoord.xy);
            atomicAdd(changed[((p.x>>3)+31u*(p.y>>2))&255u],n);
        }
    }
#endif
    ivec2 pos = ivec2(gl_FragCoord.xy) - 8;
    ivec2 h = ivec2(floor(vec2(pos) / hudScale));
    if (all(greaterThanEqual(h,ivec2(0))) && all(lessThan(h,hudSize))) {
        // Most of the text raster is transparent. Skip PQ conversion and
        // blending there, but keep the video, graph and final quantization.
        uint argb = pixels[h.y*hudSize.x+h.x];
        if ((argb >> 24) != 0u) {
            vec4 overlay = unpackUnorm4x8(argb).bgra;
            rgb = mix(rgb, hdrOutput != 0 ? sdrToPq(overlay.rgb) : overlay.rgb, overlay.a);
        }
    }
    pos.y -= int(float(hudSize.y)*hudScale);
    if (graphCount >= 0 && pos.x >= 0 && pos.x < 204 && pos.y >= 0 && pos.y < 70) {
        int i = (pos.x - 2) / 2;
        bool bar = pos.x >= 2 && i < graphCount && pos.y < 67 &&
                   pos.y >= 67 - int(pixels[hudSize.x*hudSize.y+i]);
        rgb = (bar ? vec3(89,177,250) : vec3(15,17,24)) / 255.0;
        if (hdrOutput != 0) rgb = sdrToPq(rgb);
    }
    // Quantize once at full shader precision before RADV's color export.
    if (hdrOutput != 0) rgb = roundEven(clamp(rgb,0.,1.)*1023.)*(1./1023.);
    color = vec4(rgb,1);
}
#endif
