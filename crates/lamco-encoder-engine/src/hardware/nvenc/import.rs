//! The import route for NVENC (specification 02 section 5). NVENC has no
//! DMA-BUF input, so the buffer becomes an EGLImage on NVIDIA's EGL device for
//! the encoder's CUDA device (`EGL_EXT_image_dma_buf_import`), CUDA maps that
//! image (`cuGraphicsEGLRegisterImage`; a linear buffer comes back as a
//! pitch-linear frame), and a CUDA kernel converts it into the NV12 buffer
//! NVENC encodes, with the full-range BT.709 matrix the VUI declares. Nothing
//! is copied through the CPU.
//!
//! The kernel is PTX generated here and compiled by the driver's JIT at
//! startup, so the binary needs no CUDA toolkit and no NVRTC. The CUDA EGL
//! interop entry points are not in cudarc's bindings and are taken from
//! `libcuda.so.1` directly, like the rest of the calls this route makes.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

use libloading::Library;

use crate::frame::{DmabufDesc, FOURCC_ARGB8888, FOURCC_XRGB8888, MODIFIER_LINEAR};

type EglDisplay = *mut c_void;
type EglDevice = *mut c_void;
type EglImage = *mut c_void;
type CuResult = c_int;
type CuDevicePtr = u64;

const EGL_PLATFORM_DEVICE_EXT: c_uint = 0x313F;
const EGL_DRM_RENDER_NODE_FILE_EXT: c_int = 0x3377;
const EGL_CUDA_DEVICE_NV: c_int = 0x323A;
const EGL_EXTENSIONS: c_int = 0x3055;
const EGL_LINUX_DMA_BUF_EXT: c_uint = 0x3270;
const EGL_WIDTH: c_int = 0x3057;
const EGL_HEIGHT: c_int = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: c_int = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: c_int = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: c_int = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: c_int = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: c_int = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: c_int = 0x3444;
const EGL_NONE: c_int = 0x3038;
const EGL_TRUE: c_uint = 1;

/// `CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY`.
const CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY: c_uint = 1;
/// `CU_EGL_FRAME_TYPE_PITCH`.
const CU_EGL_FRAME_TYPE_PITCH: c_uint = 1;
/// `CU_MEMORYTYPE_DEVICE`, `CU_MEMORYTYPE_ARRAY`.
const CU_MEMORYTYPE_DEVICE: c_uint = 2;
const CU_MEMORYTYPE_ARRAY: c_uint = 3;
/// Threads per block side.
const BLOCK: u32 = 16;

/// The formats this route imports.
const FORMATS: [u32; 2] = [FOURCC_ARGB8888, FOURCC_XRGB8888];

/// Formats, each with the modifiers it is imported in.
pub(crate) type ImportList = Vec<(u32, Vec<u64>)>;
/// `DRM_FORMAT_MOD_INVALID`, the implicit layout, which nothing imports on.
const MODIFIER_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The modifiers listed for one format: What NVIDIA's EGL said it imports
/// (external-only ones too, since CUDA maps the image and GL never samples
/// it), always with linear, which CUDA maps as a pitch frame, and never the
/// implicit layout.
fn listed(queried: &[u64]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::with_capacity(queried.len() + 1);
    for &m in queried {
        if m != MODIFIER_INVALID && !out.contains(&m) {
            out.push(m);
        }
    }
    if !out.contains(&MODIFIER_LINEAR) {
        out.push(MODIFIER_LINEAR);
    }
    out
}

/// `CUeglFrame` (cudaEGL.h).
#[repr(C)]
struct CuEglFrame {
    frame: [*mut c_void; 3],
    width: c_uint,
    height: c_uint,
    depth: c_uint,
    pitch: c_uint,
    plane_count: c_uint,
    num_channels: c_uint,
    frame_type: c_uint,
    egl_color_format: c_uint,
    cu_format: c_uint,
}

/// `CUDA_MEMCPY2D` (cuda.h).
#[repr(C)]
#[derive(Default)]
struct Memcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: c_uint,
    src_host: usize,
    src_device: CuDevicePtr,
    src_array: usize,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: c_uint,
    dst_host: usize,
    dst_device: CuDevicePtr,
    dst_array: usize,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

/// Look a symbol up in `lib` and copy the function pointer out.
macro_rules! symbol {
    ($lib:expr, $name:literal) => {
        // SAFETY: the type at the use site is the C prototype of `$name`.
        *unsafe { $lib.get($name) }
            .map_err(|e| format!("{}: {e}", String::from_utf8_lossy($name)))?
    };
}

struct Egl {
    get_error: unsafe extern "C" fn() -> c_int,
    initialize: unsafe extern "C" fn(EglDisplay, *mut c_int, *mut c_int) -> c_uint,
    query_string: unsafe extern "C" fn(EglDisplay, c_int) -> *const c_char,
    query_devices: unsafe extern "C" fn(c_int, *mut EglDevice, *mut c_int) -> c_uint,
    query_device_string: unsafe extern "C" fn(EglDevice, c_int) -> *const c_char,
    query_device_attrib: unsafe extern "C" fn(EglDevice, c_int, *mut isize) -> c_uint,
    get_platform_display: unsafe extern "C" fn(c_uint, *mut c_void, *const c_int) -> EglDisplay,
    create_image: unsafe extern "C" fn(
        EglDisplay,
        *mut c_void,
        c_uint,
        *mut c_void,
        *const c_int,
    ) -> EglImage,
    destroy_image: unsafe extern "C" fn(EglDisplay, EglImage) -> c_uint,
    /// `eglQueryDmaBufModifiersEXT`, where the driver has it.
    query_modifiers: Option<
        unsafe extern "C" fn(EglDisplay, c_int, c_int, *mut u64, *mut c_uint, *mut c_int) -> c_uint,
    >,
    _lib: Library,
}

impl Egl {
    fn load() -> Result<Self, String> {
        // SAFETY: libEGL's initialisers have no preconditions.
        let lib = unsafe { Library::new("libEGL.so.1") }.map_err(|e| format!("libEGL: {e}"))?;
        let get_proc: unsafe extern "C" fn(*const c_char) -> *mut c_void =
            symbol!(lib, b"eglGetProcAddress");
        let extension = |name: &str| -> Result<*mut c_void, String> {
            let c = CString::new(name).map_err(|e| e.to_string())?;
            // SAFETY: a NUL-terminated name; a null result means absent.
            let p = unsafe { get_proc(c.as_ptr()) };
            if p.is_null() {
                Err(format!("{name} is not available"))
            } else {
                Ok(p)
            }
        };
        let get_error = symbol!(lib, b"eglGetError");
        let initialize = symbol!(lib, b"eglInitialize");
        let query_string = symbol!(lib, b"eglQueryString");
        let query_devices = extension("eglQueryDevicesEXT")?;
        let query_device_string = extension("eglQueryDeviceStringEXT")?;
        let query_device_attrib = extension("eglQueryDeviceAttribEXT")?;
        let get_platform_display = extension("eglGetPlatformDisplayEXT")?;
        let create_image = extension("eglCreateImageKHR")?;
        let destroy_image = extension("eglDestroyImageKHR")?;
        let query_modifiers = extension("eglQueryDmaBufModifiersEXT").ok();
        // SAFETY: each pointer comes from eglGetProcAddress for the named
        // extension function and is given that function's prototype.
        unsafe {
            Ok(Self {
                query_modifiers: query_modifiers.map(|p| {
                    std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(
                            EglDisplay,
                            c_int,
                            c_int,
                            *mut u64,
                            *mut c_uint,
                            *mut c_int,
                        ) -> c_uint,
                    >(p)
                }),
                get_error,
                initialize,
                query_string,
                query_devices: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(c_int, *mut EglDevice, *mut c_int) -> c_uint,
                >(query_devices),
                query_device_string: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(EglDevice, c_int) -> *const c_char,
                >(query_device_string),
                query_device_attrib: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(EglDevice, c_int, *mut isize) -> c_uint,
                >(query_device_attrib),
                get_platform_display: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(c_uint, *mut c_void, *const c_int) -> EglDisplay,
                >(get_platform_display),
                create_image: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(
                        EglDisplay,
                        *mut c_void,
                        c_uint,
                        *mut c_void,
                        *const c_int,
                    ) -> EglImage,
                >(create_image),
                destroy_image: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(EglDisplay, EglImage) -> c_uint,
                >(destroy_image),
                _lib: lib,
            })
        }
    }

    /// A device string, or empty.
    fn device_string(&self, device: EglDevice, name: c_int) -> String {
        // SAFETY: a device from eglQueryDevicesEXT; a null result means unset.
        let p = unsafe { (self.query_device_string)(device, name) };
        if p.is_null() {
            String::new()
        } else {
            // SAFETY: EGL returns a NUL-terminated string it owns.
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
    }
}

/// NVIDIA's EGL display for one CUDA device, initialised. It is never
/// terminated: EGL gives every caller in the process the same display for
/// the same device, so the compositor of a session host renders on this
/// one, and terminating it would end the compositor's contexts. A second
/// initialisation of a live display is a no-op, so opening it again costs
/// nothing.
struct Display {
    egl: Egl,
    display: EglDisplay,
    render_node: PathBuf,
    /// The formats and modifiers this display imports, for the inventory and
    /// the stream's import list (SDS 01 section 3.1: the compositor renders
    /// in one of them).
    formats: ImportList,
}

impl Display {
    /// The EGL device whose CUDA device is `ordinal` (`EGL_NV_device_cuda`)
    /// and that imports DMA-BUFs.
    fn open(ordinal: isize) -> Result<Self, String> {
        let egl = Egl::load()?;
        let mut devices = [std::ptr::null_mut(); 16];
        let mut count: c_int = 0;
        // SAFETY: the array holds 16 entries, as passed.
        if unsafe { (egl.query_devices)(16, devices.as_mut_ptr(), &raw mut count) } != EGL_TRUE {
            return Err("eglQueryDevicesEXT failed".to_string());
        }
        let count = usize::try_from(count).unwrap_or(0).min(devices.len());
        for &device in &devices[..count] {
            if !egl
                .device_string(device, EGL_EXTENSIONS)
                .contains("EGL_NV_device_cuda")
            {
                continue;
            }
            let mut cuda: isize = -1;
            // SAFETY: an NVIDIA device, which answers EGL_CUDA_DEVICE_NV.
            let asked =
                unsafe { (egl.query_device_attrib)(device, EGL_CUDA_DEVICE_NV, &raw mut cuda) };
            if asked != EGL_TRUE || cuda != ordinal {
                continue;
            }
            let render_node =
                PathBuf::from(egl.device_string(device, EGL_DRM_RENDER_NODE_FILE_EXT));
            let attribs = [EGL_NONE];
            // SAFETY: the device platform takes the device as its native display.
            let display = unsafe {
                (egl.get_platform_display)(EGL_PLATFORM_DEVICE_EXT, device, attribs.as_ptr())
            };
            let (mut major, mut minor) = (0, 0);
            // SAFETY: a display from eglGetPlatformDisplayEXT.
            if display.is_null()
                || unsafe { (egl.initialize)(display, &raw mut major, &raw mut minor) } != EGL_TRUE
            {
                // SAFETY: no arguments.
                return Err(format!("eglInitialize: {:#x}", unsafe {
                    (egl.get_error)()
                }));
            }
            // SAFETY: an initialised display; EGL owns the string.
            let extensions = unsafe {
                let p = (egl.query_string)(display, EGL_EXTENSIONS);
                if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            if !extensions.contains("EGL_EXT_image_dma_buf_import") {
                return Err("NVIDIA's EGL does not import DMA-BUFs here".to_string());
            }
            let with_modifiers = extensions.contains("EGL_EXT_image_dma_buf_import_modifiers");
            let formats = FORMATS
                .iter()
                .map(|&fourcc| {
                    let queried = if with_modifiers {
                        query_modifiers(&egl, display, fourcc)
                    } else {
                        Vec::new()
                    };
                    (fourcc, listed(&queried))
                })
                .collect();
            return Ok(Self {
                egl,
                display,
                render_node,
                formats,
            });
        }
        Err(format!("no NVIDIA EGL device for CUDA device {ordinal}"))
    }
}

/// The modifiers `display` imports `fourcc` with, or none when it won't say.
fn query_modifiers(egl: &Egl, display: EglDisplay, fourcc: u32) -> Vec<u64> {
    let Some(query) = egl.query_modifiers else {
        return Vec::new();
    };
    let Ok(format) = c_int::try_from(fourcc) else {
        return Vec::new();
    };
    let mut count: c_int = 0;
    // SAFETY: a size query (max 0, null arrays) on an initialised display.
    let asked = unsafe {
        query(
            display,
            format,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut count,
        )
    };
    let Ok(len) = usize::try_from(count) else {
        return Vec::new();
    };
    if asked != EGL_TRUE || len == 0 {
        return Vec::new();
    }
    let mut modifiers = vec![0u64; len];
    let mut external = vec![0 as c_uint; len];
    // SAFETY: both arrays hold `count` entries, as passed.
    let asked = unsafe {
        query(
            display,
            format,
            count,
            modifiers.as_mut_ptr(),
            external.as_mut_ptr(),
            &raw mut count,
        )
    };
    if asked != EGL_TRUE {
        return Vec::new();
    }
    modifiers.truncate(usize::try_from(count).unwrap_or(0));
    modifiers
}

struct Cuda {
    register: unsafe extern "C" fn(*mut *mut c_void, EglImage, c_uint) -> CuResult,
    unregister: unsafe extern "C" fn(*mut c_void) -> CuResult,
    mapped_frame: unsafe extern "C" fn(*mut CuEglFrame, *mut c_void, c_uint, c_uint) -> CuResult,
    module_load: unsafe extern "C" fn(*mut *mut c_void, *const c_void) -> CuResult,
    module_unload: unsafe extern "C" fn(*mut c_void) -> CuResult,
    get_function: unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *const c_char) -> CuResult,
    launch: unsafe extern "C" fn(
        *mut c_void,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        *mut c_void,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> CuResult,
    synchronize: unsafe extern "C" fn() -> CuResult,
    alloc_pitch:
        unsafe extern "C" fn(*mut CuDevicePtr, *mut usize, usize, usize, c_uint) -> CuResult,
    free: unsafe extern "C" fn(CuDevicePtr) -> CuResult,
    memcpy_2d: unsafe extern "C" fn(*const Memcpy2D) -> CuResult,
    _lib: Library,
}

impl Cuda {
    fn load() -> Result<Self, String> {
        // SAFETY: libcuda's initialisers have no preconditions; the encoder
        // has already initialised the driver API.
        let lib = unsafe { Library::new("libcuda.so.1") }.map_err(|e| format!("libcuda: {e}"))?;
        Ok(Self {
            register: symbol!(lib, b"cuGraphicsEGLRegisterImage"),
            unregister: symbol!(lib, b"cuGraphicsUnregisterResource"),
            mapped_frame: symbol!(lib, b"cuGraphicsResourceGetMappedEglFrame"),
            module_load: symbol!(lib, b"cuModuleLoadData"),
            module_unload: symbol!(lib, b"cuModuleUnload"),
            get_function: symbol!(lib, b"cuModuleGetFunction"),
            launch: symbol!(lib, b"cuLaunchKernel"),
            synchronize: symbol!(lib, b"cuCtxSynchronize"),
            alloc_pitch: symbol!(lib, b"cuMemAllocPitch_v2"),
            free: symbol!(lib, b"cuMemFree_v2"),
            memcpy_2d: symbol!(lib, b"cuMemcpy2D_v2"),
            _lib: lib,
        })
    }
}

fn check(what: &str, result: CuResult) -> Result<(), String> {
    if result == 0 {
        Ok(())
    } else {
        Err(format!("{what}: CUDA error {result}"))
    }
}

/// An NV12 picture in device memory: the luma rows, then the chroma rows,
/// `pitch` bytes apart, as NVENC reads a registered CUDA buffer.
pub(crate) struct DeviceNv12 {
    pub(crate) ptr: CuDevicePtr,
    pub(crate) pitch: usize,
    free: unsafe extern "C" fn(CuDevicePtr) -> CuResult,
}

impl Drop for DeviceNv12 {
    fn drop(&mut self) {
        // SAFETY: allocated by cuMemAllocPitch in `Interop::alloc_nv12`, freed
        // once, with the encoder's context current (its drop binds it).
        let _ = unsafe { (self.free)(self.ptr) };
    }
}

/// The import route for one encoder: the EGL display, the CUDA calls and
/// the conversion kernel. Built, used and dropped with the encoder's CUDA
/// context current on the calling thread.
pub(crate) struct Interop {
    display: Display,
    cuda: Cuda,
    module: *mut c_void,
    kernel: *mut c_void,
    /// A linear copy of a frame CUDA hands out as an array, when one does.
    scratch: Option<DeviceNv12>,
}

impl Interop {
    pub(crate) fn open(ordinal: isize) -> Result<Self, String> {
        let display = Display::open(ordinal)?;
        let cuda = Cuda::load()?;
        let source = CString::new(ptx()).map_err(|e| e.to_string())?;
        let mut module = std::ptr::null_mut();
        // SAFETY: NUL-terminated PTX text; the driver JIT compiles it for
        // the current context's device.
        check("cuModuleLoadData", unsafe {
            (cuda.module_load)(&raw mut module, source.as_ptr().cast())
        })?;
        let mut kernel = std::ptr::null_mut();
        // SAFETY: the module just loaded, and the entry point it defines.
        let found =
            unsafe { (cuda.get_function)(&raw mut kernel, module, c"bgra_to_nv12".as_ptr()) };
        if let Err(e) = check("cuModuleGetFunction", found) {
            // SAFETY: loaded above, unloaded once.
            unsafe { (cuda.module_unload)(module) };
            return Err(e);
        }
        Ok(Self {
            display,
            cuda,
            module,
            kernel,
            scratch: None,
        })
    }

    /// The render node of the device this route imports on.
    pub(crate) fn render_node(&self) -> &Path {
        &self.display.render_node
    }

    /// The formats and modifiers this route imports.
    pub(crate) fn formats(&self) -> ImportList {
        self.display.formats.clone()
    }

    /// An NV12 picture of `width` by `height` in device memory.
    pub(crate) fn alloc_nv12(&self, width: u32, height: u32) -> Result<DeviceNv12, String> {
        self.alloc(width as usize, height as usize * 3 / 2)
    }

    fn alloc(&self, row_bytes: usize, rows: usize) -> Result<DeviceNv12, String> {
        let (mut ptr, mut pitch) = (0, 0);
        // SAFETY: out-parameters for one pitched allocation.
        check("cuMemAllocPitch", unsafe {
            (self.cuda.alloc_pitch)(&raw mut ptr, &raw mut pitch, row_bytes, rows, 16)
        })?;
        Ok(DeviceNv12 {
            ptr,
            pitch,
            free: self.cuda.free,
        })
    }

    /// Convert `desc` (linear BGRA or BGRX, `width` by `height`) into
    /// `target`, and wait for the GPU, so the producer's buffer can be reused
    /// and NVENC reads a finished picture.
    pub(crate) fn convert(
        &mut self,
        desc: &DmabufDesc,
        target: CuDevicePtr,
        target_pitch: usize,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let [plane] = desc.planes.as_slice() else {
            return Err(format!("{} planes; one is imported", desc.planes.len()));
        };
        if desc.fourcc != FOURCC_ARGB8888 && desc.fourcc != FOURCC_XRGB8888 {
            return Err(format!("DRM format {:#010x} is not imported", desc.fourcc));
        }
        let int = |v: u32| c_int::try_from(v).map_err(|e| e.to_string());
        // EGL takes each 32-bit half of the modifier as an EGLint, bit for bit.
        let half = |v: u64| c_int::from_ne_bytes(u32::try_from(v).unwrap_or(0).to_ne_bytes());
        let attribs = [
            EGL_WIDTH,
            int(desc.width)?,
            EGL_HEIGHT,
            int(desc.height)?,
            EGL_LINUX_DRM_FOURCC_EXT,
            int(desc.fourcc)?,
            EGL_DMA_BUF_PLANE0_FD_EXT,
            plane.fd.as_raw_fd(),
            EGL_DMA_BUF_PLANE0_OFFSET_EXT,
            int(plane.offset)?,
            EGL_DMA_BUF_PLANE0_PITCH_EXT,
            int(plane.stride)?,
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            half(desc.modifier & 0xffff_ffff),
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
            half(desc.modifier >> 32),
            EGL_NONE,
        ];
        let (display, create_image, destroy_image, get_error) = (
            self.display.display,
            self.display.egl.create_image,
            self.display.egl.destroy_image,
            self.display.egl.get_error,
        );
        // SAFETY: an initialised display, no context, a NONE-terminated list
        // describing a buffer the caller keeps open for this call. EGL takes
        // its own reference to the buffer.
        let image = unsafe {
            create_image(
                display,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attribs.as_ptr(),
            )
        };
        if image.is_null() {
            // SAFETY: no arguments.
            return Err(format!("eglCreateImageKHR: {:#x}", unsafe { get_error() }));
        }
        let result = self.convert_image(image, (target, target_pitch), width, height);
        // SAFETY: created above, destroyed once, after CUDA let go of it.
        unsafe { destroy_image(display, image) };
        result
    }

    fn convert_image(
        &mut self,
        image: EglImage,
        target: (CuDevicePtr, usize),
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let mut resource = std::ptr::null_mut();
        // SAFETY: an EGLImage on NVIDIA's display; read only.
        check("cuGraphicsEGLRegisterImage", unsafe {
            (self.cuda.register)(
                &raw mut resource,
                image,
                CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
            )
        })?;
        let result = self.convert_resource(resource, target, width, height);
        // SAFETY: registered above, after the kernel finished with it.
        let _ = unsafe { (self.cuda.unregister)(resource) };
        result
    }

    fn convert_resource(
        &mut self,
        resource: *mut c_void,
        (target, target_pitch): (CuDevicePtr, usize),
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let mut frame = CuEglFrame {
            frame: [std::ptr::null_mut(); 3],
            width: 0,
            height: 0,
            depth: 0,
            pitch: 0,
            plane_count: 0,
            num_channels: 0,
            frame_type: 0,
            egl_color_format: 0,
            cu_format: 0,
        };
        // SAFETY: a registered EGL resource, plane 0 of level 0.
        check("cuGraphicsResourceGetMappedEglFrame", unsafe {
            (self.cuda.mapped_frame)(&raw mut frame, resource, 0, 0)
        })?;
        if frame.width < width || frame.height < height {
            return Err(format!(
                "the buffer is {}x{}, the picture {width}x{height}",
                frame.width, frame.height
            ));
        }
        let (source, source_pitch) = if frame.frame_type == CU_EGL_FRAME_TYPE_PITCH {
            (frame.frame[0] as CuDevicePtr, frame.pitch as usize)
        } else {
            // An array: copy it into a linear buffer on the device first.
            if self.scratch.is_none() {
                self.scratch = Some(self.alloc(width as usize * 4, height as usize)?);
            }
            let Some(scratch) = &self.scratch else {
                unreachable!("allocated above")
            };
            let copy = Memcpy2D {
                src_memory_type: CU_MEMORYTYPE_ARRAY,
                src_array: frame.frame[0] as usize,
                dst_memory_type: CU_MEMORYTYPE_DEVICE,
                dst_device: scratch.ptr,
                dst_pitch: scratch.pitch,
                width_in_bytes: width as usize * 4,
                height: height as usize,
                ..Memcpy2D::default()
            };
            // SAFETY: an array of at least this size, and a scratch buffer of it.
            check("cuMemcpy2D", unsafe {
                (self.cuda.memcpy_2d)(&raw const copy)
            })?;
            (scratch.ptr, scratch.pitch)
        };
        let pitch = |p: usize| u32::try_from(p).map_err(|e| e.to_string());
        let mut src = source;
        let mut src_pitch = pitch(source_pitch)?;
        let mut luma = target;
        let mut luma_pitch = pitch(target_pitch)?;
        let mut chroma = target + u64::from(luma_pitch) * u64::from(height);
        let mut chroma_pitch = luma_pitch;
        let (mut w, mut h) = (width, height);
        let mut params: [*mut c_void; 8] = [
            (&raw mut src).cast(),
            (&raw mut src_pitch).cast(),
            (&raw mut luma).cast(),
            (&raw mut luma_pitch).cast(),
            (&raw mut chroma).cast(),
            (&raw mut chroma_pitch).cast(),
            (&raw mut w).cast(),
            (&raw mut h).cast(),
        ];
        // SAFETY: the kernel's eight parameters, in order and by their PTX
        // types; one thread per 2 by 2 block of the picture.
        check("cuLaunchKernel", unsafe {
            (self.cuda.launch)(
                self.kernel,
                (width / 2).div_ceil(BLOCK),
                (height / 2).div_ceil(BLOCK),
                1,
                BLOCK,
                BLOCK,
                1,
                0,
                std::ptr::null_mut(),
                params.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        })?;
        // SAFETY: no arguments; waits for the kernel above.
        check("cuCtxSynchronize", unsafe { (self.cuda.synchronize)() })
    }
}

impl Drop for Interop {
    fn drop(&mut self) {
        self.scratch = None;
        // SAFETY: loaded in `open`, unloaded once, with the context current.
        let _ = unsafe { (self.cuda.module_unload)(self.module) };
    }
}

/// Whether NVIDIA's EGL imports DMA-BUFs for CUDA device 0, on which render
/// node, and in which formats and modifiers; for the inventory. Opens an EGL
/// display (left initialised, see [`Display`]), nothing else.
pub(crate) fn probe() -> Option<(PathBuf, ImportList)> {
    match Display::open(0) {
        Ok(display) => Some((display.render_node.clone(), display.formats.clone())),
        Err(e) => {
            tracing::debug!("NVENC import unavailable: {e}");
            None
        }
    }
}

/// An `f32` as a PTX hexadecimal literal.
fn literal(value: f32) -> String {
    format!("0f{:08X}", value.to_bits())
}

/// The conversion kernel, `bgra_to_nv12(src, src_pitch, y, y_pitch, uv,
/// uv_pitch, width, height)`: one thread per 2 by 2 block, the full-range
/// BT.709 matrix of the CPU path (`ColorMatrix::BT709`), chroma from the
/// block's mean colour.
pub(crate) fn ptx() -> String {
    let mut text = String::from(
        ".version 7.0\n.target sm_50\n.address_size 64\n\n\
         .visible .entry bgra_to_nv12(\n  .param .u64 p_src, .param .u32 p_src_pitch,\n  \
         .param .u64 p_y, .param .u32 p_y_pitch,\n  .param .u64 p_uv, .param .u32 p_uv_pitch,\n  \
         .param .u32 p_width, .param .u32 p_height)\n{\n  .reg .pred %p<4>;\n  .reg .b32 %r<80>;\n  \
         .reg .b64 %rd<40>;\n  .reg .f32 %f<60>;\n",
    );
    text += "  ld.param.u64 %rd1, [p_src];\n  ld.param.u32 %r1, [p_src_pitch];\n  ld.param.u64 %rd2, [p_y];\n  \
          ld.param.u32 %r2, [p_y_pitch];\n  ld.param.u64 %rd3, [p_uv];\n  ld.param.u32 %r3, [p_uv_pitch];\n  \
          ld.param.u32 %r4, [p_width];\n  ld.param.u32 %r5, [p_height];\n";
    text += "  cvta.to.global.u64 %rd1, %rd1;\n  cvta.to.global.u64 %rd2, %rd2;\n  cvta.to.global.u64 %rd3, %rd3;\n";
    text += "  mov.u32 %r6, %ctaid.x;\n  mov.u32 %r7, %ntid.x;\n  mov.u32 %r8, %tid.x;\n  mad.lo.u32 %r9, %r6, %r7, %r8;\n";
    text += "  mov.u32 %r6, %ctaid.y;\n  mov.u32 %r7, %ntid.y;\n  mov.u32 %r8, %tid.y;\n  mad.lo.u32 %r10, %r6, %r7, %r8;\n";
    text += "  shl.b32 %r11, %r9, 1;\n  shl.b32 %r12, %r10, 1;\n  setp.ge.u32 %p1, %r11, %r4;\n  \
          setp.ge.u32 %p2, %r12, %r5;\n  or.pred %p3, %p1, %p2;\n  @%p3 bra DONE;\n";
    text += "  mov.f32 %f1, 0f00000000;\n  mov.f32 %f2, 0f00000000;\n  mov.f32 %f3, 0f00000000;\n";
    let (kr, kg, kb) = crate::h264::color_convert::ColorMatrix::BT709.luma_coefficients();
    for (index, (dx, dy)) in [(0u32, 0u32), (1, 0), (0, 1), (1, 1)]
        .into_iter()
        .enumerate()
    {
        let index = u32::try_from(index).unwrap_or(0);
        let ri = 20 + index * 10;
        let fi = 10 + index * 8;
        let di = 10 + index * 6;
        text += &format!(
            "  add.u32 %r{x}, %r11, {dx};\n  add.u32 %r{y}, %r12, {dy};\n",
            x = ri,
            y = ri + 1
        );
        text += &format!(
            "  mul.wide.u32 %rd{a}, %r{y}, %r1;\n  mul.wide.u32 %rd{c}, %r{x}, 4;\n  add.s64 %rd{a}, %rd{a}, %rd{c};\n  \
             add.s64 %rd{a}, %rd1, %rd{a};\n  ld.global.u32 %r{px}, [%rd{a}];\n",
            a = di,
            c = di + 1,
            x = ri,
            y = ri + 1,
            px = ri + 2
        );
        text += &format!(
            "  bfe.u32 %r{b}, %r{px}, 0, 8;\n  bfe.u32 %r{g}, %r{px}, 8, 8;\n  bfe.u32 %r{rr}, %r{px}, 16, 8;\n",
            b = ri + 3,
            g = ri + 4,
            rr = ri + 5,
            px = ri + 2
        );
        text += &format!(
            "  cvt.rn.f32.u32 %f{fb}, %r{b};\n  cvt.rn.f32.u32 %f{fg}, %r{g};\n  cvt.rn.f32.u32 %f{fr}, %r{rr};\n",
            fb = fi,
            fg = fi + 1,
            fr = fi + 2,
            b = ri + 3,
            g = ri + 4,
            rr = ri + 5
        );
        text += &format!(
            "  mul.rn.f32 %f{y}, %f{fr}, {kr};\n  fma.rn.f32 %f{y}, %f{fg}, {kg}, %f{y};\n  \
             fma.rn.f32 %f{y}, %f{fb}, {kb}, %f{y};\n",
            y = fi + 3,
            fr = fi + 2,
            fg = fi + 1,
            fb = fi,
            kr = literal(kr),
            kg = literal(kg),
            kb = literal(kb)
        );
        text += &format!(
            "  cvt.rni.u32.f32 %r{yy}, %f{y};\n  min.u32 %r{yy}, %r{yy}, 255;\n",
            yy = ri + 6,
            y = fi + 3
        );
        text += &format!(
            "  mul.wide.u32 %rd{a}, %r{y}, %r2;\n  cvt.u64.u32 %rd{c}, %r{x};\n  add.s64 %rd{a}, %rd{a}, %rd{c};\n  \
             add.s64 %rd{a}, %rd2, %rd{a};\n  st.global.u8 [%rd{a}], %r{yy};\n",
            a = di + 2,
            c = di + 3,
            y = ri + 1,
            x = ri,
            yy = ri + 6
        );
        text += &format!(
            "  add.f32 %f1, %f1, %f{fr};\n  add.f32 %f2, %f2, %f{fg};\n  add.f32 %f3, %f3, %f{fb};\n",
            fr = fi + 2,
            fg = fi + 1,
            fb = fi
        );
    }
    // The block's mean colour, then Cb and Cr centred on 128.
    text += &format!(
        "  mul.rn.f32 %f1, %f1, {q};\n  mul.rn.f32 %f2, %f2, {q};\n  mul.rn.f32 %f3, %f3, {q};\n",
        q = literal(0.25)
    );
    let cb = (-kr / (2.0 * (1.0 - kb)), -kg / (2.0 * (1.0 - kb)), 0.5);
    let cr = (0.5, -kg / (2.0 * (1.0 - kr)), -kb / (2.0 * (1.0 - kr)));
    for (reg, (a, b, c)) in [(50, cb), (51, cr)] {
        text += &format!(
            "  mul.rn.f32 %f{reg}, %f1, {a};\n  fma.rn.f32 %f{reg}, %f2, {b}, %f{reg};\n  \
             fma.rn.f32 %f{reg}, %f3, {c}, %f{reg};\n  add.f32 %f{reg}, %f{reg}, {o};\n",
            a = literal(a),
            b = literal(b),
            c = literal(c),
            o = literal(128.0)
        );
    }
    text += "  cvt.rni.u32.f32 %r70, %f50;\n  min.u32 %r70, %r70, 255;\n  \
          cvt.rni.u32.f32 %r71, %f51;\n  min.u32 %r71, %r71, 255;\n";
    text += "  mul.wide.u32 %rd35, %r10, %r3;\n  mul.wide.u32 %rd36, %r9, 2;\n  add.s64 %rd35, %rd35, %rd36;\n  \
          add.s64 %rd35, %rd3, %rd35;\n  st.global.u8 [%rd35], %r70;\n  st.global.u8 [%rd35+1], %r71;\n";
    text += "DONE:\n  ret;\n}\n";
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_carries_the_cpu_paths_matrix() {
        let text = ptx();
        let (kr, kg, kb) = crate::h264::color_convert::ColorMatrix::BT709.luma_coefficients();
        for k in [kr, kg, kb, 0.25, 128.0] {
            assert!(text.contains(&literal(k)), "constant {k}");
        }
        // The chroma rows are the luma row's own derivation.
        assert!(text.contains(&literal(-kr / (2.0 * (1.0 - kb)))));
        assert!(text.contains(&literal(-kb / (2.0 * (1.0 - kr)))));
        assert!(text.contains(".entry bgra_to_nv12("));
        assert_eq!(text.matches("ld.global.u32").count(), 4, "four pixels");
        assert_eq!(
            text.matches("st.global.u8").count(),
            6,
            "four luma, two chroma"
        );
    }

    #[test]
    fn linear_is_always_listed_and_the_implicit_layout_never() {
        assert_eq!(listed(&[]), vec![MODIFIER_LINEAR]);
        let block_linear = 0x0300_0000_0060_6015_u64;
        assert_eq!(
            listed(&[block_linear, MODIFIER_INVALID, block_linear]),
            vec![block_linear, MODIFIER_LINEAR]
        );
        assert_eq!(
            listed(&[MODIFIER_LINEAR, block_linear]),
            vec![MODIFIER_LINEAR, block_linear]
        );
    }

    #[test]
    fn a_literal_is_the_bit_pattern() {
        assert_eq!(literal(1.0), "0f3F800000");
        assert_eq!(literal(0.25), "0f3E800000");
    }
}
