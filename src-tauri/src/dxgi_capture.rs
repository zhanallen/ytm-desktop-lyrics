/**
 * DXGI Desktop Duplication Module (dxgi_capture.rs)
 * High-performance hardware desktop capture using DirectX Graphics Infrastructure (DXGI 1.2+).
 * Multi-GPU / Multi-Monitor Session Pool with dynamic spatial routing,
 * dirty-rectangle spatial filtering, 0.5x stride downsampling,
 * and frame acquisition that either polls or blocks until the watched rect changes.
 */

use std::sync::Mutex;
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
};
use crate::GLOBAL_PERSISTENT_BUFFER;

/**
 * Reads the frame's change list (move rects, then dirty rects) and reports whether any of it overlaps the
 * given output-local rect. Returns None if the list cannot be read.
 *
 * The buffer is sized from `TotalMetadataBufferSize`. Asking DXGI for the required size with an empty
 * buffer did not work here: it reported zero rects even when the frame had some, so every frame was
 * treated as touching the rect and was read back for nothing.
 */
fn frame_touches_rect(
    dupl: &IDXGIOutputDuplication,
    metadata_bytes: u32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<bool> {
    let overlaps = |r: &RECT| r.left < right && r.right > left && r.top < bottom && r.bottom > top;

    // u32 storage keeps the buffer aligned for RECT and DXGI_OUTDUPL_MOVE_RECT (both made of 32-bit fields).
    const _: () = assert!(
        std::mem::align_of::<RECT>() <= std::mem::align_of::<u32>()
            && std::mem::align_of::<DXGI_OUTDUPL_MOVE_RECT>() <= std::mem::align_of::<u32>()
    );
    let mut buf = vec![0u32; (metadata_bytes as usize).div_ceil(4)];

    let mut move_bytes: u32 = 0;
    unsafe {
        dupl.GetFrameMoveRects(
            metadata_bytes,
            buf.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT,
            &mut move_bytes,
        )
        .ok()?;
    }
    // Counts are clamped to the buffer so the slices below stay in bounds whatever DXGI reports.
    let buf_bytes = buf.len() * 4;
    let move_count = (move_bytes as usize).min(buf_bytes) / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
    let moves = unsafe {
        std::slice::from_raw_parts(buf.as_ptr() as *const DXGI_OUTDUPL_MOVE_RECT, move_count)
    };
    // A move changes its destination; the area it left behind is reported as a dirty rect.
    if moves.iter().any(|m| overlaps(&m.DestinationRect)) {
        return Some(true);
    }

    let mut dirty_bytes: u32 = 0;
    unsafe {
        dupl.GetFrameDirtyRects(metadata_bytes, buf.as_mut_ptr() as *mut RECT, &mut dirty_bytes)
            .ok()?;
    }
    let dirty_count = (dirty_bytes as usize).min(buf_bytes) / std::mem::size_of::<RECT>();
    let dirty = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const RECT, dirty_count) };
    Some(dirty.iter().any(overlaps))
}

/// Pause after a desktop frame that did not touch the watched rect, before waiting for the next one.
const UNRELATED_FRAME_PAUSE: std::time::Duration = std::time::Duration::from_millis(33);

/** Result of DXGI Desktop Capture Attempt */
pub enum DxgiCaptureResult {
    /// Nothing to deliver: no desktop update touched the watched rect, the pixels read back are identical to
    /// the last delivered frame, or (zero-wait polls only) another capture was in progress.
    Unchanged,
    /// Frame pixels successfully captured and cloned out while holding the scratch buffer lock.
    Captured(Vec<u8>),
    /// Window is outside the primary DXGI Output bounds (e.g. on secondary monitor or spanning monitors).
    /// Triggers GDI fallback without destroying the D3D11 device or triggering cooldown.
    OutOfBounds,
    /// Hardware error / Access lost / Unsupported -> triggers GDI CreateDIBSection fallback
    Failed,
}

/**
 * RAII Guard ensuring ReleaseFrame() is guaranteed to execute on every exit branch,
 * preventing desktop duplication starvation or GPU frame locks.
 */
struct FrameGuard(IDXGIOutputDuplication, bool);

impl FrameGuard {
    fn new(dupl: &IDXGIOutputDuplication) -> Self {
        Self(dupl.clone(), true)
    }

    fn release(mut self) {
        if self.1 {
            unsafe {
                let _ = self.0.ReleaseFrame();
            }
            self.1 = false;
        }
    }
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        if self.1 {
            unsafe {
                let _ = self.0.ReleaseFrame();
            }
            self.1 = false;
        }
    }
}

/**
 * RAII Guard ensuring Unmap() is guaranteed to execute on every exit branch,
 * preventing staging texture locks.
 */
struct TextureMapGuard<'a> {
    context: &'a ID3D11DeviceContext,
    resource: &'a ID3D11Texture2D,
    subresource: u32,
    active: bool,
}

impl<'a> TextureMapGuard<'a> {
    fn new(context: &'a ID3D11DeviceContext, resource: &'a ID3D11Texture2D, subresource: u32) -> Self {
        Self {
            context,
            resource,
            subresource,
            active: true,
        }
    }
}

impl<'a> Drop for TextureMapGuard<'a> {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                self.context.Unmap(self.resource, self.subresource);
            }
            self.active = false;
        }
    }
}

/**
 * Dedicated DXGI Desktop Duplication Session for a specific monitor output on a specific GPU adapter.
 */
#[allow(dead_code)]
pub struct DxgiOutputSession {
    pub adapter_name: String,
    pub output_name: String,
    pub desktop_rect: RECT,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub dupl: IDXGIOutputDuplication,
    pub staging_tex: Option<ID3D11Texture2D>,
    pub staging_w: u32,
    pub staging_h: u32,
}

impl DxgiOutputSession {
    pub fn ensure_staging_texture(
        &mut self,
        width: u32,
        height: u32,
    ) -> windows::core::Result<&ID3D11Texture2D> {
        if self.staging_tex.is_none() || self.staging_w < width || self.staging_h < height {
            let alloc_w = (((width + 63) / 64) * 64).max(self.staging_w).max(448);
            let alloc_h = (((height + 63) / 64) * 64).max(self.staging_h).max(320);

            let desc = D3D11_TEXTURE2D_DESC {
                Width: alloc_w,
                Height: alloc_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };

            let mut tex = None;
            unsafe {
                self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            }
            self.staging_tex = tex;
            self.staging_w = alloc_w;
            self.staging_h = alloc_h;
        }
        Ok(self.staging_tex.as_ref().unwrap())
    }
}

/**
 * Identity of the last frame actually delivered by the DXGI path: capture geometry plus a hash of the
 * pixel payload. Used to suppress frames whose content did not change (see `capture_frame`).
 */
#[derive(Clone, Copy, PartialEq, Eq)]
struct DxgiFrameKey {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    tex_w: u16,
    tex_h: u16,
    content_hash: u64,
}

/**
 * Multi-Monitor, Multi-GPU DXGI Desktop Duplication Engine.
 * Manages an array of DxgiOutputSessions and routes captures dynamically based on window coordinates.
 */
pub struct DxgiCapture {
    sessions: Vec<DxgiOutputSession>,
    /// Last frame returned as `Captured`; `None` forces the next capture through (e.g. on forced refresh).
    last_frame: Option<DxgiFrameKey>,
}

/**
 * 64-bit FNV-1a-style hash over the whole pixel payload, consumed 8 bytes at a time.
 * Every step is a bijection of the running state, so any single changed word always changes the result;
 * this lets a full-frame comparison stay cheap (~0.1 ms for a 735 KB frame) without sampling gaps.
 */
pub(crate) fn frame_content_hash(bytes: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().unwrap_or([0u8; 8]));
        hash = (hash ^ word).wrapping_mul(FNV_PRIME);
    }
    for &byte in chunks.remainder() {
        hash = (hash ^ byte as u64).wrapping_mul(FNV_PRIME);
    }
    hash
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn downsample_row_avx2(src: *const u32, dst: *mut u32, dst_count: usize) {
    use std::arch::x86_64::*;
    let mut i = 0;
    while i + 8 <= dst_count {
        let v0 = _mm256_loadu_si256(src.add(i * 2) as *const __m256i);
        let v1 = _mm256_loadu_si256(src.add(i * 2 + 8) as *const __m256i);
        let idx = _mm256_setr_epi32(0, 2, 4, 6, 0, 2, 4, 6);
        let p0 = _mm256_permutevar8x32_epi32(v0, idx);
        let p1 = _mm256_permutevar8x32_epi32(v1, idx);
        let res = _mm256_permute2x128_si256(p0, p1, 0x20);
        _mm256_storeu_si256(dst.add(i) as *mut __m256i, res);
        i += 8;
    }
    while i < dst_count {
        *dst.add(i) = *src.add(i * 2);
        i += 1;
    }
}

impl DxgiCapture {
    pub fn new() -> windows::core::Result<Self> {
        let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>()? };
        let mut sessions = Vec::new();

        let mut a_idx = 0;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(a_idx) } {
            let desc = unsafe { adapter.GetDesc1()? };
            let adapter_name = String::from_utf16_lossy(&desc.Description)
                .trim_matches(char::from(0))
                .to_string();

            let mut o_idx = 0;
            while let Ok(output) = unsafe { adapter.EnumOutputs(o_idx) } {
                let out_desc = unsafe { output.GetDesc()? };
                if out_desc.AttachedToDesktop.0 != 0 {
                    let output_name = String::from_utf16_lossy(&out_desc.DeviceName)
                        .trim_matches(char::from(0))
                        .to_string();

                    // Create D3D11 device specifically on this adapter for hardware output duplication
                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    let mut feature_level = D3D_FEATURE_LEVEL_11_0;

                    let hr = unsafe {
                        D3D11CreateDevice(
                            &adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            HMODULE(core::ptr::null_mut()),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            Some(&[
                                D3D_FEATURE_LEVEL_11_0,
                                D3D_FEATURE_LEVEL_10_1,
                                D3D_FEATURE_LEVEL_10_0,
                            ]),
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            Some(&mut feature_level),
                            Some(&mut context),
                        )
                    };

                    if let (Ok(()), Some(dev), Some(ctx)) = (hr, device, context) {
                        if let Ok(output1) = output.cast::<IDXGIOutput1>() {
                            if let Ok(dupl) = unsafe { output1.DuplicateOutput(&dev) } {
                                sessions.push(DxgiOutputSession {
                                    adapter_name: adapter_name.clone(),
                                    output_name,
                                    desktop_rect: out_desc.DesktopCoordinates,
                                    device: dev,
                                    context: ctx,
                                    dupl,
                                    staging_tex: None,
                                    staging_w: 0,
                                    staging_h: 0,
                                });
                            }
                        }
                    }
                }
                o_idx += 1;
            }
            a_idx += 1;
        }

        if sessions.is_empty() {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1)));
        }

        Ok(Self { sessions, last_frame: None })
    }

    /// Captures the watched rect if the desktop changed there.
    ///
    /// `wait` is how long to block for a relevant desktop update when none is pending. With a zero wait this
    /// is a plain poll. With a non-zero wait the call returns as soon as DWM presents a frame that touches
    /// the rect, so the caller does not have to poll on a timer and pay up to one poll period of latency.
    pub fn capture_frame(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        wait: std::time::Duration,
    ) -> DxgiCaptureResult {
        if width <= 0 || height <= 0 {
            return DxgiCaptureResult::Failed;
        }

        let cx = x + width / 2;
        let cy = y + height / 2;

        // 1. Spatial Routing: Find output session whose desktop rect contains window center
        let session = match self.sessions.iter_mut().find(|s| {
            cx >= s.desktop_rect.left
                && cx < s.desktop_rect.right
                && cy >= s.desktop_rect.top
                && cy < s.desktop_rect.bottom
        }) {
            Some(s) => s,
            None => return DxgiCaptureResult::OutOfBounds,
        };

        let padding = 64i32;
        let win_l = x - padding;
        let win_t = y - padding;
        let win_r = x + width + padding;
        let win_b = y + height + padding;

        // 2. Multi-Monitor Bounds Check:
        // If window extends outside this monitor's bounds, delegate seamlessly to GDI
        if win_l < session.desktop_rect.left
            || win_r > session.desktop_rect.right
            || win_t < session.desktop_rect.top
            || win_b > session.desktop_rect.bottom
        {
            return DxgiCaptureResult::OutOfBounds;
        }

        // 3. Local coordinate transformation:
        // DXGI output surface is 0-indexed relative to desktop_rect.left and desktop_rect.top
        let local_l = (win_l - session.desktop_rect.left) as u32;
        let local_t = (win_t - session.desktop_rect.top) as u32;
        let local_r = (win_r - session.desktop_rect.left) as u32;
        let local_b = (win_b - session.desktop_rect.top) as u32;

        // 4. Acquire the next desktop frame that touches the watched rect.
        // Frames that only changed other parts of the screen (or only moved the mouse pointer) are released
        // and the wait continues until `deadline`. DXGI accumulates dirty rects per acquired frame, so
        // checking every frame here does not miss an update inside this caller's rect. (A caller polling a
        // different rect could release a frame this one needed; the capture command covers that by
        // requesting a forced refresh, see GLASS_FORCE_REFRESH.)
        let deadline = std::time::Instant::now() + wait;
        let (guard, desktop_resource) = loop {
            let remaining_ms = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis()
                // u32::MAX means "wait forever" to DXGI, so stay below it.
                .min((u32::MAX - 1) as u128) as u32;

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource: Option<IDXGIResource> = None;
            let acquire_res = unsafe {
                session
                    .dupl
                    .AcquireNextFrame(remaining_ms, &mut frame_info, &mut desktop_resource)
            };

            match acquire_res {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return DxgiCaptureResult::Unchanged;
                }
                Err(_) => {
                    return DxgiCaptureResult::Failed;
                }
            }

            let guard = FrameGuard::new(&session.dupl);

            // 5. Decide whether this frame changed anything inside the watched rect (output-local space).
            let relevant = if frame_info.LastPresentTime == 0 {
                // No new desktop image: a pointer-only update.
                false
            } else if frame_info.TotalMetadataBufferSize == 0 {
                // Image updated but no change list: assume it may touch the rect.
                true
            } else {
                // If the change list cannot be read, capture anyway rather than risk missing an update.
                frame_touches_rect(
                    &session.dupl,
                    frame_info.TotalMetadataBufferSize,
                    local_l as i32,
                    local_t as i32,
                    local_r as i32,
                    local_b as i32,
                )
                .unwrap_or(true)
            };

            if relevant {
                break (guard, desktop_resource);
            }

            // Release the acquired IDXGIResource before calling ReleaseFrame() per DXGI Desktop Duplication rules.
            drop(desktop_resource);
            guard.release();
            let now = std::time::Instant::now();
            if now >= deadline {
                return DxgiCaptureResult::Unchanged;
            }
            // Something else on screen is updating (video, scrolling, a moving pointer). Waking for every
            // such frame cost ~3% of a core at 60 fps, so pause briefly before looking again (measured
            // ~40 wakeups/s in deep idle, CPU not measurable). Updates that arrive meanwhile are
            // accumulated by DXGI, so a change inside the rect is still seen, at most this much later.
            std::thread::sleep(UNRELATED_FRAME_PAUSE.min(deadline - now));
        };

        // 6. Copy window subresource region
        let res = match desktop_resource {
            Some(r) => r,
            None => {
                guard.release();
                return DxgiCaptureResult::Unchanged;
            }
        };

        let desktop_tex: ID3D11Texture2D = match res.cast() {
            Ok(t) => t,
            Err(_) => {
                drop(res);
                guard.release();
                return DxgiCaptureResult::Failed;
            }
        };

        let clamped_w = width.min(7680);
        let clamped_h = height.min(4320);
        let cap_w = (clamped_w + padding * 2) as u32;
        let cap_h = (clamped_h + padding * 2) as u32;

        if session.ensure_staging_texture(cap_w, cap_h).is_err() {
            drop(desktop_tex);
            drop(res);
            guard.release();
            return DxgiCaptureResult::Failed;
        }

        let src_box = D3D11_BOX {
            left: local_l,
            top: local_t,
            front: 0,
            right: local_r,
            bottom: local_b,
            back: 1,
        };

        unsafe {
            session.context.CopySubresourceRegion(
                session.staging_tex.as_ref().unwrap(),
                0,
                0,
                0,
                0,
                &desktop_tex,
                0,
                Some(&src_box as *const _),
            );
        }

        // 7. Map staging texture to CPU memory and extract 0.5x stride downsampled pixels
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let map_res = unsafe {
            session.context.Map(
                session.staging_tex.as_ref().unwrap(),
                0,
                D3D11_MAP_READ,
                0,
                Some(&mut mapped),
            )
        };

        if map_res.is_err() {
            drop(desktop_tex);
            drop(res);
            guard.release();
            return DxgiCaptureResult::Failed;
        }

        let map_guard = TextureMapGuard::new(&session.context, session.staging_tex.as_ref().unwrap(), 0);

        let is_native = crate::IS_NATIVE_CAPTURE_QUALITY.load(std::sync::atomic::Ordering::SeqCst);
        let (tex_w, tex_h, total_len) = if is_native {
            let tw = cap_w as usize;
            let th = cap_h as usize;
            (tw as u16, th as u16, 32usize + tw * th * 4)
        } else {
            let down_w = (((clamped_w + padding * 2) + 1) / 2) as usize;
            let down_h = (((clamped_h + padding * 2) + 1) / 2) as usize;
            (down_w as u16, down_h as u16, 32usize + down_w * down_h * 4)
        };

        // Copies pixels into the shared scratch buffer, dedupes against the previous frame, and clones
        // out owned bytes while still holding the lock so a concurrent capture cannot overwrite the payload.
        let outcome = if let Ok(mut buf) = GLOBAL_PERSISTENT_BUFFER.lock() {
            if buf.len() < total_len {
                buf.resize(total_len, 0);
            }

            // 32-byte header matching frontend LiquidGlassCanvas DataView specification
            let w_bytes = (clamped_w as u32).to_le_bytes();
            let h_bytes = (clamped_h as u32).to_le_bytes();
            let x_bytes = x.to_le_bytes();
            let y_bytes = y.to_le_bytes();
            let pad_bytes = (padding as u32).to_le_bytes();
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            let ts_bytes = now_ms.to_le_bytes();
            let tex_w_bytes = tex_w.to_le_bytes();
            let tex_h_bytes = tex_h.to_le_bytes();

            buf[0..4].copy_from_slice(&w_bytes);
            buf[4..8].copy_from_slice(&h_bytes);
            buf[8..12].copy_from_slice(&x_bytes);
            buf[12..16].copy_from_slice(&y_bytes);
            buf[16..20].copy_from_slice(&pad_bytes);
            buf[20..28].copy_from_slice(&ts_bytes);
            buf[28..30].copy_from_slice(&tex_w_bytes);
            buf[30..32].copy_from_slice(&tex_h_bytes);

            let src_ptr = mapped.pData as *const u8;
            let row_pitch = mapped.RowPitch as usize;

            let copied_ok = if is_native {
                let tw = tex_w as usize;
                let th = tex_h as usize;
                if th > session.staging_h as usize || tw * 4 > row_pitch {
                    false
                } else {
                    let dst_ptr = buf[32..total_len].as_mut_ptr();
                    let row_bytes = tw * 4;
                    unsafe {
                        for r in 0..th {
                            let src_row = src_ptr.add(r * row_pitch);
                            let dst_row = dst_ptr.add(r * row_bytes);
                            std::ptr::copy_nonoverlapping(src_row, dst_row, row_bytes);
                        }
                    }
                    true
                }
            } else {
                let down_w = tex_w as usize;
                let down_h = tex_h as usize;
                if (down_h * 2) > session.staging_h as usize || (down_w * 2) * 4 > row_pitch {
                    false
                } else {
                    let dst_ptr = buf[32..total_len].as_mut_ptr() as *mut u32;

                    #[cfg(target_arch = "x86_64")]
                    let has_avx2 = is_x86_feature_detected!("avx2");
                    #[cfg(not(target_arch = "x86_64"))]
                    let has_avx2 = false;

                    unsafe {
                        for r in 0..down_h {
                            let src_row = src_ptr.add(r * 2 * row_pitch) as *const u32;
                            let dst_row = dst_ptr.add(r * down_w);
                            #[cfg(target_arch = "x86_64")]
                            if has_avx2 {
                                downsample_row_avx2(src_row, dst_row, down_w);
                                continue;
                            }
                            for c in 0..down_w {
                                *dst_row.add(c) = *src_row.add(c * 2);
                            }
                        }
                    }
                    true
                }
            };

            if !copied_ok {
                DxgiCaptureResult::Failed
            } else {
                // Content dedupe: the widget's own WebGL redraw makes DWM report its area as dirty, even though the
                // window itself is excluded from capture (WDA_EXCLUDEFROMCAPTURE). Without this check every pushed
                // frame triggers a redraw, which triggers another "dirty" capture: a self-sustaining ~28 FPS loop on a
                // fully static desktop (measured ~50% of one core). Identical pixels at identical geometry are
                // therefore reported as Unchanged so nothing is sent and the loop never starts.
                let content_hash = frame_content_hash(&buf[32..total_len]);
                let key = DxgiFrameKey {
                    x,
                    y,
                    width: clamped_w,
                    height: clamped_h,
                    tex_w,
                    tex_h,
                    content_hash,
                };
                if FORGET_LAST_FRAME.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    self.last_frame = None;
                }
                if self.last_frame == Some(key) {
                    DxgiCaptureResult::Unchanged
                } else {
                    self.last_frame = Some(key);
                    DxgiCaptureResult::Captured(buf[0..total_len].to_vec())
                }
            }
        } else {
            DxgiCaptureResult::Failed
        };

        // Release mapped texture and acquired desktop resource before ReleaseFrame() on every path.
        drop(map_guard);
        drop(desktop_tex);
        drop(res);
        guard.release();

        outcome
    }
}

static DXGI_CAPTURE: Mutex<Option<DxgiCapture>> = Mutex::new(None);
/// Set by `forget_last_dxgi_frame`; the next capture that reaches the content dedupe skips it once.
static FORGET_LAST_FRAME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAST_DXGI_FAIL: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const DXGI_FAIL_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(2);

/**
 * Attempts DXGI Desktop Duplication capture with dynamic multi-monitor routing.
 * Automatically handles initialization, error reset, and RAII cleanup.
 * Includes a 2-second cooldown latch upon failure to prevent churn.
 */
pub fn capture_dxgi(x: i32, y: i32, width: i32, height: i32, wait: std::time::Duration) -> DxgiCaptureResult {
    if width <= 0 || height <= 0 {
        return DxgiCaptureResult::Failed;
    }

    let mut guard = if wait.is_zero() {
        // A poll must never queue behind the glass push thread, which holds this lock while it blocks
        // waiting for the next desktop frame (up to 100 ms, back to back on a static desktop). Pollers can
        // be on the UI thread (the capture command after a drag), so a busy lock is reported as "no
        // change": the push thread is already watching the desktop, and a forced caller falls back to GDI.
        match DXGI_CAPTURE.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => return DxgiCaptureResult::Unchanged,
            Err(std::sync::TryLockError::Poisoned(_)) => return DxgiCaptureResult::Failed,
        }
    } else {
        match DXGI_CAPTURE.lock() {
            Ok(g) => g,
            Err(_) => return DxgiCaptureResult::Failed,
        }
    };

    if guard.is_none() {
        // Cooldown latch: do not retry within DXGI_FAIL_COOLDOWN of the last failure
        if let Ok(mut fail_guard) = LAST_DXGI_FAIL.lock() {
            if let Some(last_time) = *fail_guard {
                if last_time.elapsed() < DXGI_FAIL_COOLDOWN {
                    return DxgiCaptureResult::Failed;
                }
            }

            match DxgiCapture::new() {
                Ok(cap) => {
                    *fail_guard = None;
                    *guard = Some(cap);
                }
                Err(_) => {
                    *fail_guard = Some(std::time::Instant::now());
                    return DxgiCaptureResult::Failed;
                }
            }
        } else {
            return DxgiCaptureResult::Failed;
        }
    }

    let capture = guard.as_mut().unwrap();
    match capture.capture_frame(x, y, width, height, wait) {
        DxgiCaptureResult::Failed => {
            *guard = None;
            if let Ok(mut fail_guard) = LAST_DXGI_FAIL.lock() {
                *fail_guard = Some(std::time::Instant::now());
            }
            DxgiCaptureResult::Failed
        }
        DxgiCaptureResult::OutOfBounds => DxgiCaptureResult::OutOfBounds,
        res => res,
    }
}

/**
 * Clears the DXGI content-dedupe state so the next DXGI capture is delivered even if unchanged.
 * Called on forced refreshes (new glass connection, window moved) where the frontend needs a frame.
 */
pub fn forget_last_dxgi_frame() {
    // A flag rather than taking DXGI_CAPTURE: the push thread may hold that lock for a whole blocking wait,
    // and the request must also reach a capture that is already waiting. It is applied at the dedupe check.
    FORGET_LAST_FRAME.store(true, std::sync::atomic::Ordering::Release);
}

/**
 * Disarms a pending forced DXGI dedupe bypass after an alternate path (such as forced GDI fallback)
 * already delivered the frame, avoiding one redundant DXGI push on the next redraw.
 */
pub fn clear_forget_last_dxgi_frame() {
    FORGET_LAST_FRAME.store(false, std::sync::atomic::Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards the dedupe in `capture_frame`: identical payloads must hash equal and any single
    /// changed byte (including in the non-8-byte tail) must change the hash.
    #[test]
    fn frame_content_hash_detects_any_single_byte_change() {
        let base = vec![0x5au8; 4 * 1000 + 3];
        assert_eq!(frame_content_hash(&base), frame_content_hash(&base.clone()));
        for idx in [0usize, 7, 8, 2001, 3999, base.len() - 1] {
            let mut changed = base.clone();
            changed[idx] ^= 0x80;
            assert_ne!(frame_content_hash(&base), frame_content_hash(&changed), "byte {idx}");
        }
    }

    #[test]
    fn test_dxgi_runtime() {
        println!("\n--- Starting DXGI Multi-Output Duplication Runtime Test ---");

        // Diagnostic: Enumerate all DXGI adapters and outputs
        if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
            let mut i = 0;
            while let Ok(adapter) = unsafe { factory.EnumAdapters1(i) } {
                if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                    let name = String::from_utf16_lossy(&desc.Description);
                    println!("Adapter {}: {}", i, name.trim_matches(char::from(0)));

                    let mut j = 0;
                    while let Ok(output) = unsafe { adapter.EnumOutputs(j) } {
                        if let Ok(out_desc) = unsafe { output.GetDesc() } {
                            let out_name = String::from_utf16_lossy(&out_desc.DeviceName);
                            println!(
                                "  Output {}: {}, Attached: {}, Desktop: [{}, {}, {}, {}]",
                                j,
                                out_name.trim_matches(char::from(0)),
                                out_desc.AttachedToDesktop.0,
                                out_desc.DesktopCoordinates.left,
                                out_desc.DesktopCoordinates.top,
                                out_desc.DesktopCoordinates.right,
                                out_desc.DesktopCoordinates.bottom
                            );

                            let mut dev: Option<ID3D11Device> = None;
                            let mut ctx: Option<ID3D11DeviceContext> = None;
                            let mut fl = D3D_FEATURE_LEVEL_11_0;
                            let hr = unsafe {
                                D3D11CreateDevice(
                                    &adapter,
                                    D3D_DRIVER_TYPE_UNKNOWN,
                                    HMODULE(core::ptr::null_mut()),
                                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                    Some(&[D3D_FEATURE_LEVEL_11_0]),
                                    D3D11_SDK_VERSION,
                                    Some(&mut dev),
                                    Some(&mut fl),
                                    Some(&mut ctx),
                                )
                            };
                            println!("    D3D11CreateDevice on adapter {}: {:?}", i, hr);
                            if let (Ok(()), Some(d)) = (hr, dev) {
                                if let Ok(output1) = output.cast::<IDXGIOutput1>() {
                                    let dup_res = unsafe { output1.DuplicateOutput(&d) };
                                    println!("    DuplicateOutput on adapter {} output {}: {:?}", i, j, dup_res.is_ok());
                                    if let Err(e) = dup_res {
                                        println!("      Error: {:?} (0x{:08X})", e, e.code().0 as u32);
                                    }
                                }
                            }
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
        }

        println!("\nCalling capture_dxgi 10 times:");
        for i in 1..=10 {
            let res = capture_dxgi(100, 100, 400, 300, std::time::Duration::ZERO);
            match res {
                DxgiCaptureResult::Unchanged => {
                    println!("[Iteration {:02}] Result: Unchanged (Dirty rects skipped / 0% overhead)", i);
                }
                DxgiCaptureResult::Captured(bytes) => {
                    println!("[Iteration {:02}] Result: Captured({} bytes)", i, bytes.len());
                }
                DxgiCaptureResult::OutOfBounds => {
                    println!("[Iteration {:02}] Result: OutOfBounds (Window outside primary monitor)", i);
                }
                DxgiCaptureResult::Failed => {
                    println!("[Iteration {:02}] Result: Failed (Hardware error or access lost)", i);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        println!("\nTesting GDI DIBSection fallback with 64-bit sampling hash:");
        let gdi_res1 = crate::capture_desktop_background_gdi_native(100, 100, 400, 300, false);
        match gdi_res1 {
            crate::GdiCaptureResult::Captured(bytes) => {
                println!("  Call 1 (initial capture): Captured {} bytes", bytes.len());
                assert!(!bytes.is_empty());

                let gdi_res2 = crate::capture_desktop_background_gdi_native(100, 100, 400, 300, false);
                match gdi_res2 {
                    crate::GdiCaptureResult::Unchanged => {
                        println!("  Call 2 (static screen): Unchanged (0% copy, 64-bit sampling hash matched!)");
                    }
                    crate::GdiCaptureResult::Captured(_) => {
                        println!("  Call 2: Captured (desktop content changed during test)");
                    }
                    crate::GdiCaptureResult::Failed => panic!("GDI capture failed on second call"),
                }
            }
            crate::GdiCaptureResult::Failed => {
                println!("  GDI capture unavailable in non-interactive/locked session (desktop access prohibited)");
            }
            crate::GdiCaptureResult::Unchanged => {}
        }

        println!("--- Completed DXGI Desktop Duplication Runtime Test ---\n");
    }
}
