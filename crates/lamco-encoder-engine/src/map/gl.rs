//! The nominal path's GPU readback, for a tiled buffer GBM won't map for the
//! CPU (NVIDIA's block-linear layouts). The buffer becomes an EGLImage on an
//! EGL display over a GBM device of its render node, a GL texture on that
//! image is attached to a framebuffer, and `glReadPixels` reads it back in
//! rows: The driver untiles, so the picture is right in any layout it
//! imports. One display and context per render node, kept for the process;
//! the context is made current on the calling thread for each read and
//! released after it.

use std::{
    collections::HashMap,
    ffi::{CString, c_char, c_void},
    fs::File,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use libloading::Library;

use super::MappedPixels;
use crate::frame::DmabufDesc;

type Ptr = *mut c_void;

const EGL_NONE: i32 = 0x3038;
const EGL_TRUE: u32 = 1;
const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;

struct Calls {
    make_current: unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr) -> u32,
    create_image: unsafe extern "C" fn(Ptr, Ptr, u32, Ptr, *const i32) -> Ptr,
    destroy_image: unsafe extern "C" fn(Ptr, Ptr) -> u32,
    image_target: unsafe extern "C" fn(u32, Ptr),
    gen_textures: unsafe extern "C" fn(i32, *mut u32),
    delete_textures: unsafe extern "C" fn(i32, *const u32),
    bind_texture: unsafe extern "C" fn(u32, u32),
    gen_framebuffers: unsafe extern "C" fn(i32, *mut u32),
    bind_framebuffer: unsafe extern "C" fn(u32, u32),
    framebuffer_texture: unsafe extern "C" fn(u32, u32, u32, u32, i32),
    check_framebuffer: unsafe extern "C" fn(u32) -> u32,
    pixel_store: unsafe extern "C" fn(u32, i32),
    read_pixels: unsafe extern "C" fn(i32, i32, i32, i32, u32, u32, *mut c_void),
    get_error: unsafe extern "C" fn() -> u32,
}

/// One render node's EGL display and GLES context.
struct Reader {
    calls: Calls,
    display: Ptr,
    context: Ptr,
    framebuffer: u32,
    // Kept alive for the display, which points into them.
    _gbm: gbm::Device<File>,
    _libraries: (Library, Library),
}

// SAFETY: the EGL handles are used only under the readers' mutex, and the
// context is made current on the calling thread for one read and released
// before the mutex is.
#[expect(
    unsafe_code,
    reason = "raw EGL handles guarded by a mutex move between threads"
)]
unsafe impl Send for Reader {}

fn readers() -> &'static Mutex<HashMap<PathBuf, Option<Reader>>> {
    static READERS: OnceLock<Mutex<HashMap<PathBuf, Option<Reader>>>> = OnceLock::new();
    READERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Read `desc` back through GL on `node`.
pub(super) fn read(desc: &DmabufDesc, node: &Path) -> Result<MappedPixels, String> {
    let mut readers = readers().lock().map_err(|e| e.to_string())?;
    let reader = readers
        .entry(node.to_path_buf())
        .or_insert_with(|| match Reader::open(node) {
            Ok(reader) => Some(reader),
            Err(e) => {
                tracing::debug!(node = %node.display(), "no GL readback here: {e}");
                None
            }
        });
    let Some(reader) = reader else {
        return Err(format!("{}: no GL readback", node.display()));
    };
    reader.read(desc)
}

#[expect(
    unsafe_code,
    reason = "EGL and GLES are C libraries loaded at run time; each call is checked"
)]
impl Reader {
    fn open(node: &Path) -> Result<Self, String> {
        use gbm::AsRaw;

        let file = File::options()
            .read(true)
            .write(true)
            .open(node)
            .map_err(|e| format!("open: {e}"))?;
        let gbm = gbm::Device::new(file).map_err(|e| format!("GBM device: {e}"))?;
        // SAFETY: loading the system's EGL and GLES libraries runs only their
        // initialisers.
        let egl = unsafe { Library::new("libEGL.so.1") }.map_err(|e| e.to_string())?;
        // SAFETY: as above.
        let gles = unsafe { Library::new("libGLESv2.so.2") }.map_err(|e| e.to_string())?;
        // SAFETY: each symbol is given its prototype from the EGL and GLES
        // headers; a missing one is an error, not a call.
        unsafe {
            let get_proc: libloading::Symbol<'_, unsafe extern "C" fn(*const c_char) -> Ptr> =
                egl.get(b"eglGetProcAddress").map_err(|e| e.to_string())?;
            let proc = |name: &str| -> Result<Ptr, String> {
                let c = CString::new(name).map_err(|e| e.to_string())?;
                let p = get_proc(c.as_ptr());
                if p.is_null() {
                    Err(format!("{name} is missing"))
                } else {
                    Ok(p)
                }
            };
            macro_rules! sym {
                ($lib:expr, $name:literal) => {
                    *$lib.get($name).map_err(|e| format!("{e}"))?
                };
            }
            let get_platform_display = std::mem::transmute::<
                Ptr,
                unsafe extern "C" fn(u32, Ptr, *const i32) -> Ptr,
            >(proc("eglGetPlatformDisplayEXT")?);
            let initialize: unsafe extern "C" fn(Ptr, *mut i32, *mut i32) -> u32 =
                sym!(egl, b"eglInitialize");
            let bind_api: unsafe extern "C" fn(u32) -> u32 = sym!(egl, b"eglBindAPI");
            let create_context: unsafe extern "C" fn(Ptr, Ptr, Ptr, *const i32) -> Ptr =
                sym!(egl, b"eglCreateContext");
            let calls = Calls {
                make_current: sym!(egl, b"eglMakeCurrent"),
                create_image: std::mem::transmute::<
                    Ptr,
                    unsafe extern "C" fn(Ptr, Ptr, u32, Ptr, *const i32) -> Ptr,
                >(proc("eglCreateImageKHR")?),
                destroy_image: std::mem::transmute::<Ptr, unsafe extern "C" fn(Ptr, Ptr) -> u32>(
                    proc("eglDestroyImageKHR")?,
                ),
                image_target: std::mem::transmute::<Ptr, unsafe extern "C" fn(u32, Ptr)>(proc(
                    "glEGLImageTargetTexture2DOES",
                )?),
                gen_textures: sym!(gles, b"glGenTextures"),
                delete_textures: sym!(gles, b"glDeleteTextures"),
                bind_texture: sym!(gles, b"glBindTexture"),
                gen_framebuffers: sym!(gles, b"glGenFramebuffers"),
                bind_framebuffer: sym!(gles, b"glBindFramebuffer"),
                framebuffer_texture: sym!(gles, b"glFramebufferTexture2D"),
                check_framebuffer: sym!(gles, b"glCheckFramebufferStatus"),
                pixel_store: sym!(gles, b"glPixelStorei"),
                read_pixels: sym!(gles, b"glReadPixels"),
                get_error: sym!(gles, b"glGetError"),
            };

            // This display is over our own GBM device, so it is ours alone:
            // Not the one the compositor or the NVENC import holds.
            let none = [EGL_NONE];
            let display =
                get_platform_display(EGL_PLATFORM_GBM_KHR, gbm.as_raw_mut().cast(), none.as_ptr());
            if display.is_null()
                || initialize(display, std::ptr::null_mut(), std::ptr::null_mut()) != EGL_TRUE
            {
                return Err("no EGL display over GBM".to_string());
            }
            if bind_api(EGL_OPENGL_ES_API) != EGL_TRUE {
                return Err("eglBindAPI".to_string());
            }
            // Configless (EGL_KHR_no_config_context) and surfaceless.
            let attribs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            let context = create_context(
                display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                attribs.as_ptr(),
            );
            if context.is_null()
                || (calls.make_current)(
                    display,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    context,
                ) != EGL_TRUE
            {
                return Err("no surfaceless GLES context".to_string());
            }
            let mut framebuffer = 0;
            (calls.gen_framebuffers)(1, &raw mut framebuffer);
            (calls.make_current)(
                display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            tracing::info!(node = %node.display(), "GL readback for tiled buffers ready");
            Ok(Self {
                calls,
                display,
                context,
                framebuffer,
                _gbm: gbm,
                _libraries: (egl, gles),
            })
        }
    }

    fn read(&self, desc: &DmabufDesc) -> Result<MappedPixels, String> {
        let [plane] = desc.planes.as_slice() else {
            return Err(format!("{} planes; one is read back", desc.planes.len()));
        };
        let int = |v: u32| i32::try_from(v).map_err(|e| e.to_string());
        let half = |v: u64| i32::from_ne_bytes(u32::try_from(v).unwrap_or(0).to_ne_bytes());
        let attribs = [
            0x3057, // EGL_WIDTH
            int(desc.width)?,
            0x3056, // EGL_HEIGHT
            int(desc.height)?,
            0x3271, // EGL_LINUX_DRM_FOURCC_EXT
            int(desc.fourcc)?,
            0x3272, // EGL_DMA_BUF_PLANE0_FD_EXT
            plane.fd.as_raw_fd(),
            0x3273, // EGL_DMA_BUF_PLANE0_OFFSET_EXT
            int(plane.offset)?,
            0x3274, // EGL_DMA_BUF_PLANE0_PITCH_EXT
            int(plane.stride)?,
            0x3443, // EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT
            half(desc.modifier & 0xffff_ffff),
            0x3444, // EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT
            half(desc.modifier >> 32),
            EGL_NONE,
        ];
        let (width, height) = (int(desc.width)?, int(desc.height)?);
        let mut rgba = vec![0u8; desc.width as usize * desc.height as usize * 4];
        let c = &self.calls;
        // SAFETY: the display and context are ours; the context is current on
        // this thread from here to the release below, under the readers'
        // mutex; `rgba` holds width by height four-byte pixels.
        unsafe {
            if (c.make_current)(
                self.display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                self.context,
            ) != EGL_TRUE
            {
                return Err("eglMakeCurrent".to_string());
            }
            let image = (c.create_image)(
                self.display,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attribs.as_ptr(),
            );
            let result = if image.is_null() {
                Err(format!("eglCreateImageKHR, modifier {:#x}", desc.modifier))
            } else {
                let mut texture = 0;
                (c.gen_textures)(1, &raw mut texture);
                (c.bind_texture)(GL_TEXTURE_2D, texture);
                (c.image_target)(GL_TEXTURE_2D, image);
                (c.bind_framebuffer)(GL_FRAMEBUFFER, self.framebuffer);
                (c.framebuffer_texture)(
                    GL_FRAMEBUFFER,
                    GL_COLOR_ATTACHMENT0,
                    GL_TEXTURE_2D,
                    texture,
                    0,
                );
                let status = (c.check_framebuffer)(GL_FRAMEBUFFER);
                let read = if status == GL_FRAMEBUFFER_COMPLETE {
                    (c.pixel_store)(GL_PACK_ALIGNMENT, 1);
                    (c.read_pixels)(
                        0,
                        0,
                        width,
                        height,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        rgba.as_mut_ptr().cast(),
                    );
                    match (c.get_error)() {
                        0 => Ok(()),
                        error => Err(format!("glReadPixels: GL error {error:#x}")),
                    }
                } else {
                    Err(format!("framebuffer incomplete: {status:#x}"))
                };
                (c.framebuffer_texture)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, 0, 0);
                (c.bind_framebuffer)(GL_FRAMEBUFFER, 0);
                (c.delete_textures)(1, &raw const texture);
                (c.destroy_image)(self.display, image);
                read
            };
            (c.make_current)(
                self.display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            result?;
        }
        // GL gives R, G, B, A; the nominal path hands on B, G, R, A.
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        Ok(MappedPixels {
            data: rgba,
            width: desc.width,
            height: desc.height,
            stride: desc.width * 4,
        })
    }
}
