//! Shared-memory buffer global restricted to the Pixman and GLES intersection.
use crate::display::State;
use smithay::{
    backend::renderer::{ImportMemWl, pixman::PixmanRenderer},
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, Resource, delegate_dispatch,
        delegate_global_dispatch,
        protocol::{
            wl_buffer::WlBuffer,
            wl_shm::{self, WlShm},
            wl_shm_pool::{self, WlShmPool},
        },
    },
    wayland::{
        buffer::BufferHandler,
        shm::{ShmBufferUserData, ShmHandler, ShmPoolUserData, ShmState},
    },
};
use std::error::Error;

// Headless has no EGL context, so keep the GLES 2/3 common floor; nested queries live GLES.
const GLES_BASE_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Abgr8888,
    wl_shm::Format::Xbgr8888,
];

pub(crate) fn init(display: &DisplayHandle) -> Result<ShmState, Box<dyn Error>> {
    init_with(display, &GLES_BASE_FORMATS)
}

/// Intersect Pixman's SHM formats with the active GLES renderer's formats.
pub(crate) fn init_with(
    display: &DisplayHandle,
    gles_formats: &[wl_shm::Format],
) -> Result<ShmState, Box<dyn Error>> {
    let pixman = PixmanRenderer::new()?;
    let formats = pixman
        .shm_formats()
        .filter(|format| gles_formats.contains(format));
    Ok(ShmState::new::<State>(display, formats))
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl Dispatch<WlShmPool, ShmPoolUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        pool: &WlShmPool,
        request: wl_shm_pool::Request,
        data: &ShmPoolUserData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        // Smithay 0.7.1 omits return after posting InvalidFd on size <= 0 and panics on 0.
        if matches!(request, wl_shm_pool::Request::Resize { size } if size <= 0) {
            pool.post_error(wl_shm::Error::InvalidFd, "invalid wl_shm_pool size");
            return;
        }
        // shortcut: require 4-byte alignment for 32-bit-only SHM buffers, copy or check per format when adding other formats.
        if let wl_shm_pool::Request::CreateBuffer { offset, stride, .. } = request
            && (offset % 4 != 0 || stride % 4 != 0)
        {
            return pool.post_error(wl_shm::Error::InvalidStride, "unaligned offset or stride");
        }
        <ShmState as Dispatch<WlShmPool, ShmPoolUserData, Self>>::request(
            state, client, pool, request, data, dh, init,
        );
    }
}

delegate_global_dispatch!(State: [WlShm: ()] => ShmState);
delegate_dispatch!(State: [WlShm: ()] => ShmState);
delegate_dispatch!(State: [WlBuffer: ShmBufferUserData] => ShmState);
