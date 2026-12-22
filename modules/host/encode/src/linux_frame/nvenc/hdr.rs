// SPDX-License-Identifier: GPL-3.0-or-later
//! Source-resolution TrueHDR preprocessing from Canary revision
//! b8e976613424391de207a79cc8dc6685f312682f, `src/platform/linux/truehdr_gl.cpp`.

use super::*;

const VERTEX: &CStr = c"#version 300 es
precision highp float;
out vec2 uv;
void main() {
    vec2 p = vec2(float(gl_VertexID >> 1), float(gl_VertexID & 1));
    gl_Position = vec4(p * 4.0 - 1.0, 0.0, 1.0);
    uv = p * 2.0;
}";

const FRAGMENT: &CStr = c"#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
uniform highp samplerExternalOES source_image;
uniform sampler2D sdr_lut;
uniform bool fallback;
uniform float white_nits;
in vec2 uv;
out vec4 pixel;

float lookup(float x, int channel) {
    int n = textureSize(sdr_lut, 0).x;
    float p = clamp(x, 0.0, 1.0) * float(n - 1);
    int a = int(floor(p));
    return mix(texelFetch(sdr_lut, ivec2(a, 0), 0)[channel],
        texelFetch(sdr_lut, ivec2(min(a + 1, n - 1), 0), 0)[channel], fract(p));
}

void main() {
    vec3 c = texture(source_image, uv).rgb;
    c = vec3(lookup(c.r, 0), lookup(c.g, 1), lookup(c.b, 2));
    if (fallback) {
        c = mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)),
            greaterThan(c, vec3(0.04045)));
        c = mat3(0.627404, 0.069097, 0.016391,
                 0.329283, 0.919540, 0.088013,
                 0.043313, 0.011362, 0.895595) * c;
        vec3 p = pow(max(c, vec3(0.0)) * white_nits / 10000.0,
            vec3(2610.0 / 16384.0));
        c = pow((3424.0 / 4096.0 + (2413.0 / 128.0) * p) /
            (1.0 + (2392.0 / 128.0) * p), vec3(2523.0 / 32.0));
    }
    pixel = vec4(c, 1.0);
}";

pub(super) struct Preprocess {
    program: Program,
    fallback: i32,
    white_nits: i32,
    rgba: Option<RenderedTexture>,
    pq: Option<RenderedTexture>,
}

impl Preprocess {
    pub(super) fn open(ext: &ExternalGl) -> EncoderResult<Self> {
        let program = Program::link(ext, VERTEX, FRAGMENT)?;
        // SAFETY: The caller made this renderer's private context current.
        unsafe {
            let [source, lut, fallback, white_nits] =
                [c"source_image", c"sdr_lut", c"fallback", c"white_nits"]
                    .map(|name| (ext.uniform_location)(program.name, name.as_ptr()));
            if [source, lut, fallback, white_nits].contains(&-1) {
                return Err(unsupported(
                    "OpenGL could not bind the NVENC HDR preprocessing uniforms",
                ));
            }
            (ext.use_program)(program.name);
            (ext.uniform_int)(source, 0);
            (ext.uniform_int)(lut, 1);
            Ok(Self {
                program,
                fallback,
                white_nits,
                rgba: None,
                pq: None,
            })
        }
    }

    /// Draw into a cached source-resolution texture. The caller keeps the
    /// source DMA-BUF and the target alive until it verifies draw completion.
    /// Unit 0 is active with the external source bound, unit 1 holds the LUT,
    /// and the private vertex array is bound.
    pub(super) fn render(
        &mut self,
        gl: &Gl,
        ext: &ExternalGl,
        plane: &PlaneGl,
        extent: [i32; 2],
        white_nits: Option<f32>,
    ) -> EncoderResult<u32> {
        let (slot, format) = if white_nits.is_some() {
            (&mut self.pq, GL_RGB10_A2)
        } else {
            (&mut self.rgba, GL_RGBA8)
        };
        // SAFETY: The caller owns the current context and its source texture.
        // Target creation binds its non-external texture without replacing the source.
        unsafe {
            if slot
                .as_ref()
                .is_none_or(|target| target.dimensions != extent)
            {
                let target = Renderer::target(gl, plane, extent, format as u32)?;
                (ext.tex_parameter)(GL_TEXTURE_2D, 0x2800, GL_LINEAR); // GL_TEXTURE_MAG_FILTER
                (ext.tex_parameter)(GL_TEXTURE_2D, 0x2801, GL_LINEAR); // GL_TEXTURE_MIN_FILTER
                (ext.tex_parameter)(GL_TEXTURE_2D, 0x2802, GL_CLAMP_TO_EDGE); // GL_TEXTURE_WRAP_S
                (ext.tex_parameter)(GL_TEXTURE_2D, 0x2803, GL_CLAMP_TO_EDGE); // GL_TEXTURE_WRAP_T
                *slot = Some(target);
            }
            let target = slot.as_ref().expect("HDR target allocated");
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, target.framebuffer);
            (ext.use_program)(self.program.name);
            (ext.uniform_int)(self.fallback, i32::from(white_nits.is_some()));
            (plane.uniform_float)(self.white_nits, white_nits.unwrap_or(0.0));
            (ext.disable)(0x0bd0); // GL_DITHER
            (ext.disable)(0x0be2); // GL_BLEND
            (ext.viewport)(0, 0, extent[0], extent[1]);
            if (gl.error)() != 0 {
                return Err(unsupported(
                    "OpenGL could not prepare the NVENC HDR preprocessing draw",
                ));
            }
            (ext.draw)(0x0004, 0, 3); // GL_TRIANGLES
            Ok(target.name)
        }
    }
}
