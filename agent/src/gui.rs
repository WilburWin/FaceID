use crate::{
    settings,
    worker::{self, Event, LiveFrame},
};
use anyhow::{bail, Context, Result};
use faceid_shared::{wide, Password, PASSWORD_CAPACITY};
use image::RgbImage;
use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread,
};
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM},
        Graphics::Gdi::*,
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{
                WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
                NOTIFY_FOR_THIS_SESSION,
            },
            Shutdown::LockWorkStation,
        },
        UI::{
            Controls::{Dialogs::*, *},
            Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus},
            WindowsAndMessaging::*,
        },
    },
};

const CAMERA: i32 = 2101;
const PASSWORD: i32 = 2102;
const LIVE: i32 = 2103;
const STOP: i32 = 2104;
const LOCK: i32 = 2105;
const PREVIEW: i32 = 2106;
const CAPTURE: i32 = 2107;
const IMPORT: i32 = 2108;
const THRESHOLD: i32 = 2109;
const THRESHOLD_VALUE: i32 = 2110;
const STARTUP: i32 = 2111;
const CLEAR: i32 = 2112;
const VIEW_LABEL: i32 = 2113;
const TITLE: i32 = 2001;
const DETAIL: i32 = 2002;
const TBM_GETPOS: u32 = WM_USER;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Loading,
    Idle,
    Live,
    Importing,
    Enrolling,
    Saving,
    Stopping,
}

struct App {
    input: Receiver<Event>,
    mode: Mode,
    stop: Arc<AtomicBool>,
    has_camera: bool,
    latest: LiveFrame,
    displayed: Option<Arc<RgbImage>>,
    preview: Option<Preview>,
    photo: Option<Arc<RgbImage>>,
    pending_import: Option<PathBuf>,
    enrollment: Option<(u8, bool)>,
    threshold: u8,
    boot: bool,
    heading: HFONT,
}

struct Preview {
    pixels: Vec<u8>,
    width: i32,
    height: i32,
}

impl From<&RgbImage> for Preview {
    fn from(frame: &RgbImage) -> Self {
        let (width, height) = frame.dimensions();
        let pixels = frame.pixels().flat_map(|p| [p[2], p[1], p[0], 0]).collect();
        Self {
            pixels,
            width: width as i32,
            height: height as i32,
        }
    }
}

unsafe fn text(window: HWND, control: i32, value: &str) {
    let _ = SetDlgItemTextW(window, control, PCWSTR(wide(value).as_ptr()));
}

unsafe fn status(window: HWND, title: &str, detail: &str) {
    text(window, TITLE, title);
    text(window, DETAIL, detail);
}

unsafe fn message(window: HWND, control: i32, msg: u32, value: usize, data: isize) -> isize {
    SendDlgItemMessageW(window, control, msg, WPARAM(value), LPARAM(data)).0
}

impl App {
    unsafe fn controls(&self, window: HWND) {
        let idle = self.mode == Mode::Idle;
        let live = self.mode == Mode::Live;
        for (id, enabled) in [
            (CAMERA, self.has_camera && idle),
            (LIVE, self.has_camera && (idle || live)),
            (CAPTURE, live && self.displayed.is_some()),
            (IMPORT, idle || live),
            (CLEAR, idle && self.photo.is_some()),
            (PASSWORD, self.has_camera && idle),
            (IDOK.0, self.has_camera && idle),
            (STOP, idle && self.enrollment.is_some()),
            (LOCK, idle && self.enrollment.is_some()),
            (STARTUP, idle),
            (THRESHOLD, idle),
        ] {
            if let Ok(control) = GetDlgItem(window, id) {
                if IsWindowEnabled(control).as_bool() != enabled {
                    let _ = EnableWindow(control, enabled);
                }
            }
        }
    }

    fn start(
        &mut self,
        task: impl FnOnce(&AtomicBool, &Sender<Event>) -> Result<()> + Send + 'static,
    ) {
        let (out, input) = mpsc::channel();
        self.input = input;
        self.stop = Arc::default();
        let stop = self.stop.clone();
        let report = out.clone();
        if let Err(error) = thread::Builder::new()
            .name("FaceID worker".into())
            .spawn(move || {
                let result = task(&stop, &out);
                let _ = out.send(Event::Done(result));
            })
        {
            let _ = report.send(Event::Done(Err(error.into())));
        }
    }

    unsafe fn refresh(&mut self, window: HWND) {
        while let Ok(event) = self.input.try_recv() {
            match event {
                Event::Cameras(names) => {
                    for name in names {
                        message(
                            window,
                            CAMERA,
                            CB_ADDSTRING,
                            0,
                            wide(&name).as_ptr() as isize,
                        );
                    }
                    message(window, CAMERA, CB_SETCURSEL, 0, 0);
                    self.has_camera = true;
                }
                Event::Photo(photo) => {
                    self.photo = Some(photo);
                    self.show_photo(window);
                    status(
                        window,
                        "参考照片已导入",
                        "输入 Windows 账户密码，再点击「启用人脸解锁」。",
                    );
                }
                Event::LiveFormat(width, height) if self.mode == Mode::Live => {
                    text(
                        window,
                        VIEW_LABEL,
                        &format!("实时预览  ·  {width} × {height}"),
                    );
                }
                Event::Status(title, detail) if self.mode != Mode::Stopping => {
                    status(window, title, detail)
                }
                Event::Enrollment(saved) => self.set_enrollment(window, saved),
                Event::Done(result) => self.finished(window, result),
                _ => {}
            }
        }
        if self.mode == Mode::Live {
            let frame = self.latest.lock().unwrap().take();
            if let Some(frame) = frame {
                self.show_frame(window, Some(frame));
            }
        }
        self.controls(window);
    }

    unsafe fn finished(&mut self, window: HWND, result: Result<()>) {
        let previous = std::mem::replace(&mut self.mode, Mode::Idle);
        text(window, LIVE, "打开预览");
        if let Some(path) = self.pending_import.take() {
            self.import(window, path);
            return;
        }
        if previous == Mode::Live {
            self.show_photo(window);
        }
        if previous == Mode::Stopping {
            return;
        }
        match result {
            Err(error) => {
                if previous == Mode::Saving {
                    self.set_enrollment(window, self.enrollment);
                }
                status(window, "操作未完成", &error.to_string());
            }
            Ok(()) => {}
        }
    }

    unsafe fn set_enrollment(&mut self, window: HWND, saved: Option<(u8, bool)>) {
        self.enrollment = saved;
        if let Some((threshold, boot)) = saved {
            self.threshold = threshold;
            self.boot = boot;
        }
        message(window, THRESHOLD, TBM_SETPOS, 1, self.threshold as isize);
        message(window, STARTUP, BM_SETCHECK, usize::from(self.boot), 0);
        self.threshold_changed(window, TB_THUMBTRACK);
        match saved {
            Some((_, true)) => status(
                window,
                "人脸解锁已启用",
                "可以关闭此窗口。锁屏或重启后，唤出登录界面并正视摄像头。",
            ),
            Some((_, false)) => status(
                window,
                "已启用锁屏解锁",
                "可以关闭此窗口。勾选「重启后刷脸登录」即可启用开机刷脸。",
            ),
            None => status(
                window,
                "人脸解锁未启用",
                "可以抓拍或导入参考照片，再输入账户密码启用。",
            ),
        }
    }

    unsafe fn show_frame(&mut self, window: HWND, frame: Option<Arc<RgbImage>>) {
        self.preview = frame.as_deref().map(Preview::from);
        self.displayed = frame;
        if let Ok(control) = GetDlgItem(window, PREVIEW) {
            let _ = InvalidateRect(control, None, false);
        }
    }

    unsafe fn show_photo(&mut self, window: HWND) {
        self.show_frame(window, self.photo.clone());
        text(
            window,
            VIEW_LABEL,
            if self.photo.is_some() {
                "参考照片"
            } else {
                "摄像头画面"
            },
        );
    }

    unsafe fn stop(&mut self, window: HWND) {
        self.stop.store(true, Ordering::Release);
        self.mode = Mode::Stopping;
        self.show_photo(window);
    }

    unsafe fn import(&mut self, window: HWND, path: PathBuf) {
        if self.mode == Mode::Live {
            self.pending_import = Some(path);
            self.stop(window);
        } else if self.mode == Mode::Idle {
            self.mode = Mode::Importing;
            status(window, "正在读取照片", "");
            self.start(move |_, out| worker::import_photo(&path, out));
        }
        self.controls(window);
    }

    unsafe fn action(&mut self, window: HWND, command: i32) {
        match command {
            STOP if self.mode == Mode::Idle && self.enrollment.is_some() => {
                self.mode = Mode::Saving;
                self.start(|_, out| {
                    settings::remove()?;
                    let _ = out.send(Event::Enrollment(None));
                    Ok(())
                });
            }
            LOCK if self.mode == Mode::Idle && self.enrollment.is_some() => {
                if LockWorkStation().is_err() {
                    status(window, "无法锁屏", "可按 Win + L 试用。");
                }
            }
            STARTUP if self.mode == Mode::Idle => {
                self.boot = message(window, STARTUP, BM_GETCHECK, 0, 0) != 0;
                self.save_settings();
            }
            CAPTURE if self.mode == Mode::Live => {
                if let Some(frame) = self.displayed.clone() {
                    self.photo = Some(frame);
                    self.stop(window);
                    status(
                        window,
                        "参考照片已抓拍",
                        "输入 Windows 账户密码，再点击「启用人脸解锁」。",
                    );
                }
            }
            CLEAR if self.mode == Mode::Idle => {
                self.photo = None;
                self.show_photo(window);
                status(window, "已清除参考照片", "启用时也可以直接用摄像头录入。");
            }
            LIVE if self.mode == Mode::Live => {
                self.stop(window);
                status(window, "预览已关闭", "");
            }
            LIVE | 1 if self.mode == Mode::Idle && self.has_camera => {
                let index = message(window, CAMERA, CB_GETCURSEL, 0, 0);
                if index >= 0 && command == LIVE {
                    self.mode = Mode::Live;
                    self.latest = Arc::default();
                    self.show_frame(window, None);
                    text(window, VIEW_LABEL, "实时预览");
                    text(window, LIVE, "关闭预览");
                    status(window, "正在打开摄像头", "看到画面后可点击「抓拍」。");
                    let latest = self.latest.clone();
                    self.start(move |stop, out| worker::live(index as u32, stop, out, &latest));
                } else if index >= 0 {
                    self.arm(window, index as u32);
                }
            }
            _ => {}
        }
        self.controls(window);
    }

    unsafe fn arm(&mut self, window: HWND, index: u32) {
        let mut password = Password::new([0; PASSWORD_CAPACITY]);
        if GetDlgItemTextW(window, PASSWORD, &mut password[..]) == 0 {
            status(window, "请输入 Windows 账户密码", "");
            if let Ok(control) = GetDlgItem(window, PASSWORD) {
                let _ = SetFocus(control);
            }
            return;
        }
        let _ = SetDlgItemTextW(window, PASSWORD, w!(""));
        self.mode = Mode::Enrolling;
        status(window, "正在验证账户", "");
        let photo = self.photo.clone();
        let preferences = (self.threshold, self.boot);
        self.start(move |stop, out| worker::arm(index, password, photo, preferences, stop, out));
    }

    unsafe fn threshold_changed(&mut self, window: HWND, reason: u32) {
        let value = message(window, THRESHOLD, TBM_GETPOS, 0, 0) as u8;
        self.threshold = value;
        text(
            window,
            THRESHOLD_VALUE,
            &format!("{:.2}", value as f32 / 100.0),
        );
        if self.mode == Mode::Idle && reason != TB_THUMBTRACK && reason != TB_THUMBPOSITION {
            self.save_settings();
            self.controls(window);
        }
    }

    fn save_settings(&mut self) {
        let preferences = (self.threshold, self.boot);
        if self.enrollment.is_none() || self.enrollment == Some(preferences) {
            return;
        }
        self.mode = Mode::Saving;
        self.start(move |_, out| {
            settings::save(preferences.0, preferences.1)?;
            let _ = out.send(Event::Enrollment(Some(preferences)));
            Ok(())
        });
    }

    unsafe fn paint_preview(&self, info: &DRAWITEMSTRUCT) {
        let rect = info.rcItem;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let brush = CreateSolidBrush(COLORREF(0x00372919));
        let Some(frame) = &self.preview else {
            FillRect(info.hDC, &rect, brush);
            let _ = DeleteObject(brush);
            let mut label = wide(if self.mode == Mode::Live {
                "等待摄像头画面"
            } else {
                "打开预览或导入照片"
            });
            label.pop();
            SetBkMode(info.hDC, TRANSPARENT);
            SetTextColor(info.hDC, COLORREF(0x00DACDBC));
            let mut caption = rect;
            DrawTextW(
                info.hDC,
                &mut label,
                &mut caption,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            return;
        };
        let buffer = CreateCompatibleDC(info.hDC);
        let bitmap = CreateCompatibleBitmap(info.hDC, width, height);
        let valid_buffer = !buffer.is_invalid() && !bitmap.is_invalid();
        let target = if valid_buffer { buffer } else { info.hDC };
        let old = if valid_buffer {
            SelectObject(target, bitmap)
        } else {
            HGDIOBJ::default()
        };
        let (left, top) = if valid_buffer {
            (0, 0)
        } else {
            (rect.left, rect.top)
        };
        FillRect(
            target,
            &RECT {
                left,
                top,
                right: left + width,
                bottom: top + height,
            },
            brush,
        );
        let scale = (width as f64 / frame.width as f64).min(height as f64 / frame.height as f64);
        let w = (frame.width as f64 * scale).round() as i32;
        let h = (frame.height as f64 * scale).round() as i32;
        let header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: frame.width,
                biHeight: -frame.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        SetStretchBltMode(target, HALFTONE);
        let _ = SetBrushOrgEx(target, 0, 0, None);
        StretchDIBits(
            target,
            left + (width - w) / 2,
            top + (height - h) / 2,
            w,
            h,
            0,
            0,
            frame.width,
            frame.height,
            Some(frame.pixels.as_ptr().cast()),
            &header,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        // 先离屏合成，再一次性绘制，避免视频更新时闪出底色。
        if valid_buffer {
            let _ = BitBlt(
                info.hDC, rect.left, rect.top, width, height, buffer, 0, 0, SRCCOPY,
            );
            SelectObject(buffer, old);
        }
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(buffer);
        let _ = DeleteObject(brush);
    }
}

unsafe fn pick_photo(window: HWND) -> Result<Option<PathBuf>> {
    let mut path = [0u16; 32768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: window,
        lpstrFilter: w!("照片 (JPEG、PNG)\0*.jpg;*.jpeg;*.png\0"),
        lpstrFile: PWSTR(path.as_mut_ptr()),
        nMaxFile: path.len() as u32,
        lpstrTitle: w!("导入参考照片"),
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_DONTADDTORECENT,
        ..Default::default()
    };
    if GetOpenFileNameW(&mut dialog).as_bool() {
        let length = path
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(path.len());
        return Ok(Some(OsString::from_wide(&path[..length]).into()));
    }
    let error = CommDlgExtendedError();
    if error.0 != 0 {
        bail!("无法打开照片选择窗口（{}）。", error.0);
    }
    Ok(None)
}

unsafe extern "system" fn dialog(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> isize {
    if msg == WM_CLOSE || (msg == WM_COMMAND && wparam.0 == IDCANCEL.0 as usize) {
        let _ = DestroyWindow(window);
        return 1;
    }
    if msg == WM_INITDIALOG {
        SetWindowLongPtrW(window, GWLP_USERDATA, lparam.0);
    }
    let pointer = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut App;
    if pointer.is_null() {
        return 0;
    }
    // 文件选择对话框会重入窗口过程，打开前不借用 App。
    if msg == WM_COMMAND && wparam.0 == IMPORT as usize {
        match pick_photo(window) {
            Ok(Some(path)) => (*pointer).import(window, path),
            Ok(None) => {}
            Err(error) => status(window, "照片导入未完成", &error.to_string()),
        }
        return 1;
    }
    match msg {
        WM_INITDIALOG => (*pointer).init(window),
        WM_TIMER => (*pointer).refresh(window),
        WM_WTSSESSION_CHANGE if wparam.0 == 7 && (*pointer).mode == Mode::Live => {
            // WTS_SESSION_LOCK：释放预览占用的摄像头，让登录界面取帧。
            (*pointer).stop(window);
        }
        WM_COMMAND if wparam.0 >> 16 == 0 => (*pointer).action(window, (wparam.0 & 0xffff) as i32),
        WM_HSCROLL
            if GetDlgItem(window, THRESHOLD)
                .is_ok_and(|control| control.0 as isize == lparam.0) =>
        {
            (*pointer).threshold_changed(window, (wparam.0 & 0xffff) as u32);
        }
        WM_DRAWITEM if wparam.0 as i32 == PREVIEW => {
            (*pointer).paint_preview(&*(lparam.0 as *const DRAWITEMSTRUCT));
        }
        WM_DESTROY => {
            let _ = WTSUnRegisterSessionNotification(window);
            (*pointer).stop.store(true, Ordering::Release);
            let _ = DeleteObject((*pointer).heading);
            PostQuitMessage(0);
        }
        _ => return 0,
    }
    1
}

impl App {
    unsafe fn init(&mut self, window: HWND) {
        if let Ok(instance) = GetModuleHandleW(None) {
            if let Ok(icon) = LoadIconW(instance, PCWSTR(100_usize as *const u16)) {
                for size in [ICON_BIG, ICON_SMALL] {
                    SendMessageW(
                        window,
                        WM_SETICON,
                        WPARAM(size as usize),
                        LPARAM(icon.0 as isize),
                    );
                }
            }
        }
        let mut dimensions = RECT {
            bottom: 16,
            ..Default::default()
        };
        let _ = MapDialogRect(window, &mut dimensions);
        self.heading = CreateFontW(
            -dimensions.bottom,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            0,
            0,
            0,
            0,
            w!("Microsoft YaHei UI"),
        );
        if !self.heading.is_invalid() {
            message(window, 2000, WM_SETFONT, self.heading.0 as usize, 1);
        }
        message(window, PASSWORD, EM_LIMITTEXT, PASSWORD_CAPACITY - 1, 0);
        message(
            window,
            THRESHOLD,
            TBM_SETRANGEMIN,
            0,
            settings::MIN_THRESHOLD as isize,
        );
        message(
            window,
            THRESHOLD,
            TBM_SETRANGEMAX,
            0,
            settings::MAX_THRESHOLD as isize,
        );
        self.set_enrollment(window, None);
        self.controls(window);
        let _ = WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION);
        SetTimer(window, 1, 33, None);
        self.start(|_, out| {
            let enrollment = settings::enrollment();
            if let Ok(saved) = &enrollment {
                let _ = out.send(Event::Enrollment(*saved));
            }
            let cameras = worker::cameras(out);
            enrollment.and(cameras)
        });
    }
}

pub fn run() -> Result<()> {
    let mut app = Box::new(App {
        input: mpsc::channel().1,
        mode: Mode::Loading,
        stop: Arc::default(),
        has_camera: false,
        latest: Arc::default(),
        displayed: None,
        preview: None,
        photo: None,
        pending_import: None,
        enrollment: None,
        threshold: settings::DEFAULT_THRESHOLD,
        boot: true,
        heading: HFONT::default(),
    });
    unsafe {
        let controls = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        };
        if !InitCommonControlsEx(&controls).as_bool() {
            bail!("无法初始化 Windows 界面控件。");
        }
        let window = CreateDialogParamW(
            GetModuleHandleW(None)?,
            PCWSTR(1000_usize as *const u16),
            None,
            Some(dialog),
            LPARAM(ptr::from_mut(app.as_mut()) as isize),
        )
        .context("无法打开窗口")?;
        let _ = ShowWindow(window, SW_SHOW);
        let mut msg = MSG::default();
        loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                0 => return Ok(()),
                -1 => return Err(windows::core::Error::from_win32().into()),
                _ if !IsDialogMessageW(window, &msg).as_bool() => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                _ => {}
            }
        }
    }
}

pub fn show_error(value: &str) {
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wide(value).as_ptr()),
            w!("FaceID"),
            MB_OK | MB_ICONERROR,
        );
    }
}
