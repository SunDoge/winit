//! # Winit's Wayland backend.
//!
//! **Note:** Windows don't appear on Wayland until you draw/present to them.
//!
//! By default, Winit loads system libraries using `dlopen`. This can be
//! disabled by disabling the `"wayland-dlopen"` cargo feature.
//!
//! ## Client-side decorations
//!
//! Winit provides client-side decorations by default, but the behaviour can
//! be controlled with the following feature flags:
//!
//! * `wayland-csd-adwaita` (default).
//! * `wayland-csd-adwaita-crossfont`.
//! * `wayland-csd-adwaita-notitle`.
//! * `wayland-csd-adwaita-notitlebar`.

#![allow(clippy::mutable_key_type)]
#![warn(clippy::exhaustive_enums)]

use std::ffi::c_void;
use std::hash::BuildHasher;
use std::ptr::NonNull;

use dpi::{LogicalSize, PhysicalSize};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::shm::slot::{Buffer, CreateBufferError, SlotPool};
use wayland_client::protocol::wl_shm::Format;
use winit_core::data_transfer::DataTransferId;
use winit_core::event_loop::ActiveEventLoop as CoreActiveEventLoop;
use winit_core::window::{
    ActivationToken, PlatformWindowAttributes, Window as CoreWindow, WindowId,
};

macro_rules! os_error {
    ($error:expr) => {{ winit_core::error::OsError::new(line!(), file!(), $error) }};
}

mod data_transfer;
mod dialog;
mod event_loop;
mod output;
mod popup;
mod seat;
mod state;
mod types;
mod window;

pub use self::data_transfer::{DataOffer, DragSource, MimeData, MimeType};
pub use self::event_loop::{ActiveEventLoop, EventLoop};
pub use self::popup::Popup;
pub use self::window::Window;
use crate::dialog::Dialog;

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

impl ActiveEventLoopExtWayland for dyn CoreActiveEventLoop + '_ {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.cast_ref::<ActiveEventLoop>().is_some()
    }
}

/// Additional methods on [`EventLoop`] that are specific to Wayland.
pub trait EventLoopExtWayland {
    /// True if the [`EventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

/// Additional methods when building event loop that are specific to Wayland.
pub trait EventLoopBuilderExtWayland {
    /// Force using Wayland.
    fn with_wayland(&mut self) -> &mut Self;

    /// Whether to allow the event loop to be created off of the main thread.
    ///
    /// By default, the window is only allowed to be created on the main
    /// thread, to make platform compatibility easier.
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self;
}

/// Additional methods on [`Window`] that are specific to Wayland.
///
/// [`Window`]: crate::window::Window
pub trait WindowExtWayland {
    /// Returns `xdg_toplevel` of the window or [`None`] if the window is X11 window.
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>>;

    /// Whether this window supports [`Self::set_buffer_crop`].
    ///
    /// Requires both the Wayland viewporter and fractional scale protocols.
    fn supports_buffer_crop(&self) -> bool;

    /// Displays the top-left portion of the next buffer, in physical pixels,
    /// scaled to the surface size. Pass [`None`] to display the entire buffer.
    ///
    /// This allows reusing an oversized buffer during interactive resizing.
    /// The crop takes effect on the next surface commit and persists until
    /// changed. Set it immediately before presenting, and reset it before
    /// switching back to a smaller buffer. This does not commit the surface.
    ///
    /// The crop must fit inside every buffer committed while it is active.
    /// Winit cannot check this. An out-of-bounds crop is a fatal Wayland
    /// protocol error.
    ///
    /// Returns `false` without changing the crop if unsupported, if either
    /// dimension is zero, or if it exceeds the Wayland fixed-point range.
    #[must_use]
    fn set_buffer_crop(&self, size: Option<PhysicalSize<u32>>) -> bool;
}

impl WindowExtWayland for dyn CoreWindow + '_ {
    #[inline]
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>> {
        window_common(self)?.xdg_toplevel()
    }

    fn supports_buffer_crop(&self) -> bool {
        window_common(self)
            .is_some_and(|window| window.state.lock().unwrap().crop_viewport().is_some())
    }

    fn set_buffer_crop(&self, size: Option<PhysicalSize<u32>>) -> bool {
        let Some(window) = window_common(self) else { return false };
        let state = window.state.lock().unwrap();
        let Some(viewport) = state.crop_viewport() else { return false };
        let Some([x, y, width, height]) = crop_source(size) else { return false };
        viewport.set_source(x, y, width, height);
        true
    }
}

fn window_common(window: &dyn CoreWindow) -> Option<&window::common::WindowCommon> {
    if let Some(window) = window.cast_ref::<Window>() {
        return Some(&window.common);
    }
    if let Some(dialog) = window.cast_ref::<Dialog>() {
        return Some(&dialog.common);
    }
    window.cast_ref::<Popup>().map(|popup| &popup.common)
}

fn crop_source(size: Option<PhysicalSize<u32>>) -> Option<[f64; 4]> {
    let Some(size) = size else { return Some([-1.; 4]) };
    // wl_fixed_t is signed 24.8.
    let valid = 1..=(i32::MAX as u32 >> 8);
    if !valid.contains(&size.width) || !valid.contains(&size.height) {
        return None;
    }
    Some([0., 0., size.width.into(), size.height.into()])
}

#[test]
fn buffer_crop_source() {
    let crop = |w, h| crop_source(Some(PhysicalSize::new(w, h)));
    assert_eq!(crop_source(None), Some([-1.; 4]));
    assert_eq!(crop(1920, 1080), Some([0., 0., 1920., 1080.]));
    assert_eq!(crop(0, 1), None);
    assert_eq!(crop(1, 0), None);
    assert!(crop(1, 0x7fffff).is_some());
    assert_eq!(crop(0x800000, 1), None);
    assert_eq!(crop(1, u32::MAX), None);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplicationName {
    pub(crate) general: String,
    pub(crate) instance: String,
}

/// Window attributes methods specific to Wayland.
#[derive(Debug, Default, Clone)]
pub struct WindowAttributesWayland {
    pub(crate) name: Option<ApplicationName>,
    pub(crate) activation_token: Option<ActivationToken>,
    pub(crate) prefer_csd: bool,
}

impl WindowAttributesWayland {
    /// Build window with the given name.
    ///
    /// The `general` name sets an application ID, which should match the `.desktop`
    /// file distributed with your program. The `instance` is a `no-op`.
    ///
    /// For details about application ID conventions, see the
    /// [Desktop Entry Spec](https://specifications.freedesktop.org/desktop-entry-spec/desktop-entry-spec-latest.html#desktop-file-id)
    #[inline]
    pub fn with_name(mut self, general: impl Into<String>, instance: impl Into<String>) -> Self {
        self.name = Some(ApplicationName { general: general.into(), instance: instance.into() });
        self
    }

    /// Sets an activation token to use when creating the window.
    ///
    /// The activation token allows the compositor to grant focus to the new window,
    /// overriding focus-stealing prevention. Obtain a token via
    /// [`Window::request_activation_token`].
    #[inline]
    pub fn with_activation_token(mut self, token: ActivationToken) -> Self {
        self.activation_token = Some(token);
        self
    }

    /// Builds the window with a given preference for client-side decorations.
    ///
    /// When set to `true`, the window will tell the compositor that it prefers
    /// client-side decorations, even if server-side decorations are available.
    /// When set to `false` (the default), the window will indicate a preference
    /// for server-side decorations.
    #[inline]
    pub fn with_prefer_csd(mut self, prefer_csd: bool) -> Self {
        self.prefer_csd = prefer_csd;
        self
    }
}

impl PlatformWindowAttributes for WindowAttributesWayland {
    fn box_clone(&self) -> Box<dyn PlatformWindowAttributes> {
        Box::from(self.clone())
    }
}

/// Get the WindowId out of the surface.
#[inline]
fn make_wid(surface: &WlSurface) -> WindowId {
    WindowId::from_raw(surface.id().as_ptr() as usize)
}

/// Create a `DataTransferId` for the given data device and serial.
///
/// It's currently unclear if this will result in the same ID when transferring to the same
/// application.
#[inline]
fn make_data_transfer_id(data_device_id: ObjectId, serial: u32) -> DataTransferId {
    const BUILD_HASHER: foldhash::fast::FixedState = foldhash::fast::FixedState::with_seed(0);

    DataTransferId::from_raw(BUILD_HASHER.hash_one((data_device_id, serial)) as i64)
}

/// The default routine does floor, but we need round on Wayland.
fn logical_to_physical_rounded(size: LogicalSize<u32>, scale_factor: f64) -> PhysicalSize<u32> {
    let width = size.width as f64 * scale_factor;
    let height = size.height as f64 * scale_factor;
    (width.round(), height.round()).into()
}

/// Converts an image buffer to a Wayland buffer (`wl_buffer`)
fn image_to_buffer(
    width: i32,
    height: i32,
    data: &[u8],
    format: Format,
    pool: &mut SlotPool,
) -> Result<Buffer, CreateBufferError> {
    let (buffer, canvas) = pool.create_buffer(width, height, 4 * width, format)?;

    let data_chunks = data.as_chunks::<4>();
    let canvas_chunks = canvas.as_chunks_mut::<4>();
    for (canvas_chunk, rgba) in canvas_chunks.0.iter_mut().zip(data_chunks.0.iter()) {
        // Alpha in buffer is premultiplied.
        let alpha = rgba[3] as f32 / 255.;
        let r = (rgba[0] as f32 * alpha) as u32;
        let g = (rgba[1] as f32 * alpha) as u32;
        let b = (rgba[2] as f32 * alpha) as u32;
        let color = ((rgba[3] as u32) << 24) + (r << 16) + (g << 8) + b;
        *canvas_chunk = color.to_le_bytes();
    }

    Ok(buffer)
}
