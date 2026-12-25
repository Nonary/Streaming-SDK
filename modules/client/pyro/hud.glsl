vec3 linearToPq(vec3 linear) {
    // Linear BT.709 to BT.2020, 203 nit diffuse white, then ST 2084.
    vec3 wide = mat3(0.627404,0.069097,0.016392,
                     0.329283,0.919540,0.088013,
                     0.043313,0.011362,0.895595) * linear;
    vec3 p = pow(wide * 0.0203, vec3(2610.0/16384.0));
    return pow((3424.0/4096.0 + (2413.0/128.0)*p) /
               (1.0 + (2392.0/128.0)*p), vec3(2523.0/32.0));
}

vec3 sdrToPq(vec3 rgb) {
    return linearToPq(pow(clamp(rgb, 0, 1), vec3(2.2)));
}

// Straight-alpha overlay in the output colour space. A separate composite
// pass and the normal one-pass presenter must draw exactly the same HUD.
vec4 hudPixel() {
    vec4 overlay = vec4(0.);
    ivec2 pos = ivec2(gl_FragCoord.xy) - 8;
    ivec2 h = ivec2(floor(vec2(pos) / hudScale));
    if (all(greaterThanEqual(h,ivec2(0))) && all(lessThan(h,hudSize))) {
        // Most of the text raster is transparent. Skip PQ conversion and
        // blending there, but keep the video, graph and final quantization.
        uint argb = pixels[h.y*hudSize.x+h.x];
        if ((argb >> 24) != 0u) {
            overlay = unpackUnorm4x8(argb).bgra;
            if (hdrOutput != 0) overlay.rgb = sdrToPq(overlay.rgb);
        }
    }
    pos.y -= int(float(hudSize.y)*hudScale);
    if (graphCount >= 0 && pos.x >= 0 && pos.x < 204 && pos.y >= 0 && pos.y < 70) {
        int i = (pos.x - 2) / 2;
        bool bar = pos.x >= 2 && i < graphCount && pos.y < 67 &&
                   pos.y >= 67 - int(pixels[hudSize.x*hudSize.y+i]);
        vec3 rgb = (bar ? vec3(89,177,250) : vec3(15,17,24)) / 255.0;
        overlay = vec4(hdrOutput != 0 ? sdrToPq(rgb) : rgb, 1.);
    }
    return overlay;
}
