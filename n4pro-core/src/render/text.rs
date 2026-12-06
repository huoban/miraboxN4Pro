// 文字渲染：使用 GDI DrawTextW 绘制到离屏 DIB，再按覆盖率合成到画布
// 支持字体、字号、粗体、下划线、颜色、上下居中对齐与末尾省略号

use crate::platform::win::*;
use crate::render::canvas::Canvas;

/// 文本对齐方式
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Top,
    Middle,
    Bottom,
}

impl TextAlign {
    pub fn parse(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "middle" | "center" => TextAlign::Middle,
            "bottom" => TextAlign::Bottom,
            _ => TextAlign::Top,
        }
    }
}

/// 文字样式：把字体相关参数收敛为一个结构体，避免长参数列表
#[derive(Clone)]
pub struct TextStyle<'a> {
    pub family: &'a str,
    pub size_px: i32,
    pub bold: bool,
    pub underline: bool,
    pub color: [u8; 3],
    pub align: TextAlign,
    pub padding: i32,
}

/// 在画布上绘制一行或多行文字（整幅画布区域）
pub fn draw_text(canvas: &mut Canvas, text: &str, style: &TextStyle) {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    draw_text_rect(canvas, text, style, 0, 0, w, h);
}

/// 在画布的指定矩形内绘制文字（用于触摸条分区）
pub fn draw_text_rect(
    canvas: &mut Canvas,
    text: &str,
    style: &TextStyle,
    area_x: i32,
    area_y: i32,
    area_w: i32,
    area_h: i32,
) {
    if text.is_empty() || canvas.width == 0 || canvas.height == 0 {
        return;
    }
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    // 官方 Qt 字号按 pt 计算；实机对比后按一档 10% 回调（20pt ≈ 24px）
    let scaled = ((style.size_px as f32) * 1.2).round() as i32;
    let size = scaled.clamp(8, area_h.max(8));
    unsafe {
        let screen = GetDC(0);
        let mem = CreateCompatibleDC(screen);
        let mut bmi = BITMAPINFO::default();
        bmi.bmi_header.bi_size = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmi_header.bi_width = w;
        bmi.bmi_header.bi_height = -h; // 自上而下
        bmi.bmi_header.bi_planes = 1;
        bmi.bmi_header.bi_bit_count = 32;
        bmi.bmi_header.bi_compression = 0;
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(mem, &bmi, 0, &mut bits, 0, 0);
        if bitmap == 0 || bits.is_null() {
            DeleteDC(mem);
            ReleaseDC(0, screen);
            return;
        }
        let old = SelectObject(mem, bitmap);

        let face = to_wide(if style.family.trim().is_empty() {
            "Microsoft YaHei"
        } else {
            style.family
        });
        let font = CreateFontW(
            -size,
            0,
            0,
            0,
            if style.bold { 700 } else { 400 },
            0,
            if style.underline { 1 } else { 0 },
            0,
            DEFAULT_CHARSET,
            0,
            0,
            ANTIALIASED_QUALITY,
            0,
            face.as_ptr(),
        );
        let old_font = SelectObject(mem, font);

        // 用白色绘制得到覆盖度蒙版：若按配置颜色绘制，黑色文字像素为 (0,0,0)，
        // 与黑底无法区分，会被误判为透明而整块丢弃
        SetBkMode(mem, TRANSPARENT);
        SetTextColor(mem, 0x00FF_FFFF);

        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut rect = RECT {
            left: area_x + style.padding,
            top: area_y,
            right: area_x + area_w - style.padding,
            bottom: area_y + area_h,
        };
        let mut flags = DT_CENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOCLIP;
        flags |= match style.align {
            TextAlign::Top => DT_TOP,
            TextAlign::Middle => DT_VCENTER,
            TextAlign::Bottom => DT_BOTTOM,
        };
        if style.align == TextAlign::Top {
            rect.top = area_y + style.padding;
        }
        if style.align == TextAlign::Bottom {
            rect.bottom = area_y + area_h - style.padding;
        }
        DrawTextW(mem, wide.as_ptr(), wide.len() as i32, &mut rect, flags);

        // 读取 DIB 并合成：白字蒙版的最大通道即覆盖度，颜色仍用配置值
        let pixels = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
        for y in 0..h as u32 {
            for x in 0..w as u32 {
                let idx = ((y * w as u32 + x) * 4) as usize;
                let coverage = pixels[idx].max(pixels[idx + 1]).max(pixels[idx + 2]);
                if coverage > 0 {
                    canvas.blend_text_pixel(
                        x as i32,
                        y as i32,
                        [style.color[0], style.color[1], style.color[2], coverage],
                    );
                }
            }
        }

        SelectObject(mem, old_font);
        DeleteObject(font);
        SelectObject(mem, old);
        DeleteObject(bitmap);
        DeleteDC(mem);
        ReleaseDC(0, screen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 黑字必须能叠加：渲染到白底后应出现暗像素
    /// （旧实现用 max(r,g,b) 当透明度，纯黑文字覆盖度恒为 0 被整块丢弃）
    #[test]
    fn 黑色文字可正常合成() {
        let mut canvas = Canvas::new_black(112, 112);
        canvas.fill_rect(0, 0, 112, 112, [255, 255, 255]);
        draw_text(
            &mut canvas,
            "待用",
            &TextStyle {
                family: "Microsoft YaHei",
                size_px: 24,
                bold: true,
                underline: false,
                color: [0, 0, 0],
                align: TextAlign::Middle,
                padding: 2,
            },
        );
        let dark = canvas
            .data
            .chunks_exact(4)
            .filter(|p| p[0] < 128 && p[1] < 128 && p[2] < 128)
            .count();
        assert!(dark > 20, "黑色文字未合成到画布，暗像素数={}", dark);
    }

    /// 彩色文字仍按配置颜色输出
    #[test]
    fn 彩色文字保持配置颜色() {
        let mut canvas = Canvas::new_black(112, 112);
        draw_text(
            &mut canvas,
            "AAA",
            &TextStyle {
                family: "Microsoft YaHei",
                size_px: 24,
                bold: true,
                underline: false,
                color: [255, 255, 0],
                align: TextAlign::Middle,
                padding: 2,
            },
        );
        let yellow = canvas
            .data
            .chunks_exact(4)
            .filter(|p| p[0] > 200 && p[1] > 200 && p[2] < 60)
            .count();
        assert!(yellow > 20, "黄色文字未按配置颜色输出，像素数={}", yellow);
    }
}
