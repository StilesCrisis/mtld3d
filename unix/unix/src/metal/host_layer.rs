//! The layer a host-table build presents into: the `CAMetalLayer` the host application owns.
//!
//! The native build adds a metal subview to the `NSView` the application hands
//! over and follows its window and screen through `AppKit` (`macdrv`). A
//! host-table build (`cfg(native_host)`, `docs/NATIVE_HOST.md`) is for a host
//! whose window handles are its own: the host's `metal_layer` callback
//! (`mtld3d_core::native_host`) answers the layer behind a handle, and the
//! host owns everything about the window. This module replaces `macdrv`'s
//! attach, detach and re-pace, and registers its records in the same
//! attachment registry, so the presenter, the gamma path and device teardown
//! are the same code in both builds:
//!
//! - Each attach has an identity of its own, the address of a box holding
//!   the layer retain that attach took, which stands in for the view handle
//!   the API side keeps and keys the attachment record. Two devices on one
//!   window share the host's one layer (a game creates its next device
//!   before it releases the last, or probes with a second one), so the
//!   layer's address cannot name a record: each device retires its own
//!   record and gives back its own retain, whichever goes first. The gamma
//!   ramp is the layer's, and every record on it follows it.
//! - The layer is configured on the attaching thread, the device's API
//!   thread, inside an explicit transaction: device, pixel format, opacity,
//!   pacing and drawable size, never anything of a view or a window. The
//!   presenter then calls `nextDrawable` on its own thread and resizes the
//!   drawable to follow the layer's bounds. The host keeps the layer alive
//!   and in place for as long as a device presents into it.
//! - The layer reports SDR, a backing scale of 1, no panel and no occlusion:
//!   the display, the cursor and the window's visibility are the host's.
//! - Nothing runs on the main thread, so there is no main-thread hop for a
//!   caller to deadlock on.

use std::sync::Arc;

use log::info;
use mtld3d_shared::{
    MetalHandle, SetCursorOverlayParams,
    mtl::ClientSurfaceRequest,
    mtl_handle::{CAMetalLayerKind, MTLDeviceKind, NSViewKind},
};
use objc2::rc::Retained;
use objc2_quartz_core::{CAMetalLayer, CATransaction};

use super::{
    layer::{
        DRAWABLE_POOL_DEPTH, DisplayCaps, LayerAttachRequest, PresentPacing, ScreenPixels,
        apply_shared_settings, min_present_duration, pack_pacing, sync_drawable_size,
        unpack_pacing,
    },
    macdrv::attachment::{self, AttachFlags, AttachLatches, Attachment},
};
use crate::{
    LOG_TARGET,
    metal::handle::{IntoRetained, IntoRetainedLayer},
};

/// The process and its signal handlers are the host's.
pub const INSTALLS_CRASH_HANDLER: bool = false;

/// The refresh rate of the host's current display mode, its first; 60 with no host.
fn panel_hz() -> u32 {
    mtld3d_core::native_host::get()
        .and_then(|host| host.display_modes().first().map(|&(_, _, hz)| hz))
        .unwrap_or(60)
}

/// Attach the host's layer behind `request.hwnd` to the device, and register its record.
///
/// Returns the view handle (the attach's own box), the layer handle and the
/// display caps; `None` when there is no host, or the host has no layer for
/// the window, logged.
pub fn attach_metal_layer(
    device_handle: MetalHandle<MTLDeviceKind>,
    request: &LayerAttachRequest,
) -> Option<(
    MetalHandle<NSViewKind>,
    MetalHandle<CAMetalLayerKind>,
    DisplayCaps,
)> {
    if request.hwnd == 0 || device_handle.is_null() {
        return None;
    }
    let host = mtld3d_core::native_host::get()?;
    let window = usize::try_from(request.hwnd).expect("a 64-bit host addresses every window");
    let Some((raw_layer, _, _)) = host.metal_layer(window) else {
        log::error!(
            target: LOG_TARGET,
            "present: the host has no CAMetalLayer for window {:#x}",
            request.hwnd,
        );
        return None;
    };
    // SAFETY: the host's contract: `metal_layer` answers a live `CAMetalLayer`,
    // which it keeps alive while a device presents into it; the retain taken
    // here is this record's, given back in `retire_metal_view`.
    let layer = unsafe { Retained::retain(raw_layer.as_ptr().cast::<CAMetalLayer>()) }?;
    let device = device_handle.into_retained()?;
    mtld3d_shared::log_once_info!(
        target: LOG_TARGET,
        "present: color.space {:?} in a host-table build: the host's layer keeps its own \
         colorspace",
        request.color_space,
    );
    if request.hdr_enable {
        mtld3d_shared::log_once_info!(
            target: LOG_TARGET,
            "present: color.hdr.enable in a host-table build: the host's layer stays SDR",
        );
    }
    if request.software_cursor.resolve(false) {
        mtld3d_shared::log_once_info!(
            target: LOG_TARGET,
            "cursor: cursor.software in a host-table build: the host draws its own cursor",
        );
    }
    configure_layer(&layer, &device, request.pacing.vsync_requested);
    let layer_addr = Retained::as_ptr(&layer) as usize;
    let panel_hz = panel_hz();
    let min_duration = min_present_duration(f64::from(panel_hz), &request.pacing);
    let bounds = layer.bounds();
    let contents_scale = layer.contentsScale();
    // The retain taken above moves into the attach's own box, whose address
    // is the view handle and the record's key until `retire_metal_view`
    // gives the box, and the retain with it, back.
    let token = Box::into_raw(Box::new(layer)) as usize;
    let sink = |ptr: u64| usize::try_from(ptr).expect("PE wire pointer fits host address space");
    let att = attachment::register(
        token,
        layer_addr,
        &AttachLatches {
            hwnd: request.hwnd,
            flags: AttachFlags::empty(),
            color_space: request.color_space,
            pacing_bits: pack_pacing(&request.pacing),
            backing_scale: 1,
            backing_scale_sink: sink(request.backing_scale_sink_ptr),
            cursor_kick_sink: 0,
            client_surface_request_sink: 0,
            screen_sizes_sink: 0,
            present_stats_sink: sink(request.present_stats_sink_ptr),
            client_surface: 0,
        },
    );
    att.set_min_present_duration(min_duration);
    att.set_refresh_period(1.0 / f64::from(panel_hz));
    att.set_display_synced(request.pacing.vsync_requested);
    // The display's own rate and kind when the host names them, else the
    // first mode's whole rate on a fixed display: the present clock thins its
    // ticks to that rate and paces its frames to its refreshes.
    let (display_micro_hz, adaptive) = host
        .display_rate(request.hwnd)
        .unwrap_or_else(|| (panel_hz.saturating_mul(1_000_000), false));
    att.set_display_rate(display_micro_hz);
    #[cfg(feature = "presentation-pacer")]
    att.presentation_pacer().set_adaptive(adaptive);
    att.set_clock_rate(request.clock_micro_hz);
    attachment::publish_backing_scale(&att, 1);
    info!(
        target: LOG_TARGET,
        "present: host layer {layer_addr:#x} of window {:#x} attached as {token:#x}: guest \
         {}x{}, layer {:.0}x{:.0}pt @{contents_scale:.2}x, minimum present duration \
         {min_duration:.5}s ({panel_hz} Hz)",
        request.hwnd,
        request.width,
        request.height,
        bounds.size.width,
        bounds.size.height,
    );
    // SAFETY: `token` is the box that owns this attach's layer retain.
    let view_handle = unsafe { MetalHandle::<NSViewKind>::new(token as u64) };
    // SAFETY: the layer that box keeps retained until the view is retired.
    let layer_handle = unsafe { MetalHandle::<CAMetalLayerKind>::new(layer_addr as u64) };
    Some((
        view_handle,
        layer_handle,
        DisplayCaps {
            backing_scale: 1,
            software_cursor_active: false,
            panel: None,
            backing: None,
        },
    ))
}

/// Retire the record `view_handle` names, at device teardown or a retargeting `Reset`.
///
/// The layer's gamma table goes with the last record on the layer: another
/// device presenting into it keeps the ramp it set.
pub fn detach_metal_layer(view_handle: MetalHandle<NSViewKind>) -> Option<Arc<Attachment>> {
    let addr = usize::try_from(view_handle.raw()).expect("a 64-bit host addresses every view");
    let att = attachment::unregister(addr)?;
    if attachment::find_by_layer(att.layer()).is_none() {
        super::gamma::detach(&att);
    }
    Some(att)
}

/// Give back the layer retain this view's attach took; the host keeps the layer itself.
pub fn retire_metal_view(view_handle: MetalHandle<NSViewKind>, _record: Option<&Attachment>) {
    if view_handle.is_null() {
        return;
    }
    let token = usize::try_from(view_handle.raw()).expect("a 64-bit host addresses every view");
    // SAFETY: the view handle is the box `attach_metal_layer` handed out,
    // retired once by the device that holds it; dropping it gives back the
    // retain that attach took.
    drop(unsafe { Box::from_raw(token as *mut Retained<CAMetalLayer>) });
}

/// A host has no client surface to show; marks the device as having drawn.
pub fn present_client_surface(
    view_handle: MetalHandle<NSViewKind>,
    _reasons: ClientSurfaceRequest,
) {
    let addr = usize::try_from(view_handle.raw()).expect("a 64-bit host addresses every layer");
    if let Some(att) = attachment::find(addr) {
        att.note_frame_submitted();
    }
}

/// Apply a `Reset`'s new present pacing to the layer's record.
///
/// `clock_micro_hz` is the present clock's new rate, `0` for none.
pub fn set_display_sync_enabled(
    layer_handle: MetalHandle<CAMetalLayerKind>,
    pacing: &PresentPacing,
    clock_micro_hz: u32,
) {
    let addr = usize::try_from(layer_handle.raw()).expect("a 64-bit host addresses every layer");
    let Some(att) = attachment::find_by_layer(addr) else {
        mtld3d_shared::log_once_warn!(
            target: LOG_TARGET,
            "present: SetDisplaySyncEnabled for layer {addr:#x} with no attachment record; the \
             present throttle is unchanged",
        );
        return;
    };
    att.set_pacing_bits(pack_pacing(pacing));
    att.set_clock_rate(clock_micro_hz);
    // The host keeps the layer alive while a device presents into it, and
    // the device resetting is one.
    if let Some(layer) = IntoRetainedLayer::into_retained(layer_handle) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        set_layer_display_sync(&layer, pacing.vsync_requested);
        CATransaction::commit();
    }
    att.set_display_synced(pacing.vsync_requested);
    info!(
        target: LOG_TARGET,
        "present: layer {addr:#x} re-paced (vsync {}, maxFps {})",
        if pacing.vsync_requested { "on" } else { "off" },
        pacing.max_fps,
    );
    if att.request_refresh() {
        refresh_attachment(&att);
    }
}

/// Have the host layer show each drawable on a display refresh when the guest asked for vsync.
///
/// The host owns its window and nothing composites it behind the layer's
/// back, so a vsync'd present goes out on a refresh, as on Windows: every
/// frame is on screen for whole refreshes. With no frame cap such a present
/// carries no minimum duration ([`Attachment::display_paces_presents`]): one
/// of exactly a refresh period lost a refresh whenever a frame's earliest
/// allowed time landed just past a refresh. With vsync off (an
/// `IMMEDIATE` interval) a drawable goes out as soon as it is ready. The
/// other builds keep display sync off and paces by the duration alone. Call
/// inside a transaction.
fn set_layer_display_sync(layer: &CAMetalLayer, display_sync: bool) {
    layer.setDisplaySyncEnabled(display_sync);
}

/// The cursor is the host's: no overlay is drawn, and the request is refused.
pub fn set_cursor_overlay(_params: &SetCursorOverlayParams, _pixels: Option<&[u8]>) -> bool {
    mtld3d_shared::log_once_info!(
        target: LOG_TARGET,
        "cursor: a host-table build's host draws its own cursor; the software cursor overlay \
         is off",
    );
    false
}

/// The display reconciliation of a host layer, against the host's first display mode.
///
/// The host owns the window and its screen, so the display-derived state is
/// what a layer with no screen has: SDR at headroom 1, never occluded, a
/// backing scale of 1. What a `Reset` changed is the pacing, so the throttle
/// is derived again from the pacing the record now holds. It touches no
/// `AppKit` object, so it runs on the calling thread.
fn refresh_attachment(att: &Arc<Attachment>) {
    att.end_headroom_refresh();
    att.set_hdr_active(false);
    att.set_window_occluded(false);
    att.set_headroom(1.0);
    att.set_backing_scale(1);
    let pacing = unpack_pacing(att.pacing_bits());
    let panel_hz = panel_hz();
    att.set_min_present_duration(min_present_duration(f64::from(panel_hz), &pacing));
    att.set_refresh_period(1.0 / f64::from(panel_hz));
}

/// Configure a host layer for the device, in an explicit transaction on the calling thread.
///
/// `display_sync` is the guest's vsync request; see [`set_layer_display_sync`].
fn configure_layer(
    layer: &CAMetalLayer,
    device: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>,
    display_sync: bool,
) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    layer.setDevice(Some(device));
    layer.setPixelFormat(objc2_metal::MTLPixelFormat::BGRA8Unorm);
    apply_shared_settings(layer);
    set_layer_display_sync(layer, display_sync);
    layer.setMaximumDrawableCount(DRAWABLE_POOL_DEPTH);
    let no_screen = ScreenPixels {
        panel: None,
        frame: None,
    };
    let _ = sync_drawable_size(layer, &no_screen, None);
    crate::hud_state::show_row(layer);
    CATransaction::commit();
}
