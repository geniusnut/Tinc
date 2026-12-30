//! 控件可绘制区域（ink）计算规范。
//!
//! 参考 CPUI `context/damage.rs` 的 `reach` / `shadow_ink` / `text_pad` 规则，统一计算“一个
//! 控件实际可能落到哪些像素”：内容矩形 + 边框/焦点环 + 文本抗锯齿余量 + 阴影扩散，再与 clip
//! 求交。局部脏区必须覆盖此矩形，否则抗锯齿、阴影或描边会留下残影。

use cpui_render::Rect;

/// 文本/复杂字形抗锯齿可能超出内容矩形的逻辑像素余量（对齐 CPUI `text_pad`）。
pub(crate) const TEXT_ANTIALIAS_PAD: f32 = 2.0;

/// 阴影的外扩参数（逻辑像素）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShadowInk {
    /// 阴影模糊半径（`Frame::shadow` 的 `blur`）。
    pub blur: f32,
    /// 阴影纵向偏移（`Frame::shadow` 的 `offset`）。
    pub offset: f32,
    /// 额外外扩（spread/留白）。
    pub spread: f32,
}

/// 单个控件绘制时的 ink 参数；默认按无阴影、无环、无文本余量处理。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VisualInk {
    /// 文本抗锯齿外扩（通常为 [`TEXT_ANTIALIAS_PAD`]）。
    pub text_pad: f32,
    /// 焦点环 / 描边外扩。
    pub ring: f32,
    /// 额外留白。
    pub pad: f32,
    /// 可选阴影。
    pub shadow: Option<ShadowInk>,
}

impl VisualInk {
    /// 纯图形控件（无文本/阴影）。
    #[cfg(test)]
    pub(crate) const fn plain() -> Self {
        Self {
            text_pad: 0.0,
            ring: 0.0,
            pad: 0.0,
            shadow: None,
        }
    }

    /// 带文本抗锯齿余量的控件。
    #[cfg(test)]
    pub(crate) const fn with_text() -> Self {
        Self {
            text_pad: TEXT_ANTIALIAS_PAD,
            ring: 0.0,
            pad: 0.0,
            shadow: None,
        }
    }
}

/// 计算 `Frame::shadow(rect, .., blur, offset, ..)` 可能覆盖的 ink 矩形。
///
/// 与 `cpui-render` 一致：阴影作用在 `rect.y + offset` 上，四周外扩
/// `ceil(blur * scale) / scale + 1 / scale`。
pub(crate) fn shadow_ink_rect(rect: Rect, shadow: ShadowInk, scale: f32) -> Rect {
    if !(rect.w > 0.0 && rect.h > 0.0) {
        return Rect::new(rect.x, rect.y, 0.0, 0.0);
    }
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let reach = (((shadow.blur.max(0.0) * scale).ceil() + 1.0) / scale)
        + shadow.spread.max(0.0);
    Rect::new(
        rect.x - reach,
        rect.y + shadow.offset - reach,
        rect.w + reach * 2.0,
        rect.h + reach * 2.0,
    )
}

/// 按 ink 规范计算控件最终脏区矩形（已与 `clip` 求交）。
pub(crate) fn ink_rect(content: Rect, clip: Rect, ink: VisualInk, scale: f32) -> Rect {
    if !(content.w > 0.0 && content.h > 0.0) {
        return Rect::new(content.x, content.y, 0.0, 0.0);
    }
    let out = ink.ring.max(0.0) + ink.text_pad.max(0.0) + ink.pad.max(0.0);
    let mut r = content.inset(-out, -out);
    if let Some(shadow) = ink.shadow {
        let s = shadow_ink_rect(content, shadow, scale);
        let (x0, y0) = (r.x.min(s.x), r.y.min(s.y));
        let (x1, y1) = (r.right().max(s.right()), r.bottom().max(s.bottom()));
        r = Rect::new(x0, y0, x1 - x0, y1 - y0);
    }
    r.intersect(clip)
}

/// 旋转/加载图标（圆弧描边）的 ink 矩形：含线宽与抗锯齿余量。
pub(crate) fn spinner_ink_rect(center: (f32, f32), radius: f32, clip: Rect) -> Rect {
    let reach = radius + TEXT_ANTIALIAS_PAD;
    Rect::new(center.0 - reach, center.1 - reach, reach * 2.0, reach * 2.0).intersect(clip)
}

/// 返回 `rects` 相对 `window` 的面积占比（0..=1）。
pub(crate) fn damage_area_ratio(rects: &[Rect], window: Rect) -> f32 {
    let window_area = window.w.max(0.0) * window.h.max(0.0);
    if window_area <= 0.0 {
        return 1.0;
    }
    let area: f32 = rects
        .iter()
        .map(|r| {
            let r = r.intersect(window);
            (r.w.max(0.0) * r.h.max(0.0)).max(0.0)
        })
        .sum();
    (area / window_area).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::new(x, y, w, h)
    }

    #[test]
    fn shadow_ink_matches_frame_shadow_reach() {
        let content = r(10.0, 20.0, 100.0, 50.0);
        let shadow = ShadowInk {
            blur: 16.0,
            offset: 4.0,
            spread: 0.0,
        };
        let ink = shadow_ink_rect(content, shadow, 2.0);
        // ceil(16*2)/2 + 1/2 = 16.5 logical px
        assert!((ink.x - (10.0 - 16.5)).abs() < 1e-4);
        assert!((ink.y - (20.0 + 4.0 - 16.5)).abs() < 1e-4);
        assert!((ink.right() - (110.0 + 16.5)).abs() < 1e-4);
        assert!((ink.bottom() - (70.0 + 4.0 + 16.5)).abs() < 1e-4);
    }

    #[test]
    fn ink_rect_union_with_shadow_and_clip() {
        let content = r(100.0, 100.0, 40.0, 20.0);
        let ink = VisualInk {
            text_pad: TEXT_ANTIALIAS_PAD,
            ring: 2.0,
            pad: 1.0,
            shadow: Some(ShadowInk {
                blur: 8.0,
                offset: 2.0,
                spread: 0.0,
            }),
        };
        let clip = r(0.0, 0.0, 140.0, 200.0);
        let out = ink_rect(content, clip, ink, 1.0);
        assert!(out.x <= 100.0 - 5.0);
        assert!(out.y <= 100.0 - 5.0);
        assert!(out.right() <= clip.right());
        assert!(out.right() >= 140.0 - 1.0);
    }

    #[test]
    fn plain_and_text_ink_respect_padding() {
        let content = r(10.0, 10.0, 20.0, 20.0);
        let clip = r(0.0, 0.0, 100.0, 100.0);
        assert_eq!(ink_rect(content, clip, VisualInk::plain(), 1.0), content);
        assert_eq!(
            ink_rect(content, clip, VisualInk::with_text(), 1.0),
            r(8.0, 8.0, 24.0, 24.0)
        );
    }

    #[test]
    fn spinner_ink_and_area_ratio_are_bounded() {
        let clip = r(0.0, 0.0, 100.0, 100.0);
        let sp = spinner_ink_rect((10.0, 10.0), 5.5, clip);
        assert_eq!(sp, r(2.5, 2.5, 15.0, 15.0));

        let window = r(0.0, 0.0, 100.0, 100.0);
        assert!((damage_area_ratio(&[r(0.0, 0.0, 50.0, 100.0)], window) - 0.5).abs() < 1e-6);
        assert_eq!(damage_area_ratio(&[], window), 0.0);
    }
}