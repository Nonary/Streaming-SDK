//! Transfer packed CUDA PQ output to OpenGL through an owned pixel buffer.

use super::*;
use std::ptr::null;

const GL_PIXEL_UNPACK_BUFFER: u32 = 0x88ec;
const GL_PIXEL_UNPACK_BUFFER_BINDING: u32 = 0x88ef;
const GL_TEXTURE_BINDING_2D: u32 = 0x8069;
const GL_STREAM_DRAW: u32 = 0x88e0;

functions!(UploadGl {
    get_integer: "glGetIntegerv"(u32, *mut i32) -> (),
    gen_buffers: "glGenBuffers"(i32, *mut u32) -> (),
    bind_buffer: "glBindBuffer"(u32, u32) -> (),
    buffer_data: "glBufferData"(u32, isize, *const c_void, u32) -> (),
    delete_buffers: "glDeleteBuffers"(i32, *const u32) -> (),
    tex_sub_image: "glTexSubImage2D"(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void) -> (),
});

/// The encoder's private OpenGL context owns both handles. CUDA accesses the
/// buffer through a transient registration, with one tightly packed RGB10A2
/// word per pixel. Retire any CUDA mapping before queuing the GL upload.
pub(super) struct PqUpload {
    gl: UploadGl,
    buffer: u32,
    texture: Texture,
    extent: [i32; 2],
}

impl PqUpload {
    pub(super) fn open(
        get: GetProcAddress,
        gl: &Gl,
        ext: &ExternalGl,
        extent: [i32; 2],
    ) -> EncoderResult<Self> {
        let [width, height] = extent;
        let bytes = (width as isize)
            .checked_mul(height as isize)
            .and_then(|pixels| pixels.checked_mul(size_of::<u32>() as isize))
            .filter(|_| width > 0 && height > 0)
            .ok_or_else(|| invalid("OpenGL NVENC PQ upload dimensions are invalid"))?;

        // SAFETY: The reader owns this thread's current GL context. Null data
        // allocates storage in GL, with the unpack buffer explicitly unbound
        // when allocating texture storage.
        unsafe {
            let mut upload = Self {
                gl: UploadGl::load(get)?,
                buffer: 0,
                texture: Texture::new(gl),
                extent,
            };
            let [texture, buffer] = upload.bindings();
            (upload.gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, 0);
            (gl.bind_texture)(GL_TEXTURE_2D, upload.texture.name);
            (ext.tex_image)(
                GL_TEXTURE_2D,
                0,
                GL_RGB10_A2,
                width,
                height,
                0,
                GL_RGBA,
                GL_UNSIGNED_INT_2_10_10_10_REV,
                null(),
            );
            for parameter in [0x2800, 0x2801] {
                (ext.tex_parameter)(GL_TEXTURE_2D, parameter, GL_LINEAR);
            }
            for parameter in [0x2802, 0x2803] {
                (ext.tex_parameter)(GL_TEXTURE_2D, parameter, GL_CLAMP_TO_EDGE);
            }
            (upload.gl.gen_buffers)(1, &mut upload.buffer);
            (upload.gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, upload.buffer);
            (upload.gl.buffer_data)(GL_PIXEL_UNPACK_BUFFER, bytes, null(), GL_STREAM_DRAW);
            (upload.gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, buffer);
            (gl.bind_texture)(GL_TEXTURE_2D, texture);

            if (gl.error)() != 0 || upload.buffer == 0 || upload.texture.name == 0 {
                return Err(unsupported(
                    "OpenGL could not allocate the NVENC packed PQ texture upload",
                ));
            }
            Ok(upload)
        }
    }

    pub(super) fn extent(&self) -> [i32; 2] {
        self.extent
    }

    pub(super) fn buffer(&self) -> u32 {
        self.buffer
    }

    pub(super) fn texture(&self) -> u32 {
        self.texture.name
    }

    /// Queue the upload after CUDA has unmapped the buffer. The caller must
    /// check GL errors and settle the read before reuse or retirement, including
    /// on a later draw failure. This renderer leaves all unpack rows tight.
    pub(super) fn upload(&self, gl: &Gl) {
        // SAFETY: The owner has transferred the live buffer back to the
        // current GL context. The null pointer is a byte offset within it.
        unsafe {
            let [texture, buffer] = self.bindings();
            (self.gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, self.buffer);
            (gl.bind_texture)(GL_TEXTURE_2D, self.texture.name);
            (self.gl.tex_sub_image)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                self.extent[0],
                self.extent[1],
                GL_RGBA,
                GL_UNSIGNED_INT_2_10_10_10_REV,
                null(),
            );
            (self.gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, buffer);
            (gl.bind_texture)(GL_TEXTURE_2D, texture);
        }
    }

    unsafe fn bindings(&self) -> [u32; 2] {
        let mut texture = 0;
        let mut buffer = 0;
        // SAFETY: The caller has made the owning GL context current. These
        // binding queries each write one integer to its own stack slot.
        unsafe {
            (self.gl.get_integer)(GL_TEXTURE_BINDING_2D, &mut texture);
            (self.gl.get_integer)(GL_PIXEL_UNPACK_BUFFER_BINDING, &mut buffer);
        }
        [texture as u32, buffer as u32]
    }
}

impl Drop for PqUpload {
    fn drop(&mut self) {
        // SAFETY: The caller settled both APIs and made this context current.
        unsafe { (self.gl.delete_buffers)(1, &self.buffer) };
    }
}
