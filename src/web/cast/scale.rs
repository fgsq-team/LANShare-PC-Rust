//! 纯手写的 box（面积平均）缩放，只做投屏需要的一件事：把 4 通道 8 位画面
//! 缩到编码尺寸。
//!
//! 之前用 `fast_image_resize`，它的 SIMD kernel 按「像素类型 × 水平/垂直 ×
//! SSE4.1/AVX2」各生成一份，`Resizer::resize` 又泛型内联 + 运行时按 PixelType
//! 查表，于是我们只用 U8x4 却把全部类型的 kernel 都实例化进了自己的编译单元，
//! 链接进来整整 6 MB（加上它开的 rayon 共 6.04 MB，占 v2.1.0 体积增量的 86%）。
//!
//! 这里只要「任意比例、4 通道」这一个场景，做两趟可分离的 box：
//!
//! 1. 垂直趟：每个目标行按权重把 2~3 个源行合起来。取样数用 `match` 展开成常量，
//!    整行连续读写，u8 读 + u32 累加能被编译成 AVX2 向量指令（2560 宽的一行只要
//!    几十微秒），不需要中间累加缓冲。
//! 2. 水平趟：逐目标像素 gather 源像素。这里把 4 个通道拆成两个 16 位字段
//!    （`0x00FF00FF` 取 0/2 通道，右移 8 位取 1/3 通道），一个 u32 乘法同时算两个
//!    通道；权重用 Q8（同一目标像素的权重和恰好 256），单字段最大 255×256 = 65280，
//!    刚好不溢出 16 位，所以多次累加也不会串到相邻字段。
//!
//! 权重总和定死（Q8 = 256）还有一个好处：不用做除法，也不用担心舍入误差累积。

/// 单轴的一张权重表：目标索引 → 源索引与权重。
struct Taps {
    /// 每个目标索引在 `idx` / `weight` 里的起点。
    start: Vec<u32>,
    /// 每个目标索引的取样个数。
    count: Vec<u8>,
    idx: Vec<u32>,
    /// Q8 定点权重，同一目标索引内总和为 256。
    weight: Vec<u32>,
}

impl Taps {
    fn build(src: u32, dst: u32) -> Self {
        let scale = src as f64 / dst as f64;
        let mut taps = Taps {
            start: Vec::with_capacity(dst as usize),
            count: Vec::with_capacity(dst as usize),
            idx: Vec::with_capacity(dst as usize * 2),
            weight: Vec::with_capacity(dst as usize * 2),
        };
        let mut scratch: Vec<(u32, u32)> = Vec::with_capacity(8);
        for i in 0..dst {
            let a = i as f64 * scale;
            let b = a + scale;
            let first = (a.floor() as u32).min(src - 1);
            let last = ((b.ceil() as u32).max(first + 1)).min(src);
            scratch.clear();
            let total = b - a;
            for k in first..last {
                let lo = (k as f64).max(a);
                let hi = ((k + 1) as f64).min(b);
                let cover = (hi - lo).max(0.0) / total;
                scratch.push((k, (cover * 256.0).round() as u32));
            }
            // 四舍五入会让总和差几个单位，补到权重最大的那一项上。
            let sum: u32 = scratch.iter().map(|&(_, w)| w).sum();
            if let Some(max) = scratch.iter_mut().max_by_key(|p| p.1) {
                if sum > 256 {
                    max.1 -= sum - 256;
                } else {
                    max.1 += 256 - sum;
                }
            }
            taps.start.push(taps.idx.len() as u32);
            taps.count.push(scratch.len() as u8);
            for &(k, w) in &scratch {
                taps.idx.push(k);
                taps.weight.push(w);
            }
        }
        taps
    }

    /// 返回 `i` 号目标像素的（起点, 取样数, 源索引切片, 权重切片）。
    #[inline]
    fn at(&self, i: usize) -> (usize, usize) {
        (self.start[i] as usize, self.count[i] as usize)
    }
}

/// 取一个像素的 4 个通道（小端序下正好拼成一个 u32）。
#[inline]
fn pixel(row: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([row[i], row[i + 1], row[i + 2], row[i + 3]])
}

/// 把一段按行切开的缓冲分给几个线程并行处理；行与行之间没有依赖。
/// 线程数按核数封顶 4：缩放在 33 ms 的帧预算里只占几毫秒，再多开线程
/// 收益有限，反而和编码线程抢核。
fn parallel_rows<F>(total_rows: usize, rows: &mut [u8], stride: usize, f: F)
where
    F: Fn(usize, &mut [u8]) + Sync,
{
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8);
    if threads <= 1 || total_rows < threads * 8 {
        for (i, row) in rows.chunks_mut(stride).enumerate() {
            f(i, row);
        }
        return;
    }
    let per = total_rows.div_ceil(threads);
    std::thread::scope(|scope| {
        for (index, chunk) in rows.chunks_mut(per * stride).enumerate() {
            let f = &f;
            scope.spawn(move || {
                for (offset, row) in chunk.chunks_mut(stride).enumerate() {
                    f(index * per + offset, row);
                }
            });
        }
    });
}

/// 把 4 通道 8 位画面缩到固定尺寸；`scaled` 由调用方直接当编码输入用。
pub(crate) struct BoxScaler {
    width: u32,
    height: u32,
    /// 当前权重表对应的源尺寸，源尺寸变了才重建。
    src_w: u32,
    src_h: u32,
    scaled: Vec<u8>,
    /// 第一趟（垂直）的结果：源宽 × 目标高。
    mid: Vec<u8>,
    xt: Taps,
    yt: Taps,
}

impl BoxScaler {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        BoxScaler {
            width,
            height,
            src_w: 0,
            src_h: 0,
            scaled: vec![0; width as usize * height as usize * 4],
            mid: Vec::new(),
            xt: Taps::build(1, width),
            yt: Taps::build(1, height),
        }
    }

    /// 缩放后的像素缓冲（`width × height × 4`）。
    pub(crate) fn buffer(&self) -> &[u8] {
        &self.scaled
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    fn prepare(&mut self, src_w: u32, src_h: u32) {
        if (src_w, src_h) == (self.src_w, self.src_h) {
            return;
        }
        self.src_w = src_w;
        self.src_h = src_h;
        self.xt = Taps::build(src_w, self.width);
        self.yt = Taps::build(src_h, self.height);
        self.mid = vec![0; src_w as usize * self.height as usize * 4];
    }

    pub(crate) fn resize(&mut self, src_w: u32, src_h: u32, raw: &[u8]) -> Result<(), String> {
        if raw.len() != src_w as usize * src_h as usize * 4 {
            return Err(format!(
                "缩放源缓冲无效：{} 字节，期望 {}x{}x4",
                raw.len(),
                src_w,
                src_h
            ));
        }
        self.prepare(src_w, src_h);
        let stride = src_w as usize * 4;
        let dst_h = self.height as usize;
        let dst_w = self.width as usize;

        // 垂直趟：每个目标行合成 1~3 个源行。整行连续读写、取样数展开成常量，
        // 编译器能把这些循环向量化；行与行无关，按行分给几个线程。
        {
            let yt = &self.yt;
            parallel_rows(dst_h, &mut self.mid, stride, |dy, out| {
                let (base, n) = yt.at(dy);
                let w = &yt.weight[base..base + n];
                let row = |t: usize| -> &[u8] {
                    let idx = yt.idx[base + t] as usize;
                    &raw[idx * stride..(idx + 1) * stride]
                };
                match n {
                    1 => {
                        let (a, w0) = (row(0), w[0]);
                        for i in 0..stride {
                            out[i] = ((a[i] as u32 * w0 + 128) >> 8) as u8;
                        }
                    }
                    2 => {
                        let ((a, b), (w0, w1)) = ((row(0), row(1)), (w[0], w[1]));
                        for i in 0..stride {
                            out[i] = ((a[i] as u32 * w0 + b[i] as u32 * w1 + 128) >> 8) as u8;
                        }
                    }
                    3 => {
                        let ((a, b, c), (w0, w1, w2)) = ((row(0), row(1), row(2)), (w[0], w[1], w[2]));
                        for i in 0..stride {
                            out[i] = ((a[i] as u32 * w0 + b[i] as u32 * w1 + c[i] as u32 * w2 + 128) >> 8) as u8;
                        }
                    }
                    _ => {
                        // 大比例缩放（4K 屏降到 1080p 之类）取样更多，走通用循环。
                        for i in 0..stride {
                            let mut sum = 0u32;
                            for t in 0..n {
                                sum += row(t)[i] as u32 * w[t];
                            }
                            out[i] = ((sum + 128) >> 8) as u8;
                        }
                    }
                }
            });
        }

        // 水平趟：4 通道压成 2 个 16 位字段，一个乘法算两路（见文件头注释）。
        {
            let xt = &self.xt;
            let mid = &self.mid;
            parallel_rows(dst_h, &mut self.scaled, dst_w * 4, |dy, out| {
                let row = &mid[dy * stride..(dy + 1) * stride];
                for dx in 0..dst_w {
                    let (base, n) = xt.at(dx);
                    let weight = &xt.weight[base..base + n];
                    let mut lo = 0u32;
                    let mut hi = 0u32;
                    match n {
                        // 取样数只有 1~3 的常见比例（1:1、4:3、3:2、2:1…）展开，
                        // 省掉内层循环的计数器与每次的越界检查。
                        1 => {
                            let i = xt.idx[base] as usize * 4;
                            let px = pixel(row, i);
                            lo = (px & 0x00FF_00FF) * weight[0];
                            hi = ((px >> 8) & 0x00FF_00FF) * weight[0];
                        }
                        2 => {
                            let (i0, i1) = (xt.idx[base] as usize * 4, xt.idx[base + 1] as usize * 4);
                            let (p0, p1) = (pixel(row, i0), pixel(row, i1));
                            lo = (p0 & 0x00FF_00FF) * weight[0] + (p1 & 0x00FF_00FF) * weight[1];
                            hi = ((p0 >> 8) & 0x00FF_00FF) * weight[0] + ((p1 >> 8) & 0x00FF_00FF) * weight[1];
                        }
                        3 => {
                            let (i0, i1, i2) = (
                                xt.idx[base] as usize * 4,
                                xt.idx[base + 1] as usize * 4,
                                xt.idx[base + 2] as usize * 4,
                            );
                            let (p0, p1, p2) = (pixel(row, i0), pixel(row, i1), pixel(row, i2));
                            lo = (p0 & 0x00FF_00FF) * weight[0]
                                + (p1 & 0x00FF_00FF) * weight[1]
                                + (p2 & 0x00FF_00FF) * weight[2];
                            hi = ((p0 >> 8) & 0x00FF_00FF) * weight[0]
                                + ((p1 >> 8) & 0x00FF_00FF) * weight[1]
                                + ((p2 >> 8) & 0x00FF_00FF) * weight[2];
                        }
                        _ => {
                            for t in 0..n {
                                let i = xt.idx[base + t] as usize * 4;
                                let px = pixel(row, i);
                                lo += (px & 0x00FF_00FF) * weight[t];
                                hi += ((px >> 8) & 0x00FF_00FF) * weight[t];
                            }
                        }
                    }
                    // 每个 16 位字段都是「权值和 256」的加权和，最大 65280，
                    // 加 128 做四舍五入也不会进位到相邻字段。
                    let lo = lo.wrapping_add(0x0080_0080);
                    let hi = hi.wrapping_add(0x0080_0080);
                    let o = dx * 4;
                    out[o] = (lo >> 8) as u8;
                    out[o + 1] = (hi >> 8) as u8;
                    out[o + 2] = (lo >> 24) as u8;
                    out[o + 3] = (hi >> 24) as u8;
                }
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 纯色缩放到任意尺寸都应当保持原色（验证权重归一化）。
    #[test]
    fn solid_color_survives_any_ratio() {
        for (sw, sh, dw, dh) in [(2560, 1440, 1920, 1080), (1920, 1080, 1280, 720), (640, 480, 1280, 960), (37, 23, 19, 11)] {
            let mut scaler = BoxScaler::new(dw, dh);
            let raw = vec![17u8; (sw * sh * 4) as usize];
            scaler.resize(sw, sh, &raw).unwrap();
            assert!(scaler.buffer().iter().all(|&v| v == 17), "{sw}x{sh} -> {dw}x{dh} 纯色不守恒");
        }
    }

    /// 4 个通道必须各自独立，不能串色。
    #[test]
    fn channels_stay_separate() {
        let mut scaler = BoxScaler::new(2, 2);
        let mut raw = Vec::new();
        for _ in 0..4 {
            raw.extend_from_slice(&[10, 20, 30, 250]);
        }
        scaler.resize(2, 2, &raw).unwrap();
        assert_eq!(scaler.buffer(), &[10, 20, 30, 250].repeat(4));
    }

    /// 黑白棋盘降一半，应当变成均匀的灰（box 平均而不是抽样）。
    #[test]
    fn checkerboard_averages_to_gray() {
        let (sw, sh) = (8u32, 8u32);
        let mut raw = vec![0u8; (sw * sh * 4) as usize];
        for y in 0..sh {
            for x in 0..sw {
                let v = if (x + y) % 2 == 0 { 0 } else { 200 };
                let i = ((y * sw + x) * 4) as usize;
                raw[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let mut scaler = BoxScaler::new(4, 4);
        scaler.resize(sw, sh, &raw).unwrap();
        for px in scaler.buffer().chunks_exact(4) {
            assert!((px[0] as i32 - 100).abs() <= 1, "平均后应为 100，实际 {}", px[0]);
            assert_eq!(px[3], 255);
        }
    }

    /// 源尺寸中途变化（显示器切换 / 分辨率变更）要能重建权重表并继续工作。
    #[test]
    fn rebuilds_when_source_size_changes() {
        let mut scaler = BoxScaler::new(320, 180);
        let first = vec![90u8; 640 * 360 * 4];
        scaler.resize(640, 360, &first).unwrap();
        assert_eq!(scaler.buffer()[0], 90);
        let second = vec![200u8; 1280 * 720 * 4];
        scaler.resize(1280, 720, &second).unwrap();
        assert_eq!(scaler.buffer()[0], 200);
        assert_eq!(scaler.buffer().len(), 320 * 180 * 4);
    }

    /// 缓冲长度对不上要报错，而不是越界读。
    #[test]
    fn rejects_wrong_buffer_size() {
        let mut scaler = BoxScaler::new(320, 180);
        assert!(scaler.resize(640, 360, &[0u8; 16]).is_err());
    }
}
