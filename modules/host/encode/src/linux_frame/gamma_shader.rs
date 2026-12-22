//! RGB16 CRTC calibration shared by GLES encoding paths.

pub(super) const SOURCE: &str = r"
uniform highp usampler2D gamma_rgb;
uniform int gamma_size;

uvec3 gamma_entry(int index) {
    return texelFetch(gamma_rgb, ivec2(index % 256, index / 256), 0).rgb;
}

vec3 apply_output_gamma(vec3 rgb) {
    if (gamma_size < 2) {
        return rgb;
    }

    int last = gamma_size - 1;
    vec3 position = clamp(rgb, 0.0, 1.0) * float(last);
    ivec3 lower = ivec3(position);
    ivec3 upper = min(lower + ivec3(1), ivec3(last));
    vec3 low = vec3(gamma_entry(lower.r).r,
                    gamma_entry(lower.g).g,
                    gamma_entry(lower.b).b);
    vec3 high = vec3(gamma_entry(upper.r).r,
                     gamma_entry(upper.g).g,
                     gamma_entry(upper.b).b);
    return mix(low, high, fract(position)) / 65535.0;
}
";
