#version 450
#extension GL_GOOGLE_include_directive : require

layout(location=0) in vec2 uv;
layout(location=0) out vec4 color;
layout(binding=0) uniform sampler2D image;
layout(std430,binding=1) readonly buffer Hud { uint luma[1024]; uint pixels[]; };
layout(push_constant) uniform CompositeParams {
    vec4 source;
    ivec2 hudSize;
    int graphCount;
    float hudScale;
    int hdrOutput;
    int pass;
};
#include "hud.glsl"

void main() {
    if (pass == 0) {
        // The source picture has already been converted to display RGB.
        color = vec4(textureLod(image, source.xy + uv * source.zw, 0.).rgb, 1.);
    } else if (pass == 1) {
        // Layer surfaces use premultiplied sRGB. Convert straight RGB, then
        // premultiply again before blending onto a BT.2020 PQ target.
        color = texelFetch(image, ivec2(gl_FragCoord.xy), 0);
        if (hdrOutput != 0 && color.a > 0.) {
            vec3 s = clamp(color.rgb / color.a, 0., 1.);
            vec3 linear = mix(pow((s + .055) / 1.055, vec3(2.4)), s / 12.92,
                              lessThanEqual(s, vec3(.04045)));
            color.rgb = linearToPq(linear) * color.a;
        }
    } else {
        color = hudPixel();
        color.rgb *= color.a;
    }
}
