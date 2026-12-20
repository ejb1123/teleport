//! D3D11VA NV12 array slice -> shared GPU texture -> SDL NV12 texture.
//! The SDL texture remains usable for redraws without repeating the transfer.
use super::{GpuFrame, NonNull, Result, c_void, ensure};
use sdl2::{
    pixels::PixelFormatEnum,
    render::{Texture, TextureCreator, WindowCanvas},
    video::WindowContext,
};

unsafe extern "C" {
    fn tp_d3d11_new(window: u32, renderer: *mut c_void) -> *mut c_void;
    fn tp_d3d11_free(presenter: *mut c_void);
    fn tp_d3d11_copy(presenter: *mut c_void, frame: *const c_void, target: *mut c_void) -> i32;
}

pub(crate) struct Presenter(NonNull<c_void>);

impl Presenter {
    pub fn new(canvas: &WindowCanvas) -> Option<Self> {
        if canvas.info().name != "direct3d11" {
            return None;
        }
        NonNull::new(unsafe { tp_d3d11_new(canvas.window().id(), canvas.raw().cast()) }).map(Self)
    }

    pub fn transfer<'a>(
        &mut self,
        creator: &'a TextureCreator<WindowContext>,
        texture: &mut Option<Texture<'a>>,
        size: (u32, u32),
        frame: &GpuFrame,
    ) -> Result<()> {
        if texture.as_ref().is_none_or(|t| {
            let info = t.query();
            (info.width, info.height) != size
        }) {
            *texture =
                Some(creator.create_texture_static(PixelFormatEnum::NV12, size.0, size.1)?);
        }
        let target = texture.as_ref().unwrap().raw();
        let status = unsafe { tp_d3d11_copy(self.0.as_ptr(), frame.0.as_ptr(), target.cast()) };
        ensure!(status == 0, "D3D11 NV12 transfer returned 0x{status:08x}");
        Ok(())
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        unsafe { tp_d3d11_free(self.0.as_ptr()) }
    }
}
