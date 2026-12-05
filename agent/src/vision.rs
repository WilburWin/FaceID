use anyhow::{ensure, Context, Result};
use image::{
    imageops::{resize, FilterType},
    RgbImage,
};
use ort::{
    session::{builder::GraphOptimizationLevel, Session, SessionOutputs},
    value::Tensor,
};
use std::path::Path;

const DET_SIZE: u32 = 640;
const FACE_SIZE: usize = 112;
const DET_THRESHOLD: f32 = 0.75;
const NMS_THRESHOLD: f32 = 0.30;
const LANDMARKS: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

pub type Embedding = [f32; 128];

pub struct Vision {
    detector: Session,
    recognizer: Session,
}

impl Vision {
    pub fn new(folder: &Path) -> Result<Self> {
        let runtime = folder.join("onnxruntime.dll");
        ensure!(runtime.is_file(), "找不到 ONNX Runtime，请在发行目录内运行");
        ort::init_from(runtime.to_string_lossy()).commit()?;
        let load = |name: &str| -> Result<Session> {
            Session::builder()?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_intra_threads(2)?
                .commit_from_file(folder.join(name))
                .with_context(|| format!("无法加载 {name}"))
        };
        Ok(Self {
            detector: load("yunet.onnx")?,
            recognizer: load("sface.onnx")?,
        })
    }

    pub fn embedding(&mut self, frame: &RgbImage) -> Result<Option<Embedding>> {
        // YuNet 的 ONNX 模型读取固定的 640 × 640 BGR 输入，右侧和下侧补黑。
        let scale = DET_SIZE as f32 / frame.width().max(frame.height()) as f32;
        let resized = resize(
            frame,
            ((frame.width() as f32 * scale).round() as u32).max(1),
            ((frame.height() as f32 * scale).round() as u32).max(1),
            FilterType::Triangle,
        );
        let size = DET_SIZE as usize;
        let plane = size * size;
        let mut bgr = vec![0.0; plane * 3];
        for (x, y, pixel) in resized.enumerate_pixels() {
            let index = y as usize * size + x as usize;
            bgr[index] = f32::from(pixel[2]);
            bgr[plane + index] = f32::from(pixel[1]);
            bgr[2 * plane + index] = f32::from(pixel[0]);
        }
        let output = self
            .detector
            .run(ort::inputs![Tensor::from_array(([1, 3, size, size], bgr))?])?;
        let Some(face) = single_face(&output)? else {
            return Ok(None);
        };
        let source = face.landmarks.map(|[x, y]| [x / scale, y / scale]);
        let Some(rgb) = aligned_rgb(frame, source) else {
            return Ok(None);
        };
        let output = self.recognizer.run(ort::inputs![Tensor::from_array((
            [1, 3, FACE_SIZE, FACE_SIZE],
            rgb
        ))?])?;
        let mut embedding: Embedding = output[0].try_extract_tensor::<f32>()?.1.try_into()?;
        let norm = similarity(&embedding, &embedding).sqrt();
        if !norm.is_finite() || norm <= f32::EPSILON {
            return Ok(None);
        }
        embedding.iter_mut().for_each(|value| *value /= norm);
        Ok(Some(embedding))
    }
}

pub fn similarity(a: &Embedding, b: &Embedding) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

struct Detection {
    bounds: [f32; 4],
    landmarks: [[f32; 2]; 5],
    score: f32,
}

fn single_face(output: &SessionOutputs<'_>) -> Result<Option<Detection>> {
    let mut faces = Vec::new();
    // YuNet 的每个网格位置预测一个人脸框和五个对齐点。
    for stride in [8, 16, 32] {
        let tensor = |prefix| -> Result<&[f32]> {
            let key = format!("{prefix}_{stride}");
            Ok(output
                .get(&key)
                .with_context(|| format!("YuNet 缺少输出 {key}"))?
                .try_extract_tensor::<f32>()?
                .1)
        };
        let (cls, obj, bbox, kps) = (
            tensor("cls")?,
            tensor("obj")?,
            tensor("bbox")?,
            tensor("kps")?,
        );
        let columns = (DET_SIZE / stride) as usize;
        let cells = columns * columns;
        ensure!(
            (cls.len(), obj.len(), bbox.len(), kps.len()) == (cells, cells, cells * 4, cells * 10),
            "YuNet 输出形状与输入尺寸不匹配"
        );
        for index in 0..cells {
            let score = (cls[index].clamp(0., 1.) * obj[index].clamp(0., 1.)).sqrt();
            if !score.is_finite() || score < DET_THRESHOLD {
                continue;
            }
            let x = (index % columns) as f32;
            let y = (index / columns) as f32;
            let stride = stride as f32;
            let b = &bbox[index * 4..][..4];
            let w = b[2].exp() * stride;
            let h = b[3].exp() * stride;
            faces.push(Detection {
                bounds: [
                    (x + b[0]) * stride - w / 2.,
                    (y + b[1]) * stride - h / 2.,
                    w,
                    h,
                ],
                landmarks: std::array::from_fn(|point| {
                    let offset = index * 10 + point * 2;
                    [(x + kps[offset]) * stride, (y + kps[offset + 1]) * stride]
                }),
                score,
            });
        }
    }
    faces.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut faces = faces.into_iter();
    let Some(best) = faces.next() else {
        return Ok(None);
    };
    // 单人脸模式只需判断最优框之外是否还有未被抑制的人脸。
    Ok((!faces.any(|face| overlap(best.bounds, face.bounds) <= NMS_THRESHOLD)).then_some(best))
}

fn overlap([ax, ay, aw, ah]: [f32; 4], [bx, by, bw, bh]: [f32; 4]) -> f32 {
    let width = ((ax + aw).min(bx + bw) - ax.max(bx)).max(0.);
    let height = ((ay + ah).min(by + bh) - ay.max(by)).max(0.);
    let intersection = width * height;
    intersection / (aw * ah + bw * bh - intersection)
}

fn aligned_rgb(frame: &RgbImage, source: [[f32; 2]; 5]) -> Option<Vec<f32>> {
    // 用五个点拟合目标坐标到原图的相似变换，直接反向采样，得到 SFace 的 RGB 输入。
    let center = |points: [[f32; 2]; 5]| -> [f32; 2] {
        let sum = points
            .into_iter()
            .fold([0., 0.], |[x, y], [px, py]| [x + px, y + py]);
        [sum[0] / 5., sum[1] / 5.]
    };
    let [sx, sy] = center(source);
    let [dx, dy] = center(LANDMARKS);
    let mut a = 0.;
    let mut b = 0.;
    let mut norm = 0.;
    for ([x, y], [u, v]) in LANDMARKS.into_iter().zip(source) {
        let (x, y, u, v) = (x - dx, y - dy, u - sx, v - sy);
        a += x * u + y * v;
        b += x * v - y * u;
        norm += x * x + y * y;
    }
    (a, b) = (a / norm, b / norm);
    let scale = a.hypot(b);
    if !scale.is_finite() || scale < 0.3 {
        return None;
    }
    let plane = FACE_SIZE * FACE_SIZE;
    let mut rgb = vec![0.; 3 * plane];
    for index in 0..plane {
        let x = (index % FACE_SIZE) as f32 - dx;
        let y = (index / FACE_SIZE) as f32 - dy;
        let pixel = bilinear(frame, sx + a * x - b * y, sy + b * x + a * y);
        for channel in 0..3 {
            rgb[channel * plane + index] = pixel[channel];
        }
    }
    Some(rgb)
}

fn bilinear(frame: &RgbImage, x: f32, y: f32) -> [f32; 3] {
    let ix = x.floor() as i64;
    let iy = y.floor() as i64;
    let dx = x - ix as f32;
    let dy = y - iy as f32;
    let pixel = |x: i64, y: i64| {
        frame
            .get_pixel_checked(x as u32, y as u32)
            .map_or([0.; 3], |rgb| rgb.0.map(f32::from))
    };
    let (tl, tr, bl, br) = (
        pixel(ix, iy),
        pixel(ix + 1, iy),
        pixel(ix, iy + 1),
        pixel(ix + 1, iy + 1),
    );
    std::array::from_fn(|c| {
        (tl[c] * (1. - dx) + tr[c] * dx) * (1. - dy) + (bl[c] * (1. - dx) + br[c] * dx) * dy
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires packaged models and two public test photos"]
    fn models_distinguish_faces() -> Result<()> {
        let assets = std::env::var("FACEID_TEST_ASSETS")?;
        let photos = std::env::var("FACEID_TEST_PHOTOS")?;
        let mut vision = Vision::new(Path::new(&assets))?;
        let lena = image::open(Path::new(&photos).join("lena.jpg"))?.to_rgb8();
        let hopper = image::open(Path::new(&photos).join("hopper.jpg"))?.to_rgb8();
        let first = vision.embedding(&lena)?.context("first face missing")?;
        let brighter = image::imageops::brighten(&lena, 20);
        let same = vision
            .embedding(&brighter)?
            .context("altered face missing")?;
        let different = vision.embedding(&hopper)?.context("second face missing")?;
        let threshold = crate::settings::DEFAULT_THRESHOLD as f32 / 100.0;
        let (positive, negative) = (similarity(&first, &same), similarity(&first, &different));
        println!("same face {positive:.3}, different faces {negative:.3}");
        assert!(positive >= threshold);
        assert!(negative < threshold);
        assert!(vision.embedding(&RgbImage::new(640, 480))?.is_none());
        Ok(())
    }
}
