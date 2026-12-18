//! 只学习摄像头的性能。缓存损坏、设备变化或驱动拒绝格式时重新枚举。
use faceid_shared::Profile;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mode {
    pub index: u32,
    pub signature: u64,
}

pub fn fingerprint(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[derive(Default)]
pub struct Tuning {
    modes: [Option<Mode>; 2],
    // 首帧启动和连续三帧匹配的总耗时，单位为微秒。
    cost: [u64; 2],
    runs: u64,
    retry_primary: bool,
}

impl Tuning {
    pub fn load(camera: &str) -> Self {
        Profile::camera_stats()
            .and_then(|bytes| Self::decode(camera, &bytes))
            .unwrap_or_default()
    }

    pub fn preferred(&self) -> Option<Mode> {
        self.modes[self.choose()]
    }

    pub fn reset(&mut self, primary: Mode, alternative: Option<Mode>) {
        *self = Self {
            modes: [Some(primary), alternative],
            ..Self::default()
        };
    }

    // 两种格式各取两次样本，此后每 16 次复测一次较慢的格式。
    fn choose(&self) -> usize {
        if self.retry_primary || self.modes[1].is_none() {
            return 0;
        }
        if self.cost[1] == 0 && self.cost[0] > 0 {
            return 1;
        }
        if self.runs < 4 {
            return (self.runs % 2) as usize;
        }
        let faster = usize::from(self.cost[1] < self.cost[0]);
        if self.runs.is_multiple_of(16) {
            1 - faster
        } else {
            faster
        }
    }

    fn observe(&mut self, elapsed: Option<Duration>) {
        let Some(elapsed) = elapsed else {
            // 无人出镜也会超时。下一轮用原高清模式，保留已学到的耗时。
            self.retry_primary = true;
            return;
        };
        let sample = elapsed.as_micros().clamp(1, 6_000_000) as u64;
        let index = self.choose();
        let cost = &mut self.cost[index];
        // 最近一轮占 1/4，降低偶尔的系统负载波动对选择的影响。
        *cost = if *cost == 0 {
            sample
        } else {
            (3 * *cost + sample) / 4
        };
        self.runs = self.runs.saturating_add(1);
        self.retry_primary = false;
    }

    pub fn finish(&mut self, camera: &str, elapsed: Option<Duration>) {
        if self.modes[0].is_none() {
            Profile::clear_camera_stats();
            return;
        }
        if elapsed.is_none() && self.choose() == 0 {
            return;
        }
        self.observe(elapsed);
        Profile::save_camera_stats(&self.encode(camera));
    }

    // 固定长度、独立于录入数据。每次使用前还要核对驱动实际返回的格式。
    fn encode(&self, camera: &str) -> Vec<u8> {
        let mut words = vec![
            fingerprint(camera),
            self.runs,
            u64::from(self.retry_primary),
        ];
        for (mode, cost) in self.modes.iter().zip(self.cost) {
            words.extend([
                mode.map_or(u64::MAX, |m| m.index.into()),
                mode.map_or(0, |m| m.signature),
                cost,
            ]);
        }
        words.into_iter().flat_map(u64::to_le_bytes).collect()
    }

    fn decode(camera: &str, bytes: &[u8]) -> Option<Self> {
        let (words, tail) = bytes.as_chunks::<8>();
        let words: &[[u8; 8]; 9] = words.try_into().ok()?;
        let [id, runs, retry, a, sig_a, cost_a, b, sig_b, cost_b] = words.map(u64::from_le_bytes);
        if !tail.is_empty()
            || id != fingerprint(camera)
            || retry > 1
            || runs == 0
            || !(1..=6_000_000).contains(&cost_a)
            || cost_b > 6_000_000
        {
            return None;
        }
        let primary = Mode {
            index: a.try_into().ok()?,
            signature: sig_a,
        };
        let alternative = if b == u64::MAX {
            None
        } else {
            if a == b {
                return None;
            }
            Some(Mode {
                index: b.try_into().ok()?,
                signature: sig_b,
            })
        };
        Some(Self {
            modes: [Some(primary), alternative],
            cost: [cost_a, cost_b],
            runs,
            retry_primary: retry == 1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const HD: Mode = Mode {
        index: 2,
        signature: 100,
    };
    const FAST: Mode = Mode {
        index: 7,
        signature: 200,
    };

    #[test]
    #[ignore = "requires a local webcam, reads and discards three frames per run"]
    fn measure_camera_startup() -> anyhow::Result<()> {
        use crate::camera::MediaFoundation;
        use std::time::Instant;
        let media = MediaFoundation::new()?;
        let id = media.device_id(0)?;
        let mut tuning = Tuning::default();
        for run in 1..=6 {
            let start = Instant::now();
            let mut camera = media.open_by_id(&id, Some(&mut tuning))?;
            let opened = start.elapsed();
            let mut times = [Duration::ZERO; 3];
            let mut dimensions = (0, 0);
            for time in &mut times {
                loop {
                    anyhow::ensure!(start.elapsed() < Duration::from_secs(6), "camera timed out");
                    if let Some(frame) = camera.frame()? {
                        dimensions = frame.dimensions();
                        *time = start.elapsed();
                        break;
                    }
                }
            }
            println!("run {run}: {dimensions:?}, open {opened:?}, frames {times:?}");
            tuning.observe(Some(times[2]));
        }
        Ok(())
    }

    #[test]
    fn learns_across_restarts_and_rechecks_the_slower_mode() {
        let mut tuning = Tuning::default();
        tuning.reset(HD, Some(FAST));
        for run in 0..17 {
            let expected = if matches!(run, 0 | 2 | 16) { HD } else { FAST };
            assert_eq!(tuning.preferred(), Some(expected));
            tuning.observe(Some(Duration::from_millis(if expected == HD {
                520
            } else {
                360
            })));
            tuning = Tuning::decode("camera", &tuning.encode("camera")).unwrap();
        }
        assert_eq!(tuning.preferred(), Some(FAST));
    }

    #[test]
    fn timeout_retries_primary_without_losing_history() {
        let mut tuning = Tuning::default();
        tuning.reset(HD, Some(FAST));
        tuning.observe(Some(Duration::from_millis(500)));
        tuning.observe(None);
        let mut loaded = Tuning::decode("one", &tuning.encode("one")).unwrap();
        assert_eq!(loaded.preferred(), Some(HD));
        loaded.observe(Some(Duration::from_millis(500)));
        assert_eq!(loaded.preferred(), Some(FAST));
        assert_eq!(loaded.cost[0], 500_000);
    }

    #[test]
    fn invalid_or_foreign_cache_is_ignored() {
        let mut tuning = Tuning::default();
        tuning.reset(HD, None);
        tuning.observe(Some(Duration::from_millis(300)));
        let data = tuning.encode("one");
        assert_eq!(Tuning::decode("one", &data).unwrap().preferred(), Some(HD));
        assert!(Tuning::decode("two", &data).is_none());
        assert!(Tuning::decode("one", &data[..71]).is_none());
        assert!(Tuning::decode("one", &[255; 72]).is_none());
    }
}
