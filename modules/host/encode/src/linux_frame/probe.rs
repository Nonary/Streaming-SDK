//! An offscreen producer for admission probes. Its real DMA-BUF and
//! acquire fence use the selected render device without a presenting output.

use super::*;
use crate::dmabuf_probe::{ProbeImage, Surface, check_extent, inconclusive};
use std::os::fd::{FromRawFd, OwnedFd};
use vibeshine_sdk::encoder::ColorInfo;

functions!(ExportGl {
    storage: "glTexStorage2D"(u32, i32, u32, i32, i32) -> (),
    clear: "glClearBufferfv"(u32, i32, *const f32) -> (),
    finish: "glFinish"() -> (),
});

functions!(ExportEgl {
    query: "eglExportDMABUFImageQueryMESA"(Handle, Handle, *mut i32, *mut i32, *mut u64) -> u32,
    export: "eglExportDMABUFImageMESA"(Handle, Handle, *mut i32, *mut i32, *mut i32) -> u32,
});

impl FrameReader {
    pub(crate) fn probe_image(
        &self,
        width: u32,
        height: u32,
        color: ColorInfo,
        depth: BitDepth,
    ) -> EncoderResult<ProbeImage> {
        check_extent(width, height)?;
        // EGL export can create the sample inside a signed worker using the
        // same EGL device and library grants already needed for import.
        let egl = self
            .export_probe_surface(width, height, depth)
            .and_then(|surface| ProbeImage::from_surface(width, height, color, surface));
        egl.or_else(|egl_error| {
            ProbeImage::new(&self.render_node, width, height, color, depth).map_err(|_| {
                egl_error.with_requirement("An offscreen DMA-BUF with a real acquire fence is required to qualify this input")
            })
        })
    }

    fn export_probe_surface(
        &self,
        width: u32,
        height: u32,
        depth: BitDepth,
    ) -> EncoderResult<Surface> {
        // SAFETY: The reader still owns an initialized EGL display and the
        // driver keeps its extension string live for this call.
        let supports_export = unsafe {
            let extensions = (self.egl.query_string)(self.display, EGL_EXTENSIONS);
            !extensions.is_null()
                && CStr::from_ptr(extensions)
                    .to_bytes()
                    .split(|byte| *byte == b' ')
                    .any(|extension| extension == b"EGL_MESA_image_dma_buf_export")
        };
        if !supports_export || !self.make_current() {
            return Err(inconclusive(
                "EGL cannot export a qualification image on the selected DRM device.",
            ));
        }
        let result = self.export_probe_current(width, height, depth);
        self.release_current();
        result
    }

    fn export_probe_current(
        &self,
        width: u32,
        height: u32,
        depth: BitDepth,
    ) -> EncoderResult<Surface> {
        let gl = self
            .gl
            .as_ref()
            .expect("the EGL reader loaded core GL operations");
        // SAFETY: This reader owns the current private desktop GL context.
        let draw = unsafe { ExportGl::load(self.get_proc) }.map_err(|_| {
            inconclusive("GL could not load offscreen qualification drawing operations.")
        })?;
        let functions = unsafe { ExportEgl::load(self.get_proc) }.map_err(|_| {
            inconclusive("EGL could not load qualification image export operations.")
        })?;
        let format = if depth == BitDepth::Ten {
            GL_RGB10_A2
        } else {
            GL_RGBA8
        };
        let mut texture = RenderedTexture {
            name: 0,
            framebuffer: 0,
            dimensions: [width as i32, height as i32],
            format,
            delete_texture: gl.delete_textures,
            delete_framebuffer: gl.delete_framebuffers,
        };
        // SAFETY: Only newly allocated fixture texture storage is modified.
        // The worker verifies the clear finished before exporting any handle.
        let image = unsafe {
            (gl.gen_textures)(1, &mut texture.name);
            (gl.bind_texture)(GL_TEXTURE_2D, texture.name);
            (draw.storage)(GL_TEXTURE_2D, 1, format as u32, width as i32, height as i32);
            (gl.gen_framebuffers)(1, &mut texture.framebuffer);
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, texture.framebuffer);
            (gl.attach)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                texture.name,
                0,
            );
            if (gl.framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                return Err(inconclusive(
                    "GL could not allocate a qualification texture.",
                ));
            }
            (draw.clear)(0x1800, 0, [0.25_f32, 0.25, 0.25, 1.0].as_ptr()); // GL_COLOR
            (draw.finish)();
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            if (gl.error)() != 0 {
                return Err(inconclusive(
                    "GL could not finish the qualification texture.",
                ));
            }
            (self.egl.create_image)(
                self.display,
                self.context,
                EGL_GL_TEXTURE_2D_KHR,
                texture.name as usize as Handle,
                [EGL_IMAGE_PRESERVED_KHR, 1, EGL_NONE].as_ptr(),
            )
        };
        if image.is_null() {
            return Err(inconclusive(
                "EGL did not create a qualification image from the texture.",
            ));
        }
        let image = ExportImage {
            reader: self,
            handle: image,
        };
        image.export(&functions, width, depth)
    }
}

struct ExportImage<'a> {
    reader: &'a FrameReader,
    handle: Handle,
}

impl ExportImage<'_> {
    fn export(&self, functions: &ExportEgl, width: u32, depth: BitDepth) -> EncoderResult<Surface> {
        let mut format = 0;
        let mut planes = 0;
        let mut modifiers = [0; 4];
        // SAFETY: EGL allows up to four returned image plane modifiers.
        let queried = unsafe {
            (functions.query)(
                self.reader.display,
                self.handle,
                &mut format,
                &mut planes,
                modifiers.as_mut_ptr(),
            )
        };
        let fourcc = format as u32;
        let supported = match depth {
            BitDepth::Eight => {
                matches!(&fourcc.to_le_bytes(), b"XR24" | b"AR24" | b"XB24" | b"AB24")
            }
            BitDepth::Ten => matches!(&fourcc.to_le_bytes(), b"XR30" | b"AR30" | b"XB30" | b"AB30"),
        };
        if queried == 0 || planes != 1 || !supported {
            return Err(inconclusive(
                "EGL did not export the required packed RGB qualification layout.",
            ));
        }
        let (mut raw, mut pitch, mut offset) = (-1, 0, -1);
        // SAFETY: The queried image has exactly one plane; each output holds one value.
        let exported = unsafe {
            (functions.export)(
                self.reader.display,
                self.handle,
                &mut raw,
                &mut pitch,
                &mut offset,
            )
        };
        let dma_buf = (raw >= 0).then(|| {
            // SAFETY: EGL returned a new descriptor to the caller.
            unsafe { OwnedFd::from_raw_fd(raw) }
        });
        match dma_buf {
            Some(dma_buf) if exported != 0 && pitch >= (width * 4) as i32 && offset >= 0 => {
                Ok(Surface {
                    dma_buf,
                    fourcc,
                    pitch: pitch as u32,
                    offset: offset as u32,
                    modifier: modifiers[0],
                })
            }
            _ => Err(inconclusive(
                "EGL did not return a complete qualification DMA-BUF plane.",
            )),
        }
    }
}

impl Drop for ExportImage<'_> {
    fn drop(&mut self) {
        // SAFETY: The private image is owned here; exported FDs hold their
        // own allocation reference and remain live after image destruction.
        if unsafe { (self.reader.egl.destroy_image)(self.reader.display, self.handle) } == 0 {
            self.reader
                .warn_cleanup("EGL could not release the exported qualification image");
        }
    }
}
