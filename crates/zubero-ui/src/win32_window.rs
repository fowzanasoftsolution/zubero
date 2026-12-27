//! Zero-dependency native Windows desktop window (`user32` + `gdi32`) behind `--features gui`.

#![cfg(all(feature = "gui", target_os = "windows"))]

use crate::client::{send_control, send_gpu};
use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use zubero_gpu_proto::{ControlRequest, GpuCommand, GpuResponse};

type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type Hinstance = *mut c_void;
type Hbrush = *mut c_void;
type Hcursor = *mut c_void;
type Hicon = *mut c_void;
type Wparam = usize;
type Lparam = isize;
type Lresult = isize;

const WM_DESTROY: u32 = 0x0002;
const WM_QUIT: u32 = 0x0012;
const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const PM_REMOVE: u32 = 0x0001;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const SRCCOPY: u32 = 0x00CC_0020;

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, Wparam, Lparam) -> Lresult>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: Hinstance,
    h_icon: Hicon,
    h_cursor: Hcursor,
    hbr_background: Hbrush,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Default)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    w_param: Wparam,
    l_param: Lparam,
    time: u32,
    pt: Point,
}

#[repr(C)]
#[derive(Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    bmi_header: BitmapInfoHeader,
    bmi_colors: [u32; 1],
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        h_wnd_parent: Hwnd,
        h_menu: *mut c_void,
        h_instance: Hinstance,
        lp_param: *mut c_void,
    ) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wp: Wparam, lp: Lparam) -> Lresult;
    fn PeekMessageW(lp_msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(lp_msg: *const Msg) -> i32;
    fn DispatchMessageW(lp_msg: *const Msg) -> Lresult;
    fn PostQuitMessage(exit_code: i32);
    fn GetDC(hwnd: Hwnd) -> Hdc;
    fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn StretchDIBits(
        hdc: Hdc,
        x_dest: i32,
        y_dest: i32,
        dest_width: i32,
        dest_height: i32,
        x_src: i32,
        y_src: i32,
        src_width: i32,
        src_height: i32,
        lp_bits: *const c_void,
        lp_bmi: *const BitmapInfo,
        i_usage: u32,
        rop: u32,
    ) -> i32;
}

unsafe extern "system" fn wnd_proc(hwnd: Hwnd, msg: u32, wp: Wparam, lp: Lparam) -> Lresult {
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Convert RGBA8 pixels to Win32 top-down BGRA8 in-place.
fn rgba_to_bgra(buf: &mut [u8]) {
    for px in buf.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

/// Open a native Windows window presenting frames pulled from `gpu_addr`
/// and forwarding keyboard/mouse events to `control_addr` (if provided).
pub fn run_window(
    title: &str,
    gpu_addr: &str,
    control_addr: Option<&str>,
    width: i32,
    height: i32,
) -> Result<(), String> {
    let class_name = wide_nul("ZuberoWindowClass");
    let win_title = wide_nul(title);
    let h_instance = unsafe { GetModuleHandleW(ptr::null()) };
    let wc = WndClassW {
        style: 0,
        lpfn_wnd_proc: Some(wnd_proc),
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance,
        h_icon: ptr::null_mut(),
        h_cursor: ptr::null_mut(),
        hbr_background: ptr::null_mut(),
        lpsz_menu_name: ptr::null(),
        lpsz_class_name: class_name.as_ptr(),
    };
    unsafe { RegisterClassW(&wc) };
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            win_title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            width,
            height,
            ptr::null_mut(),
            ptr::null_mut(),
            h_instance,
            ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        return Err("CreateWindowExW failed".into());
    }

    let (tx, rx) = mpsc::channel::<Vec<(u16, u16, i32)>>();
    if let Some(ctrl) = control_addr.map(str::to_string) {
        std::thread::spawn(move || {
            while let Ok(events) = rx.recv() {
                let _ = send_control(&ctrl, &ControlRequest::InjectInput { events });
            }
        });
    }

    let mut msg = Msg::default();
    let mut last_poll = Instant::now() - Duration::from_secs(1);
    loop {
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                return Ok(());
            }
            match msg.message {
                WM_KEYDOWN => {
                    let _ = tx.send(vec![(1, msg.w_param as u16, 1), (0, 0, 0)]);
                }
                WM_KEYUP => {
                    let _ = tx.send(vec![(1, msg.w_param as u16, 0), (0, 0, 0)]);
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP => {
                    let down = i32::from(msg.message == WM_LBUTTONDOWN);
                    let x = (msg.l_param & 0xFFFF) as i32;
                    let y = ((msg.l_param >> 16) & 0xFFFF) as i32;
                    let _ = tx.send(vec![
                        (3, 0, x),
                        (3, 1, y),
                        (1, 0x014A, down), // BTN_TOUCH
                        (0, 0, 0),         // EV_SYN
                    ]);
                }
                _ => {}
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if last_poll.elapsed() >= Duration::from_millis(33) {
            last_poll = Instant::now();
            if let Ok(GpuResponse::Framebuffer {
                width: fw,
                height: fh,
                mut pixels,
            }) = send_gpu(gpu_addr, &GpuCommand::GetFramebuffer)
            {
                if fw > 0 && fh > 0 && pixels.len() >= (fw * fh * 4) as usize {
                    rgba_to_bgra(&mut pixels);
                    let mut rc = Rect::default();
                    unsafe { GetClientRect(hwnd, &mut rc) };
                    let bmi = BitmapInfo {
                        bmi_header: BitmapInfoHeader {
                            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                            bi_width: fw as i32,
                            bi_height: -(fh as i32), // top-down
                            bi_planes: 1,
                            bi_bit_count: 32,
                            bi_compression: BI_RGB,
                            bi_size_image: 0,
                            bi_x_pels_per_meter: 0,
                            bi_y_pels_per_meter: 0,
                            bi_clr_used: 0,
                            bi_clr_important: 0,
                        },
                        bmi_colors: [0],
                    };
                    let hdc = unsafe { GetDC(hwnd) };
                    if !hdc.is_null() {
                        unsafe {
                            StretchDIBits(
                                hdc,
                                0,
                                0,
                                rc.right - rc.left,
                                rc.bottom - rc.top,
                                0,
                                0,
                                fw as i32,
                                fh as i32,
                                pixels.as_ptr().cast::<c_void>(),
                                &bmi,
                                DIB_RGB_COLORS,
                                SRCCOPY,
                            );
                            ReleaseDC(hwnd, hdc);
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}
