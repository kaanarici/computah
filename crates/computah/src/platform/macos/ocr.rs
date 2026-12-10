//! Native macOS on-device OCR via Apple Vision (`VNRecognizeTextRequest`).
//!
//! Dynamically loads `Vision.framework` through the shared Objective-C runtime helper so the
//! binary keeps zero extra crate dependencies and zero subprocess spawns. Coordinates are
//! returned in top-left calibrated screenshot pixels matching `CapturedImage::width` / `height`.

#![allow(unsafe_code, reason = "isolated macOS Vision.framework Objective-C runtime FFI")]

use std::ffi::c_void;
use std::ptr;
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use crate::policy::plain_label;
use crate::protocol::{OcrBox, Rect};

use super::cf_helpers::cf_string_to_rust;
use super::ffi::{CGImageRef, CfRef};
use super::objc_rt::{AutoreleasePool, ensure_framework_loaded, msg_send_rect, objc_class, objc_msgSend, objc_sel};

const MAX_OCR_BOXES: usize = 240;
const MAX_OCR_TEXT_CHARS: usize = 180;
pub(super) const DEFAULT_OCR_TIMEOUT_MS: u64 = 5_000;
pub(super) const DEFAULT_OCR_TIMEOUT: Duration = Duration::from_millis(DEFAULT_OCR_TIMEOUT_MS);

fn ensure_vision_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| ensure_framework_loaded("/System/Library/Frameworks/Vision.framework/Vision"))
}

/// Convert a Vision normalized bounding box (bottom-left origin, `[0, 1]` range) into top-left
/// calibrated screenshot pixel coordinates inside `target_region`.
#[must_use]
pub fn vision_norm_bbox_to_image_rect(
    nx: f64,
    ny: f64,
    nw: f64,
    nh: f64,
    image_width: u32,
    image_height: u32,
) -> Option<Rect> {
    vision_norm_bbox_to_region_rect(
        nx,
        ny,
        nw,
        nh,
        Rect { x: 0.0, y: 0.0, width: f64::from(image_width), height: f64::from(image_height) },
    )
}

#[must_use]
pub fn vision_norm_bbox_to_region_rect(nx: f64, ny: f64, nw: f64, nh: f64, target_region: Rect) -> Option<Rect> {
    if !nx.is_finite()
        || !ny.is_finite()
        || !nw.is_finite()
        || !nh.is_finite()
        || !target_region.x.is_finite()
        || !target_region.y.is_finite()
        || !target_region.width.is_finite()
        || !target_region.height.is_finite()
    {
        return None;
    }
    if nw <= 0.0 || nh <= 0.0 || target_region.width <= 0.0 || target_region.height <= 0.0 {
        return None;
    }
    let x = (target_region.x + nx.clamp(0.0, 1.0) * target_region.width).round();
    let y = (target_region.y + (1.0 - (ny + nh).clamp(0.0, 1.0)) * target_region.height).round();
    let width = (nw.clamp(0.0, 1.0) * target_region.width).round().max(1.0);
    let height = (nh.clamp(0.0, 1.0) * target_region.height).round().max(1.0);
    Some(Rect { x, y, width, height })
}

/// Sort OCR boxes in stable human reading order (top-to-bottom row bands, left-to-right).
pub fn sort_ocr_boxes(boxes: &mut [OcrBox]) {
    boxes.sort_by(|a, b| {
        let same_row = (a.cy - b.cy).abs() <= a.height.min(b.height).max(8.0) * 0.6;
        if same_row {
            a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y))
        } else {
            a.cy.total_cmp(&b.cy).then_with(|| a.x.total_cmp(&b.x))
        }
    });
}

fn run_with_deadline<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if timeout.is_zero() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    if thread::Builder::new()
        .name("computah-vision-ocr".into())
        .spawn(move || {
            drop(tx.send(work()));
        })
        .is_err()
    {
        return None;
    }
    rx.recv_timeout(timeout).ok()
}

/// Run Apple Vision `VNRecognizeTextRequest` with a bounded deadline (default 5 s, overridable via
/// `COMPUTAH_OCR_TIMEOUT_MS`) on a dedicated worker thread, mapping every recognized line to
/// calibrated full-window screenshot pixel coordinates.
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn recognize_text_in_cg_image(img: CGImageRef, image_width: u32, image_height: u32) -> Vec<OcrBox> {
    recognize_text_in_cg_image_with_timeout(img, image_width, image_height, DEFAULT_OCR_TIMEOUT)
}

#[must_use]
pub(super) fn recognize_text_in_cg_image_with_timeout(
    img: CGImageRef,
    image_width: u32,
    image_height: u32,
    timeout: Duration,
) -> Vec<OcrBox> {
    recognize_text_in_cg_image_region_with_timeout(img, f64::from(image_width), f64::from(image_height), 0.0, 0.0, timeout)
}

#[must_use]
pub(super) fn recognize_text_in_cg_image_region_with_timeout(
    img: CGImageRef,
    region_width: f64,
    region_height: f64,
    offset_x: f64,
    offset_y: f64,
    timeout: Duration,
) -> Vec<OcrBox> {
    if img.is_null()
        || !region_width.is_finite()
        || !region_height.is_finite()
        || region_width <= 0.0
        || region_height <= 0.0
        || timeout.is_zero()
        || !ensure_vision_loaded()
    {
        return Vec::new();
    }
    // Retain the CGImage before spawning the worker so even if the caller times out and drops its
    // own image handle, Vision and the worker's AutoreleasePool keep sole ownership until exit.
    let Some(retained_img) = CfRef::retain_borrowed(img.cast_const()) else {
        return Vec::new();
    };
    run_with_deadline(timeout, move || {
        recognize_text_sync(retained_img, region_width, region_height, offset_x, offset_y)
    })
    .unwrap_or_default()
}

#[must_use]
fn recognize_text_sync(
    retained_img: CfRef,
    region_width: f64,
    region_height: f64,
    offset_x: f64,
    offset_y: f64,
) -> Vec<OcrBox> {
    // Keep `retained_img` alive longer than `_pool` and every ObjC object referencing it.
    let img_guard = retained_img;
    let img: CGImageRef = img_guard.as_mut_ptr();
    let _pool = AutoreleasePool::new();
    // SAFETY: All Objective-C classes and selectors are standard Vision/Foundation APIs on macOS 12+.
    unsafe {
        let Some(cls_req) = objc_class("VNRecognizeTextRequest") else { return Vec::new() };
        let Some(cls_handler) = objc_class("VNImageRequestHandler") else { return Vec::new() };
        let Some(cls_dict) = objc_class("NSDictionary") else { return Vec::new() };
        let Some(cls_array) = objc_class("NSArray") else { return Vec::new() };

        let Some(sel_alloc) = objc_sel("alloc") else { return Vec::new() };
        let Some(sel_init) = objc_sel("init") else { return Vec::new() };
        let Some(sel_release) = objc_sel("release") else { return Vec::new() };
        let Some(sel_set_level) = objc_sel("setRecognitionLevel:") else { return Vec::new() };
        let Some(sel_set_corr) = objc_sel("setUsesLanguageCorrection:") else { return Vec::new() };
        let Some(sel_set_cpu) = objc_sel("setUsesCPUOnly:") else { return Vec::new() };
        let Some(sel_dict) = objc_sel("dictionary") else { return Vec::new() };
        let Some(sel_init_cg) = objc_sel("initWithCGImage:options:") else { return Vec::new() };
        let Some(sel_arr_obj) = objc_sel("arrayWithObject:") else { return Vec::new() };
        let Some(sel_perform) = objc_sel("performRequests:error:") else { return Vec::new() };
        let Some(sel_results) = objc_sel("results") else { return Vec::new() };
        let Some(sel_count) = objc_sel("count") else { return Vec::new() };
        let Some(sel_obj_at) = objc_sel("objectAtIndex:") else { return Vec::new() };
        let Some(sel_top_cand) = objc_sel("topCandidates:") else { return Vec::new() };
        let Some(sel_first_obj) = objc_sel("firstObject") else { return Vec::new() };
        let Some(sel_string) = objc_sel("string") else { return Vec::new() };
        let Some(sel_bbox) = objc_sel("boundingBox") else { return Vec::new() };

        let send0: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let send_void: unsafe extern "C" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let send_i64: unsafe extern "C" fn(*mut c_void, *mut c_void, i64) =
            std::mem::transmute(objc_msgSend as *const ());
        let send_bool_arg: unsafe extern "C" fn(*mut c_void, *mut c_void, u8) =
            std::mem::transmute(objc_msgSend as *const ());
        let send1_ptr: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let send_usize_ptr: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let send_count: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const ());
        let send_init_cg: unsafe extern "C" fn(*mut c_void, *mut c_void, CGImageRef, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let send_perform: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const ());

        let req_alloc = send0(cls_req, sel_alloc);
        if req_alloc.is_null() {
            return Vec::new();
        }
        let req = send0(req_alloc, sel_init);
        if req.is_null() {
            return Vec::new();
        }
        // VNRequestTextRecognitionLevelAccurate = 0 with CPU-only execution (~40 ms cold, ~38 ms
        // warm, zero ANE model-compilation stall in VMs, exact on 11pt table/ledger fonts);
        // disable language correction so dates, currency amounts, and IDs stay verbatim.
        send_i64(req, sel_set_level, 0);
        send_bool_arg(req, sel_set_corr, 0);
        send_bool_arg(req, sel_set_cpu, 1);

        let empty_dict = send0(cls_dict, sel_dict);
        let handler_alloc = send0(cls_handler, sel_alloc);
        let handler = if handler_alloc.is_null() {
            ptr::null_mut()
        } else {
            send_init_cg(handler_alloc, sel_init_cg, img, empty_dict)
        };
        if handler.is_null() {
            send_void(req, sel_release);
            return Vec::new();
        }

        let requests = send1_ptr(cls_array, sel_arr_obj, req);
        let mut err: *mut c_void = ptr::null_mut();
        let ok = if requests.is_null() { 0 } else { send_perform(handler, sel_perform, requests, &mut err) };

        let mut out = Vec::new();
        if ok != 0 {
            let results = send0(req, sel_results);
            if !results.is_null() {
                let count = send_count(results, sel_count);
                for idx in 0..count {
                    let obs = send_usize_ptr(results, sel_obj_at, idx);
                    if obs.is_null() {
                        continue;
                    }
                    let cands = send_usize_ptr(obs, sel_top_cand, 1);
                    if cands.is_null() {
                        continue;
                    }
                    let cand = send0(cands, sel_first_obj);
                    if cand.is_null() {
                        continue;
                    }
                    let ns_str = send0(cand, sel_string);
                    let Some(raw_text) = cf_string_to_rust(ns_str.cast()) else {
                        continue;
                    };
                    let text = plain_label(&raw_text, MAX_OCR_TEXT_CHARS);
                    if text.is_empty() {
                        continue;
                    }
                    let bbox = msg_send_rect(obs, sel_bbox);
                    let Some(rect) = vision_norm_bbox_to_region_rect(
                        bbox.origin.x,
                        bbox.origin.y,
                        bbox.size.width,
                        bbox.size.height,
                        Rect { x: offset_x, y: offset_y, width: region_width, height: region_height },
                    ) else {
                        continue;
                    };
                    out.push(OcrBox {
                        text,
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                        cx: (rect.x + rect.width * 0.5).round(),
                        cy: (rect.y + rect.height * 0.5).round(),
                    });
                }
            }
        }

        send_void(handler, sel_release);
        send_void(req, sel_release);

        sort_ocr_boxes(&mut out);
        out.truncate(MAX_OCR_BOXES);
        out
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::{
        recognize_text_in_cg_image, recognize_text_in_cg_image_with_timeout, run_with_deadline, sort_ocr_boxes,
        vision_norm_bbox_to_image_rect,
    };
    use crate::protocol::OcrBox;

    #[test]
    fn ocr_deadline_returns_none_without_hanging_on_stalled_worker() -> Result<(), String> {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let t0 = Instant::now();
        let out = run_with_deadline(Duration::from_millis(50), move || {
            let _sent = started_tx.send(());
            let _released = release_rx.recv_timeout(Duration::from_secs(5));
            vec!["late".to_string()]
        });
        assert!(out.is_none(), "stalled OCR worker should time out cleanly");
        assert!(t0.elapsed() < Duration::from_secs(1), "timeout should return promptly");
        started_rx.recv_timeout(Duration::from_secs(1)).map_err(|e| e.to_string())?;
        let _unblocked = release_tx.send(());
        Ok(())
    }

    #[test]
    fn ocr_deadline_returns_value_when_worker_finishes_in_time() {
        assert_eq!(run_with_deadline(Duration::from_secs(2), || 42_u32), Some(42));
        assert_eq!(run_with_deadline(Duration::ZERO, || 42_u32), None);
    }

    #[test]
    fn vision_bbox_flips_bottom_left_normalized_coords_to_top_left_pixels() -> Result<(), &'static str> {
        let rect = vision_norm_bbox_to_image_rect(0.1, 0.7, 0.2, 0.1, 1000, 500).ok_or("valid bbox")?;
        assert_eq!(rect.x, 100.0);
        // Bottom-left y=0.7, h=0.1 -> top edge at 0.8 from bottom -> 0.2 from top -> 100 px
        assert_eq!(rect.y, 100.0);
        assert_eq!(rect.width, 200.0);
        assert_eq!(rect.height, 50.0);
        assert!(vision_norm_bbox_to_image_rect(f64::NAN, 0.5, 0.1, 0.1, 100, 100).is_none());
        assert!(vision_norm_bbox_to_image_rect(0.1, 0.1, 0.0, 0.1, 100, 100).is_none());
        Ok(())
    }

    #[test]
    fn ocr_boxes_sort_in_reading_order() {
        let mut boxes = vec![
            OcrBox { text: "Right".into(), x: 400.0, y: 20.0, width: 60.0, height: 18.0, cx: 430.0, cy: 29.0 },
            OcrBox { text: "Row2".into(), x: 20.0, y: 80.0, width: 60.0, height: 18.0, cx: 50.0, cy: 89.0 },
            OcrBox { text: "Left".into(), x: 20.0, y: 22.0, width: 60.0, height: 18.0, cx: 50.0, cy: 31.0 },
        ];
        sort_ocr_boxes(&mut boxes);
        let texts: Vec<&str> = boxes.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts, vec!["Left", "Right", "Row2"]);
    }

    #[test]
    fn native_vision_ocr_recognizes_rendered_text_on_macos() -> Result<(), &'static str> {
        // Render crisp high-contrast text into an in-memory CGImage using thread-safe CoreText
        // (zero AppKit main-thread dependency, zero windows, zero external files).
        use crate::platform::macos::cf_helpers::cf_string;
        use crate::platform::macos::ffi::{
            CFDictionaryCreate, CFTypeRef, CGBitmapContextCreate, CGBitmapContextCreateImage,
            CGColorSpaceCreateDeviceRGB, CGContextRef, CfRef, K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks,
        };
        use std::ffi::c_void;
        use std::ptr;

        #[link(name = "CoreText", kind = "framework")]
        unsafe extern "C" {
            static kCTFontAttributeName: CFTypeRef;
            fn CTFontCreateWithName(name: CFTypeRef, size: f64, matrix: *const c_void) -> CFTypeRef;
            fn CTLineCreateWithAttributedString(attr_string: CFTypeRef) -> CFTypeRef;
            fn CTLineDraw(line: CFTypeRef, context: CGContextRef);
        }
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFAttributedStringCreate(alloc: CFTypeRef, str: CFTypeRef, attributes: CFTypeRef) -> CFTypeRef;
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGContextSetRGBFillColor(c: CGContextRef, r: f64, g: f64, b: f64, a: f64);
            fn CGContextSetTextPosition(c: CGContextRef, x: f64, y: f64);
        }

        let w = 680usize;
        let h = 140usize;
        let mut buf = vec![255u8; w * h * 4];
        let font_name = cf_string("Helvetica").ok_or("font_name")?;
        let text = cf_string("10/09/2026 GNC-519 Harbor Rack Supply 392.40 73.10 -2,971.00").ok_or("text")?;
        // SAFETY: All CoreGraphics/CoreText/CoreFoundation handles are owned by `CfRef` and
        // `buf` outlives the bitmap context used to draw the line and snapshot the `CGImage`.
        let img = unsafe {
            let cs = CfRef::from_owned(CGColorSpaceCreateDeviceRGB()).ok_or("colorspace")?;
            let ctx = CfRef::from_owned(CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                w,
                h,
                8,
                w * 4,
                cs.as_ptr().cast_mut(),
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            ))
            .ok_or("bitmap context")?;
            let font = CfRef::from_owned(CTFontCreateWithName(font_name.as_ptr(), 11.0, ptr::null())).ok_or("CTFont")?;
            let keys = [kCTFontAttributeName];
            let vals = [font.as_ptr()];
            let attrs = CfRef::from_owned(CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            ))
            .ok_or("attrs")?;
            let attr_str =
                CfRef::from_owned(CFAttributedStringCreate(ptr::null(), text.as_ptr(), attrs.as_ptr()))
                    .ok_or("CFAttributedString")?;
            let line = CfRef::from_owned(CTLineCreateWithAttributedString(attr_str.as_ptr())).ok_or("CTLine")?;
            CGContextSetRGBFillColor(ctx.as_ptr().cast_mut(), 0.0, 0.0, 0.0, 1.0);
            CGContextSetTextPosition(ctx.as_ptr().cast_mut(), 24.0, 54.0);
            CTLineDraw(line.as_ptr(), ctx.as_ptr().cast_mut());
            CfRef::from_owned(CGBitmapContextCreateImage(ctx.as_ptr().cast_mut())).ok_or("cgimage")?
        };
        let boxes = recognize_text_in_cg_image(img.as_ptr().cast_mut(), w as u32, h as u32);
        let joined = boxes.iter().map(|b| b.text.as_str()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("10/09/2026"), "expected exact date in 11pt OCR output: {joined:?}");
        assert!(joined.contains("GNC-519"), "expected GNC-519 in 11pt OCR output: {joined:?}");
        assert!(joined.contains("392.40"), "expected 392.40 in 11pt OCR output: {joined:?}");
        assert!(joined.contains("73.10"), "expected 73.10 in 11pt OCR output: {joined:?}");
        assert!(joined.contains("-2,971.00"), "expected -2,971.00 in 11pt OCR output: {joined:?}");

        // Zero-duration deadline must return empty immediately without hanging.
        let empty = recognize_text_in_cg_image_with_timeout(img.as_ptr().cast_mut(), w as u32, h as u32, Duration::ZERO);
        assert!(empty.is_empty());
        Ok(())
    }
}
