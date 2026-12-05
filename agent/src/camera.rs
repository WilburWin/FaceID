use anyhow::{ensure, Context, Result};
use image::{Rgb, RgbImage};
use std::{ptr, slice};
use windows::{
    core::{Interface, GUID, PWSTR},
    Win32::{
        Media::MediaFoundation::*,
        System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
    },
};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

pub struct MediaFoundation;

impl MediaFoundation {
    pub fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(error.into());
            }
        }
        Ok(Self)
    }

    pub fn names(&self) -> Result<Vec<String>> {
        devices()?
            .iter()
            .map(|device| device_string(device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME))
            .collect()
    }

    pub fn device_id(&self, index: u32) -> Result<String> {
        device_string(
            &device_at(index)?,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        )
    }

    pub fn open(&self, index: u32) -> Result<Camera<'_>> {
        self.open_device(device_at(index)?)
    }

    pub fn open_by_id(&self, id: &str) -> Result<Camera<'_>> {
        let device = devices()?
            .into_iter()
            .find(|device| {
                device_string(
                    device,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                .is_ok_and(|link| link.eq_ignore_ascii_case(id))
            })
            .context("找不到已录入的摄像头。")?;
        self.open_device(device)
    }

    fn open_device(&self, device: IMFActivate) -> Result<Camera<'_>> {
        unsafe {
            let source = Source(
                device
                    .ActivateObject()
                    .context("无法打开摄像头，请检查隐私权限和占用情况")?,
            );
            let settings = attributes()?;
            settings.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            settings.SetUINT32(&MF_SOURCE_READER_DISCONNECT_MEDIASOURCE_ON_SHUTDOWN, 1)?;
            let reader = MFCreateSourceReaderFromMediaSource(&source.0, &settings)?;
            let format = MFCreateMediaType()?;
            format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            format.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            select_format(&reader, &format)?;
            let mut camera = Camera {
                reader,
                _source: source,
                _media: self,
                width: 0,
                height: 0,
                stride: 0,
            };
            camera.update_format()?;
            Ok(camera)
        }
    }
}

fn device_at(index: u32) -> Result<IMFActivate> {
    devices()?
        .into_iter()
        .nth(index as usize)
        .context("找不到该编号的摄像头")
}

fn device_string(device: &IMFActivate, key: &GUID) -> Result<String> {
    unsafe {
        let mut value = PWSTR::null();
        let mut length = 0;
        device.GetAllocatedString(key, &mut value, &mut length)?;
        let text = value.to_string();
        CoTaskMemFree(Some(value.0.cast()));
        Ok(text?)
    }
}

unsafe fn select_format(reader: &IMFSourceReader, output: &IMFMediaType) -> Result<()> {
    let mut modes = Vec::new();
    for index in 0.. {
        let Ok(native) = reader.GetNativeMediaType(VIDEO, index) else {
            break;
        };
        let Ok(size) = native.GetUINT64(&MF_MT_FRAME_SIZE) else {
            continue;
        };
        let (width, height) = (size >> 32, u64::from(size as u32));
        if width == 0 || height == 0 || width * height > 1920 * 1080 {
            continue;
        }
        let rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
        let fps = (rate >> 32) / u64::from((rate as u32).max(1));
        // 流畅模式优先，其次选最高分辨率。高于 1080p 的模式留给驱动默认回退。
        modes.push(((fps >= 20, width * height, fps.min(30)), size, native));
    }
    modes.sort_by_key(|mode| std::cmp::Reverse(mode.0));
    for (_, size, native) in modes {
        output.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        if reader.SetCurrentMediaType(VIDEO, None, &native).is_ok()
            && reader.SetCurrentMediaType(VIDEO, None, output).is_ok()
        {
            return Ok(());
        }
    }
    let _ = output.DeleteItem(&MF_MT_FRAME_SIZE);
    reader
        .SetCurrentMediaType(VIDEO, None, output)
        .context("摄像头无法输出 RGB 画面")
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

struct Source(IMFMediaSource);

impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Shutdown();
        }
    }
}

pub struct Camera<'a> {
    // 字段按顺序释放，先释放读取器，再关闭其底层设备。
    reader: IMFSourceReader,
    _source: Source,
    _media: &'a MediaFoundation,
    width: u32,
    height: u32,
    stride: i32,
}

impl Camera<'_> {
    fn update_format(&mut self) -> Result<()> {
        unsafe {
            let format = self.reader.GetCurrentMediaType(VIDEO)?;
            ensure!(
                format.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_RGB32,
                "摄像头输出格式已变化"
            );
            let size = format.GetUINT64(&MF_MT_FRAME_SIZE)?;
            self.width = (size >> 32) as u32;
            self.height = size as u32;
            ensure!(self.width != 0 && self.height != 0, "摄像头返回空画面");
            self.stride = match format.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
                Ok(stride) => stride as i32,
                Err(_) => MFGetStrideForBitmapInfoHeader(MFVideoFormat_RGB32.data1, self.width)?,
            };
        }
        Ok(())
    }

    pub fn frame(&mut self) -> Result<Option<RgbImage>> {
        let mut flags = 0;
        let mut sample = None;
        unsafe {
            self.reader
                .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            ensure!(
                flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 == 0,
                "摄像头已停止输出"
            );
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.update_format()?;
            }
            let Some(sample) = sample else {
                return Ok(None);
            };
            let buffer = sample.ConvertToContiguousBuffer()?;
            if let Ok(surface) = buffer.cast::<IMF2DBuffer>() {
                let mut pixels = ptr::null_mut();
                let mut stride = 0;
                surface.Lock2D(&mut pixels, &mut stride)?;
                let result = self.rgb(pixels, stride);
                surface.Unlock2D()?;
                return result.map(Some);
            }
            let mut pixels = ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut pixels, None, Some(&mut length))?;
            let result = self.read_contiguous(pixels, length as usize);
            buffer.Unlock()?;
            result.map(Some)
        }
    }

    unsafe fn read_contiguous(&self, pixels: *mut u8, length: usize) -> Result<RgbImage> {
        let offset = self.stride.unsigned_abs() as usize * (self.height - 1) as usize;
        ensure!(
            !pixels.is_null() && length >= offset + self.width as usize * 4,
            "摄像头帧缓冲区过短"
        );
        // 常规缓冲区指向最低地址，负步长表示首行存储在缓冲区末端。
        let top = if self.stride < 0 {
            pixels.add(offset)
        } else {
            pixels
        };
        self.rgb(top, self.stride)
    }

    unsafe fn rgb(&self, top: *const u8, stride: i32) -> Result<RgbImage> {
        let row_bytes = self.width as usize * 4;
        ensure!(
            !top.is_null() && stride.unsigned_abs() as usize >= row_bytes,
            "摄像头步长无效"
        );
        let mut frame = RgbImage::new(self.width, self.height);
        for (y, row) in frame.rows_mut().enumerate() {
            let source = slice::from_raw_parts(top.offset(y as isize * stride as isize), row_bytes);
            for (pixel, bgra) in row.zip(source.as_chunks::<4>().0) {
                *pixel = Rgb([bgra[2], bgra[1], bgra[0]]);
            }
        }
        Ok(frame)
    }
}

fn attributes() -> Result<IMFAttributes> {
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, 2)? };
    attributes.context("Media Foundation 未返回配置对象")
}

fn devices() -> Result<Vec<IMFActivate>> {
    let settings = attributes()?;
    unsafe {
        settings.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        let mut entries = ptr::null_mut();
        let mut count = 0;
        MFEnumDeviceSources(&settings, &mut entries, &mut count)?;
        let devices = (0..count as usize)
            .filter_map(|index| entries.add(index).read())
            .collect();
        CoTaskMemFree(Some(entries.cast()));
        Ok(devices)
    }
}
