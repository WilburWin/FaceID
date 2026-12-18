use crate::{
    camera::MediaFoundation,
    settings,
    tuning::Tuning,
    vision::{similarity, Embedding, Vision},
};
use anyhow::{ensure, Context, Result};
use faceid_shared::{call, Enrollment, Password, ENROLL, TEMPLATES};
use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const SCAN_TIME: Duration = Duration::from_secs(6);
const ENROLLMENT_THRESHOLD: f32 = 0.50;

// 预览只保留最新帧。窗口重绘慢时丢掉旧帧，避免排队和预览延迟。
pub type LiveFrame = Arc<Mutex<Option<Arc<RgbImage>>>>;

pub enum Event {
    Cameras(Vec<String>),
    Photo(Arc<RgbImage>),
    LiveFormat(u32, u32),
    Status(&'static str, &'static str),
    Enrollment(Option<(u8, bool)>),
    Done(Result<()>),
}

pub fn cameras(out: &Sender<Event>) -> Result<()> {
    let names = MediaFoundation::new()?.names()?;
    ensure!(
        !names.is_empty(),
        "未找到摄像头。请连接摄像头后重新打开 FaceID。"
    );
    let _ = out.send(Event::Cameras(names));
    Ok(())
}

pub fn live(index: u32, stop: &AtomicBool, out: &Sender<Event>, latest: &LiveFrame) -> Result<()> {
    let media = MediaFoundation::new()?;
    let mut camera = media.open(index)?;
    let mut last_frame = Instant::now();
    let mut dimensions = (0, 0);
    while !stopping(stop) {
        let Some(frame) = camera.frame()? else {
            ensure!(last_frame.elapsed() < SCAN_TIME, "等待摄像头画面超时。");
            continue;
        };
        last_frame = Instant::now();
        if dimensions != frame.dimensions() {
            dimensions = frame.dimensions();
            let _ = out.send(Event::LiveFormat(dimensions.0, dimensions.1));
        }
        *latest.lock().unwrap() = Some(Arc::new(frame));
    }
    Ok(())
}

pub fn import_photo(path: &Path, out: &Sender<Event>) -> Result<()> {
    let mut image = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(192 * 1024 * 1024);
    image.limits(limits);
    let mut decoder = image
        .into_decoder()
        .context("请选择有效的 JPEG 或 PNG 照片。")?;
    let orientation = decoder.orientation()?;
    let mut photo = DynamicImage::from_decoder(decoder).context("无法读取这张照片。")?;
    photo.apply_orientation(orientation);
    let photo = photo.resize(1920, 1920, FilterType::Triangle).into_rgb8();
    let _ = out.send(Event::Photo(Arc::new(photo)));
    Ok(())
}

pub fn arm(
    index: u32,
    password: Password,
    photo: Option<Arc<RgbImage>>,
    preferences: (u8, bool),
    stop: &AtomicBool,
    out: &Sender<Event>,
) -> Result<()> {
    let mut vision = Vision::new(&settings::model_folder()?)?;
    let media = MediaFoundation::new()?;
    let camera = media.device_id(index)?;
    let samples = if let Some(photo) = photo {
        vec![vision
            .embedding(&photo)?
            .context("参考照片中需要有一张清晰、正面的人脸。")?]
    } else {
        enroll(&media, &mut vision, &camera, stop, out)?
    };
    if stopping(stop) {
        return Ok(());
    }

    status(out, "正在保存录入", "Windows 正在验证本地账户密码。");
    let (threshold, boot) = preferences;
    let enrollment = Enrollment {
        password,
        threshold,
        boot,
        camera,
        templates: samples,
    };
    call(ENROLL, &enrollment.encode(), Duration::from_secs(5))?;
    let _ = out.send(Event::Enrollment(Some(preferences)));
    Ok(())
}

pub fn recognize(
    media: &MediaFoundation,
    vision: &mut Vision,
    enrollment: &Enrollment,
    stop: &AtomicBool,
) -> Result<bool> {
    let mut matched = 0;
    let minimum = f32::from(enrollment.threshold) / 100.0;
    let mut tuning = Tuning::load(&enrollment.camera);
    let result = scan(
        media,
        vision,
        &enrollment.camera,
        stop,
        Some(&mut tuning),
        |embedding| {
            let matches = embedding.is_some_and(|face| {
                enrollment
                    .templates
                    .iter()
                    .any(|sample| similarity(sample, &face) >= minimum)
            });
            matched = if matches { matched + 1 } else { 0 };
            matched == TEMPLATES
        },
    );
    if !stopping(stop) {
        tuning.finish(&enrollment.camera, result.as_ref().ok().copied().flatten());
    }
    Ok(result?.is_some())
}

fn enroll(
    media: &MediaFoundation,
    vision: &mut Vision,
    camera: &str,
    stop: &AtomicBool,
    out: &Sender<Event>,
) -> Result<Vec<Embedding>> {
    status(out, "正在录入", "请正视摄像头，画面中只留一张脸。");
    let mut samples: Vec<Embedding> = Vec::with_capacity(TEMPLATES);
    let enrolled = scan(media, vision, camera, stop, None, |embedding| {
        let Some(embedding) = embedding else {
            samples.clear();
            return false;
        };
        if samples
            .first()
            .is_some_and(|first| similarity(first, &embedding) < ENROLLMENT_THRESHOLD)
        {
            samples.clear();
        }
        samples.push(embedding);
        samples.len() == TEMPLATES
    })
    .context("录入失败。请检查摄像头是否被占用。")?;
    ensure!(
        enrolled.is_some() || stopping(stop),
        "录入超时。请在光线充足处正视摄像头后重试。"
    );
    Ok(samples)
}

fn stopping(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Acquire)
}

fn status(out: &Sender<Event>, title: &'static str, detail: &'static str) {
    let _ = out.send(Event::Status(title, detail));
}

fn scan(
    media: &MediaFoundation,
    vision: &mut Vision,
    camera: &str,
    stop: &AtomicBool,
    tuning: Option<&mut Tuning>,
    mut test: impl FnMut(Option<Embedding>) -> bool,
) -> Result<Option<Duration>> {
    let start = Instant::now();
    let deadline = start + SCAN_TIME;
    let mut camera = media.open_by_id(camera, tuning)?;
    let mut startup = None;
    let mut recent = [Duration::ZERO; TEMPLATES];
    let mut previous = start;
    while !stopping(stop) && Instant::now() < deadline {
        let Some(frame) = camera.frame()? else {
            continue;
        };
        // 只统计启动到首帧和最后连续命中的三帧，剔除等人靠近的时间。
        if startup.is_none() {
            previous = Instant::now();
            startup = Some(previous - start);
        }
        let done = test(vision.embedding(&frame)?);
        let now = Instant::now();
        recent.rotate_left(1);
        recent[TEMPLATES - 1] = now - previous;
        previous = now;
        if done {
            return Ok(Some(
                startup.unwrap_or_default() + recent.iter().sum::<Duration>(),
            ));
        }
    }
    Ok(None)
}
