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

// Formats accepted by both GLES 2 and GLES 3 in Smithay 0.7.1 without an EGL context.
// shortcut: static GLES 2 floor omits GLES 3 10-bit formats, query live GlesRenderer in S12.
const GLES_BASE_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Abgr8888,
    wl_shm::Format::Xbgr8888,
];

pub(crate) fn init(display: &DisplayHandle) -> Result<ShmState, Box<dyn Error>> {
    let pixman = PixmanRenderer::new()?;
    let formats = pixman
        .shm_formats()
        .filter(|format| GLES_BASE_FORMATS.contains(format));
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
