//! Hardware H.264 encoder for Linux:
//! 1. NVIDIA NVENC (`h264_nvenc`) with zero-copy Vulkan Compute -> CUDA external memory interop
//! 2. AMD/Intel VA-API (`h264_vaapi`) with zero-copy DRM_PRIME -> `scale_vaapi`
//! 3. Software fallback (`libx264` ultrafast/zerolatency)
//! Configured with `bf=0, refs=1, poc_type=2` so `h264.rs` P-skip idle-frame synthesis works cleanly.

#![allow(dead_code)]

use crate::capture::{Capture, OcFrame};
use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum RateControl {
    Quality(u32),
    QualityMax(u32, u32),
    PeakVbr(u32, u32),
    Vbr(u32),
}

type OcPacketCb = extern "C" fn(data: *const u8, size: c_int, pts: i64, key: c_int, userdata: *mut c_void);

#[repr(C)]
struct OcEncoderOpaque {
    _private: [u8; 0],
}

extern "C" {
    fn oc_enc_open(
        w: u32,
        h: u32,
        fps: u32,
        rc_mode: c_int,
        a1: u32,
        a2: u32,
        gop: u32,
        vk_nv12_fd: c_int,
        vk_nv12_size: u64,
        y_stride: u32,
        uv_offset: u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> *mut OcEncoderOpaque;
    fn oc_enc_name(e: *mut OcEncoderOpaque) -> *const c_char;
    fn oc_enc_backend(e: *mut OcEncoderOpaque) -> c_int;
    fn oc_enc_encode_cuda_ext(e: *mut OcEncoderOpaque, pts: i64, force_key: c_int, cb: OcPacketCb, userdata: *mut c_void) -> c_int;
    fn oc_enc_encode_dmabuf_vaapi(
        e: *mut OcEncoderOpaque,
        fd: c_int,
        src_w: u32,
        src_h: u32,
        fourcc: u32,
        modifier: u64,
        stride: u32,
        offset: u32,
        pts: i64,
        force_key: c_int,
        cb: OcPacketCb,
        userdata: *mut c_void,
    ) -> c_int;
    fn oc_enc_encode_bgra(
        e: *mut OcEncoderOpaque,
        data: *const u8,
        stride: u32,
        src_w: u32,
        src_h: u32,
        swap_rb: u32,
        pts: i64,
        force_key: c_int,
        cb: OcPacketCb,
        userdata: *mut c_void,
    ) -> c_int;
    fn oc_enc_keyframe_again(e: *mut OcEncoderOpaque, pts: i64, cb: OcPacketCb, userdata: *mut c_void) -> c_int;
    fn oc_enc_poll(e: *mut OcEncoderOpaque, cb: OcPacketCb, userdata: *mut c_void) -> c_int;
    fn oc_enc_close(e: *mut OcEncoderOpaque);
}

const OC_BACKEND_CUDA_ZERO_COPY: i32 = 1;
const OC_BACKEND_VAAPI_ZERO_COPY: i32 = 3;

extern "C" fn trampoline(data: *const u8, size: c_int, pts: i64, _key: c_int, userdata: *mut c_void) {
    if data.is_null() || size <= 0 || userdata.is_null() {
        return;
    }
    unsafe {
        let cb = &mut *(userdata as *mut &mut dyn FnMut(&[u8], i64));
        let slice = std::slice::from_raw_parts(data, size as usize);
        cb(slice, pts);
    }
}

pub struct Encoder {
    raw: *mut OcEncoderOpaque,
    pub can_force: bool,
    pub backend: i32,
    pub name: String,
    pub notes: Vec<String>,
}

unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(cap: &Capture, w: u32, h: u32, fps: u32, rc: RateControl, gop_frames: u32) -> Result<Self, String> {
        let (rc_mode, a1, a2) = match rc {
            RateControl::Quality(q) => (0, q, 0),
            RateControl::QualityMax(q, peak) => (1, q, peak),
            RateControl::PeakVbr(mean, peak) => (2, mean, peak),
            RateControl::Vbr(mean) => (3, mean, 0),
        };
        let (vk_fd, vk_size, y_stride, uv_offset) = match &cap.vk {
            Some(vk) => (vk.out_fd, vk.out_size, vk.y_stride, vk.uv_offset),
            None => (-1, 0, 0, 0),
        };
        let mut err_buf = [0i8; 256];
        let raw = unsafe {
            oc_enc_open(
                w, h, fps, rc_mode, a1, a2, gop_frames,
                vk_fd, vk_size, y_stride, uv_offset,
                err_buf.as_mut_ptr(), err_buf.len(),
            )
        };
        if raw.is_null() {
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()).to_string_lossy().into_owned() };
            return Err(msg);
        }
        let name = unsafe { CStr::from_ptr(oc_enc_name(raw)).to_string_lossy().into_owned() };
        let backend = unsafe { oc_enc_backend(raw) };
        Ok(Encoder {
            raw,
            can_force: true,
            backend,
            name,
            notes: vec![],
        })
    }

    pub fn idle(&self) -> bool {
        true
    }

    pub fn encode_frame(&mut self, cap: &Capture, frame: &OcFrame, index: u64, keyframe: bool, sink: &mut dyn FnMut(&[u8], i64)) -> Result<(), String> {
        let mut trait_obj: &mut dyn FnMut(&[u8], i64) = sink;
        let ud = &mut trait_obj as *mut &mut dyn FnMut(&[u8], i64) as *mut c_void;
        let fk = if keyframe { 1 } else { 0 };

        if frame.is_dmabuf != 0 && frame.fds[0] >= 0 {
            if self.backend == OC_BACKEND_CUDA_ZERO_COPY {
                if let Some(vk) = &cap.vk {
                    vk.convert_dmabuf(
                        frame.fds[0],
                        frame.width,
                        frame.height,
                        frame.modifier,
                        frame.strides[0],
                        frame.offsets[0],
                        frame.swap_rb != 0,
                    )?;
                    let r = unsafe { oc_enc_encode_cuda_ext(self.raw, index as i64, fk, trampoline, ud) };
                    return if r == 0 { Ok(()) } else { Err(format!("oc_enc_encode_cuda_ext failed ({r})")) };
                }
            }
            if self.backend == OC_BACKEND_VAAPI_ZERO_COPY {
                let r = unsafe {
                    oc_enc_encode_dmabuf_vaapi(
                        self.raw,
                        frame.fds[0],
                        frame.width,
                        frame.height,
                        frame.fourcc,
                        frame.modifier,
                        frame.strides[0],
                        frame.offsets[0],
                        index as i64,
                        fk,
                        trampoline,
                        ud,
                    )
                };
                if r == 0 {
                    return Ok(());
                }
            }
        }

        if !frame.cpu_data.is_null() {
            let r = unsafe {
                oc_enc_encode_bgra(
                    self.raw,
                    frame.cpu_data,
                    frame.cpu_stride,
                    frame.width,
                    frame.height,
                    frame.swap_rb,
                    index as i64,
                    fk,
                    trampoline,
                    ud,
                )
            };
            return if r == 0 { Ok(()) } else { Err(format!("oc_enc_encode_bgra failed ({r})")) };
        }

        Err("Frame has neither usable DMA-BUF nor CPU pixels".into())
    }

    pub fn keyframe_again(&mut self, index: u64, sink: &mut dyn FnMut(&[u8], i64)) -> Result<bool, String> {
        let mut trait_obj: &mut dyn FnMut(&[u8], i64) = sink;
        let ud = &mut trait_obj as *mut &mut dyn FnMut(&[u8], i64) as *mut c_void;
        let r = unsafe { oc_enc_keyframe_again(self.raw, index as i64, trampoline, ud) };
        if r >= 0 {
            Ok(r > 0)
        } else {
            Err(format!("oc_enc_keyframe_again failed ({r})"))
        }
    }

    pub fn poll(&mut self, sink: &mut dyn FnMut(&[u8], i64)) -> Result<(), String> {
        let mut trait_obj: &mut dyn FnMut(&[u8], i64) = sink;
        let ud = &mut trait_obj as *mut &mut dyn FnMut(&[u8], i64) as *mut c_void;
        let r = unsafe { oc_enc_poll(self.raw, trampoline, ud) };
        if r == 0 { Ok(()) } else { Err(format!("oc_enc_poll failed ({r})")) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { oc_enc_close(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
