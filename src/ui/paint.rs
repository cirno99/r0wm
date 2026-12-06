//! bar 与标题条共用的文字光栅化 / 内存位图底座。
//!
//! 合成器自绘的界面都是「cosmic-text 光栅化到 ARGB 内存位图，再交给渲染器
//! 当纹理导入」这一条路。字体、行高、缩放的处理集中在这里，bar 与标题条
//! 只负责排版与配色，避免两份字体栈各自漂移。

use std::sync::{Arc, Mutex};

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Wrap,
    fontdb,
};

use super::status::Color;

/// 字形位图缓存条目上限；超出即清空重建。
const GLYPH_CACHE_MAX: usize = 4096;

/// 整个合成器共享的字体栈。
///
/// 每套 `FontSystem` 都会把自己用到的字体整份映射进内存，多个 `Painter` 各建
/// 一套就会成倍放大字体占用；字形缓存（`SwashCache`）同理。这里只保留一份，
/// 由所有 `Painter` 通过 `Arc` 共享。只在主线程使用，用 `Mutex` 只是为了
/// 让 `State` 保持 `Send`，锁竞争可以忽略。
pub struct Fonts {
    font_system: FontSystem,
    cache: SwashCache,
    /// fontconfig 的 monospace 别名解析到的具体族名。
    monospace: Option<String>,
}

impl Fonts {
    fn new() -> Self {
        let font_system = FontSystem::new();
        let monospace = resolve_monospace(font_system.db());
        Self {
            font_system,
            cache: SwashCache::new(),
            monospace,
        }
    }

    /// 建一份共享字体栈；合成器全局只该调一次。
    pub fn shared() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::new()))
    }
}

/// 把 fontconfig 的 monospace 别名解析成具体族名。
///
/// 直接用 `Family::Monospace` 时，cosmic-text 为了给每个词打分配对**所有**
/// 等宽字体，把每个字体文件都整份 `mmap` 进来（本机 16 个 Maple face 全中招）。
/// 换成解析后的具体族名，只有真的缺字时才按需回退。
fn resolve_monospace(db: &fontdb::Database) -> Option<String> {
    if let Some(name) = query_monospace(db) {
        return Some(name);
    }
    // fontdb 从 fontconfig 读到的偏好族可能没装（本机是 Noto Sans Mono）。
    // 这时退回复刻 cosmic-text 自己的挑法：等宽 + 字重最接近 400 + 最小 id，
    // 对纯拉丁文本选出来的就是同一个 face，但不必把所有等宽字体都加载一遍。
    let id = db
        .faces()
        .filter(|face| face.monospaced)
        .min_by_key(|face| {
            let diff = face.weight.0.abs_diff(fontdb::Weight::NORMAL.0);
            (diff, face.id)
        })?
        .id;
    db.face(id)?.families.first().map(|(name, _)| name.clone())
}

/// fontconfig 的 monospace 偏好族，若已安装则返回其具体族名。
fn query_monospace(db: &fontdb::Database) -> Option<String> {
    let id = db.query(&fontdb::Query {
        families: &[fontdb::Family::Monospace],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    })?;
    db.face(id)?.families.first().map(|(name, _)| name.clone())
}

/// 一套字体设置 + 共享字体栈句柄。
pub struct Painter {
    font_size: f32,
    line_height: f32,
    /// 具体字体族名；只有连 monospace 都解析不到时才为 `None`。
    family: Option<String>,
    scale: f64,
    fonts: Arc<Mutex<Fonts>>,
    /// 上一次量过的文本与宽度：bar 的排版普遍是「先量宽、紧接着画」，
    /// 留着这一条就能省掉重复的 shaping。缩放变了就作废。
    measured: Option<(String, i32)>,
    /// 复用同一个 shaping buffer，避免每次绘制都新建 `Buffer`。
    buffer: Buffer,
    /// `buffer` 里当前已经排好的文本；与 `measured` 分开是因为
    /// `draw_text` 也可能不经过 `text_width` 直接调用。
    shaped: Option<String>,
}

impl Painter {
    pub fn new(
        font_size: f32,
        line_height: f32,
        family: Option<String>,
        fonts: Arc<Mutex<Fonts>>,
    ) -> Self {
        let family = match family {
            Some(name) => Some(name),
            None => fonts.lock().unwrap().monospace.clone(),
        };
        let buffer = {
            let mut fonts = fonts.lock().unwrap();
            Buffer::new(&mut fonts.font_system, Metrics::new(font_size, line_height))
        };
        Self {
            font_size,
            line_height,
            family,
            scale: 1.0,
            fonts,
            measured: None,
            buffer,
            shaped: None,
        }
    }

    pub fn line_height(&self) -> f32 {
        self.line_height
    }

    /// 当前输出缩放（命中测试要把逻辑坐标换成位图物理像素）。
    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// 当前输出缩放；文字按物理像素光栅化，位图坐标也是物理像素。
    pub fn set_scale(&mut self, scale: f64) {
        if self.scale != scale {
            self.measured = None;
            self.shaped = None;
        }
        self.scale = scale;
    }

    /// 一排文字的物理像素宽度。
    pub fn text_width(&mut self, text: &str) -> i32 {
        if let Some((cached, width)) = &self.measured
            && cached == text
        {
            return *width;
        }
        self.shape_text(text);
        let width = self
            .buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0f32, f32::max);
        let width = width.ceil() as i32;
        self.measured = Some((text.to_owned(), width));
        width
    }

    /// 确保复用 buffer 里排的是 `text`；同一段文本连续量宽 + 绘制只 shaping 一次。
    fn shape_text(&mut self, text: &str) {
        if self.shaped.as_deref() == Some(text) {
            return;
        }
        let px = self.font_size * self.scale as f32;
        let metrics = Metrics::new(px, self.line_height * self.scale as f32);
        let attrs = match self.family.as_deref() {
            Some(name) => Attrs::new().family(Family::Name(name)),
            None => Attrs::new().family(Family::Monospace),
        };
        {
            let mut fonts = self.fonts.lock().unwrap();
            self.buffer.set_metrics_and_size(metrics, None, None);
            self.buffer.set_wrap(Wrap::None);
            self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
            self.buffer
                .shape_until_scroll(&mut fonts.font_system, false);
        }
        self.shaped = Some(text.to_owned());
    }

    /// 把 `text` 画到 (x, y) 起点，超出 `clip` 的像素丢弃（标题截断靠这个）。
    pub fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: i32,
        y: i32,
        clip: (i32, i32),
        color: Color,
    ) {
        self.shape_text(text);
        let color = TextColor::rgba(color[0], color[1], color[2], color[3]);
        let mut fonts = self.fonts.lock().unwrap();
        let Fonts {
            font_system, cache, ..
        } = &mut *fonts;
        let buffer = &mut self.buffer;
        // cosmic-text 的字形位图缓存没有逐项淘汰，长会话里状态文本/标题一直在变，
        // 这里给个上限，超了就整体清空（重建一次比一直涨好）。
        if cache.image_cache.len() >= GLYPH_CACHE_MAX {
            cache.image_cache.clear();
        }
        buffer.draw(font_system, cache, color, |gx, gy, w, h, pixel| {
            pixmap.blend(gx + x, gy + y, w, h, pixel, clip);
        });
    }
}

/// ARGB8888（内存字节序 B,G,R,A）的简单画布。
pub struct Pixmap {
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

impl Pixmap {
    /// 导出成 P6 PPM（调试用；`R0WM_BAR_DUMP=/tmp/bar.ppm` 时合成器会写它）。
    pub fn to_ppm(&self) -> Vec<u8> {
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        out.reserve((self.width * self.height * 3) as usize);
        for px in self.data.as_chunks::<4>().0 {
            out.extend_from_slice(&[px[2], px[1], px[0]]);
        }
        out
    }

    pub fn new(width: i32, height: i32, bg: [u8; 3]) -> Self {
        // 负数尺寸按 0 处理，避免 `as usize` 变成天文数字。
        let len = width.max(0) as usize * height.max(0) as usize * 4;
        let mut pixmap = Self {
            width,
            height,
            data: vec![0; len],
        };
        pixmap.clear(bg);
        pixmap
    }

    /// 用底色铺满整张画布；复用的位图每次重建前先清屏。
    pub fn clear(&mut self, bg: [u8; 3]) {
        let pixel = [bg[2], bg[1], bg[0], 0xff];
        for px in self.data.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&pixel);
        }
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3]) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y0..y1 {
            for px in x0..x1 {
                let i = ((py * self.width + px) * 4) as usize;
                self.data[i] = rgb[2];
                self.data[i + 1] = rgb[1];
                self.data[i + 2] = rgb[0];
                self.data[i + 3] = 0xff;
            }
        }
    }

    /// 半透明色块；`alpha = 255` 时等价于 `fill_rect`。
    pub fn blend_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        let [r, g, b, a] = color;
        if a == 0 {
            return;
        }
        let alpha = a as u32;
        let inv = 255 - alpha;
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y0..y1 {
            for px in x0..x1 {
                let i = ((py * self.width + px) * 4) as usize;
                self.data[i] = ((b as u32 * alpha + self.data[i] as u32 * inv) / 255) as u8;
                self.data[i + 1] = ((g as u32 * alpha + self.data[i + 1] as u32 * inv) / 255) as u8;
                self.data[i + 2] = ((r as u32 * alpha + self.data[i + 2] as u32 * inv) / 255) as u8;
                self.data[i + 3] = 0xff;
            }
        }
    }

    /// 抗锯齿实心圆（标题条上的浮动标记与关闭按钮）。
    pub fn fill_circle(&mut self, cx: f64, cy: f64, radius: f64, color: Color) {
        if radius <= 0.0 || color[3] == 0 {
            return;
        }
        let x0 = ((cx - radius - 1.0).floor() as i32).max(0);
        let y0 = ((cy - radius - 1.0).floor() as i32).max(0);
        let x1 = ((cx + radius + 1.0).ceil() as i32).min(self.width);
        let y1 = ((cy + radius + 1.0).ceil() as i32).min(self.height);
        for py in y0..y1 {
            for px in x0..x1 {
                let dx = px as f64 + 0.5 - cx;
                let dy = py as f64 + 0.5 - cy;
                let coverage = (radius + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
                if coverage <= 0.0 {
                    continue;
                }
                let alpha = (color[3] as f64 * coverage).round() as u32;
                self.blend_pixel(px, py, [color[0], color[1], color[2], alpha as u8]);
            }
        }
    }

    /// 抗锯齿实心圆角矩形；`radius` 会被夹到短边的一半。
    ///
    /// 用「到圆角矩形的有符号距离」算覆盖率，和 [`Self::fill_circle`] 一样
    /// 只混合圆角附近的像素，直边区域保持整像素填充。
    pub fn fill_round_rect(&mut self, x: i32, y: i32, w: i32, h: i32, radius: f64, color: Color) {
        if w <= 0 || h <= 0 || color[3] == 0 {
            return;
        }
        let r = radius.clamp(0.0, w.min(h) as f64 / 2.0);
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        let cx = x as f64 + w as f64 / 2.0;
        let cy = y as f64 + h as f64 / 2.0;
        let hx = w as f64 / 2.0 - r;
        let hy = h as f64 / 2.0 - r;
        for py in y0..y1 {
            for px in x0..x1 {
                let qx = (px as f64 + 0.5 - cx).abs() - hx;
                let qy = (py as f64 + 0.5 - cy).abs() - hy;
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                let coverage = (0.5 - dist).clamp(0.0, 1.0);
                if coverage <= 0.0 {
                    continue;
                }
                let alpha = (color[3] as f64 * coverage).round() as u32;
                self.blend_pixel(px, py, [color[0], color[1], color[2], alpha as u8]);
            }
        }
    }

    /// 直通道 alpha 的 src-over 混合；背景是不透明的，所以结果也保持不透明。
    pub fn blend(&mut self, x: i32, y: i32, w: u32, h: u32, color: TextColor, clip: (i32, i32)) {
        let (r, g, b, a) = color.as_rgba_tuple();
        if a == 0 {
            return;
        }
        let x0 = x.max(clip.0).max(0);
        let y0 = y.max(0);
        let x1 = (x + w as i32).min(clip.1).min(self.width);
        let y1 = (y + h as i32).min(self.height);
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend_pixel(px, py, [r, g, b, a]);
            }
        }
    }

    /// 把 RGBA 图标缩放到 (x, y, w, h)，最近邻采样，带 alpha 混合。
    pub fn blit_rgba(&mut self, x: i32, y: i32, w: i32, h: i32, icon: &super::icon::Icon) {
        if icon.width <= 0 || icon.height <= 0 || w <= 0 || h <= 0 {
            return;
        }
        for dy in 0..h {
            let py = y + dy;
            if py < 0 || py >= self.height {
                continue;
            }
            let sy = (dy as i64 * icon.height as i64 / h as i64) as i32;
            for dx in 0..w {
                let px = x + dx;
                if px < 0 || px >= self.width {
                    continue;
                }
                let sx = (dx as i64 * icon.width as i64 / w as i64) as i32;
                let i = ((sy * icon.width + sx) * 4) as usize;
                let [r, g, b, a] = [
                    icon.rgba[i],
                    icon.rgba[i + 1],
                    icon.rgba[i + 2],
                    icon.rgba[i + 3],
                ];
                self.blend_pixel(px, py, [r, g, b, a]);
            }
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, color: [u8; 4]) {
        let [r, g, b, a] = color;
        if a == 0 {
            return;
        }
        let alpha = a as u32;
        let inv = 255 - alpha;
        let i = ((y * self.width + x) * 4) as usize;
        self.data[i] = ((b as u32 * alpha + self.data[i] as u32 * inv) / 255) as u8;
        self.data[i + 1] = ((g as u32 * alpha + self.data[i + 1] as u32 * inv) / 255) as u8;
        self.data[i + 2] = ((r as u32 * alpha + self.data[i + 2] as u32 * inv) / 255) as u8;
        self.data[i + 3] = 0xff;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blue(pixmap: &Pixmap, x: i32, y: i32) -> u8 {
        pixmap.data[((y * pixmap.width + x) * 4) as usize]
    }

    #[test]
    fn round_rect_fills_the_middle_and_clears_the_corners() {
        let mut pixmap = Pixmap::new(10, 10, [0x00, 0x00, 0x00]);
        pixmap.fill_round_rect(0, 0, 10, 10, 5.0, [0xff, 0xff, 0xff, 0xff]);
        assert_eq!(blue(&pixmap, 5, 5), 0xff);
        // 上边中点落在圆内，只留一点抗锯齿边。
        assert!(blue(&pixmap, 5, 0) > 200);
        // 全圆时四个角都不该有像素（抗锯齿外沿也不到 1/4 覆盖）。
        assert_eq!(blue(&pixmap, 0, 0), 0x00);
        assert_eq!(blue(&pixmap, 9, 9), 0x00);
    }

    #[test]
    fn round_rect_is_plain_when_the_radius_is_zero() {
        let mut pixmap = Pixmap::new(4, 4, [0x00, 0x00, 0x00]);
        pixmap.fill_round_rect(0, 0, 4, 4, 0.0, [0xff, 0xff, 0xff, 0xff]);
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(blue(&pixmap, x, y), 0xff);
            }
        }
    }
}
