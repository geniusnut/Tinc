//! 侧栏 / 顶栏的行级视觉签名差分（借鉴 CPUI `Paint { ink, hash }` 模型）。
//!
//! 不引入节点树：仅在状态可能变化时，按共享几何函数收集可见行/标签的 `(rect, hash)`，与上一
//! 次记录比较，把视觉发生变化的行转换为局部 damage。几何（布局矩形/顺序/滚动/缩放等）变化
//! 时返回 `false`，由调用方回退整帧并同步重建命中表。

use cpui_render::Rect;

use super::frame_damage::FrameDamage;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 轻量 FNV-1a 视觉哈希器（零堆分配）。
pub(crate) struct VisualHasher(u64);

impl VisualHasher {
    pub(crate) fn new(tag: u64) -> Self {
        Self(FNV_OFFSET ^ tag.wrapping_mul(FNV_PRIME))
    }

    pub(crate) fn u64(&mut self, value: u64) -> &mut Self {
        for byte in value.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
        self
    }

    pub(crate) fn u32(&mut self, value: u32) -> &mut Self {
        self.u64(u64::from(value))
    }

    pub(crate) fn u8(&mut self, value: u8) -> &mut Self {
        self.0 ^= u64::from(value);
        self.0 = self.0.wrapping_mul(FNV_PRIME);
        self
    }

    pub(crate) fn bool(&mut self, value: bool) -> &mut Self {
        self.u8(u8::from(value))
    }

    pub(crate) fn f32(&mut self, value: f32) -> &mut Self {
        self.u64(u64::from(value.to_bits()))
    }

    pub(crate) fn str(&mut self, value: &str) -> &mut Self {
        self.u32(value.len() as u32);
        for byte in value.as_bytes() {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
        self
    }

    pub(crate) fn rect(&mut self, rect: Rect) -> &mut Self {
        self.f32(rect.x).f32(rect.y).f32(rect.w).f32(rect.h)
    }

    pub(crate) fn finish(&self) -> u64 {
        self.0
    }
}

/// 单个可见行/标签的视觉签名。
#[derive(Debug, Clone, Copy)]
pub(crate) struct VisualRow {
    /// 该行/标签的局部脏区矩形（已按容器裁剪；覆盖背景、文本与状态点）。
    pub rect: Rect,
    /// 视觉状态哈希；相同几何下 hash 变化才需要局部重绘该行。
    pub hash: u64,
}

/// 一个区域（顶栏或侧栏）的前后帧视觉签名缓存。
#[derive(Default)]
pub(crate) struct VisualDiffSlot {
    geom: Option<u64>,
    rows: Vec<VisualRow>,
}

impl VisualDiffSlot {
    /// 比较当前几何/行与 `next_rows`（复用外部缓冲零堆分配），把变化的行加入 `damage`。
    ///
    /// 返回 `true` 表示几何一致（局部脏区已完整覆盖变化，或没有变化）；返回 `false` 表示几何
    /// 发生变化，调用方必须回退整帧（命中表/布局需要重建）。无论返回值如何都会以 swap 方式记录当前行。
    pub(crate) fn diff_from(
        &mut self,
        geom: u64,
        next_rows: &mut Vec<VisualRow>,
        damage: &mut FrameDamage,
    ) -> bool {
        let mut geometry_ok =
            self.geom == Some(geom) || (next_rows.is_empty() && self.rows.is_empty());
        if geometry_ok {
            if next_rows.len() == self.rows.len() {
                for (prev, row) in self.rows.iter().zip(next_rows.iter()) {
                    if prev.hash != row.hash {
                        damage.add_rect(row.rect);
                    }
                }
            } else {
                // 行数变化属于布局变化：回退整帧，避免命中表/滚动条失配。
                geometry_ok = false;
            }
        }
        self.prime_from(geom, next_rows);
        geometry_ok
    }

    /// 直接以 `next_rows` 建立/刷新当前基准（整帧绘制后调用，避免下次差分再多打一次冷启动整帧）。
    pub(crate) fn prime_from(&mut self, geom: u64, next_rows: &mut Vec<VisualRow>) {
        self.geom = Some(geom);
        std::mem::swap(&mut self.rows, next_rows);
        next_rows.clear();
    }

    #[cfg(test)]
    pub(crate) fn diff(
        &mut self,
        geom: u64,
        mut rows: Vec<VisualRow>,
        damage: &mut FrameDamage,
    ) -> bool {
        self.diff_from(geom, &mut rows, damage)
    }

    pub(crate) fn invalidate(&mut self) {
        self.geom = None;
        self.rows.clear();
    }
}

/// 顶栏 + 侧栏的行级视觉差分缓存（冷状态，放在 `RenderCache`）。
#[derive(Default)]
pub(crate) struct VisualDiff {
    pub(crate) header: VisualDiffSlot,
    pub(crate) sidebar: VisualDiffSlot,
    pub(crate) settings: VisualDiffSlot,
    /// 可复用的临时收集缓冲，避免每次差分重复分配 `Vec<VisualRow>`。
    pub(crate) scratch: Vec<VisualRow>,
    /// 本次视觉差分已更新基准，随后发生的整帧绘制可复用该基准而无需立即失效。
    primed: bool,
}

impl VisualDiff {
    /// 记录当前差分已刷新为最新状态，随后一次整帧绘制后缓存仍与屏幕一致。
    pub(crate) fn mark_primed(&mut self) {
        self.primed = true;
    }

    /// 取出并清除 primed 标记。
    pub(crate) fn take_primed(&mut self) -> bool {
        std::mem::take(&mut self.primed)
    }

    /// 仅清除 primed 标记（缓存内容保留，供后续差分重建/复用）。
    pub(crate) fn clear_primed(&mut self) {
        self.primed = false;
    }

    /// 强制下一次差分重建基准（整帧绘制改变顶栏/侧栏但未经过差分时调用）。
    pub(crate) fn invalidate(&mut self) {
        self.header.invalidate();
        self.sidebar.invalidate();
        self.settings.invalidate();
        self.primed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::frame_damage::{FrameDamage, ResolvedDamage};

    fn row(x: f32, y: f32, w: f32, h: f32, hash: u64) -> VisualRow {
        VisualRow {
            rect: Rect::new(x, y, w, h),
            hash,
        }
    }

    #[test]
    fn diff_marks_only_changed_rows() {
        let mut slot = VisualDiffSlot::default();
        let mut d = FrameDamage::None;
        // 首次调用建立基准，要求调用方先走一次整帧以同步命中表。
        assert!(!slot.diff(1, vec![row(0.0, 0.0, 10.0, 10.0, 1), row(0.0, 10.0, 10.0, 10.0, 2)], &mut d));
        assert!(d.is_none());

        let mut d = FrameDamage::None;
        assert!(slot.diff(1, vec![row(0.0, 0.0, 10.0, 10.0, 1), row(0.0, 10.0, 10.0, 10.0, 2)], &mut d));
        assert!(d.is_none());

        let mut d = FrameDamage::None;
        assert!(slot.diff(1, vec![row(0.0, 0.0, 10.0, 10.0, 1), row(0.0, 10.0, 10.0, 10.0, 3)], &mut d));
        let FrameDamage::Partial(rects) = d else {
            panic!("expected partial damage");
        };
        assert_eq!(rects.len(), 1);
        assert_eq!(*rects.iter().next().unwrap(), Rect::new(0.0, 10.0, 10.0, 10.0));
    }

    #[test]
    fn geometry_change_falls_back_but_records_rows() {
        let mut slot = VisualDiffSlot::default();
        let mut d = FrameDamage::None;
        assert!(!slot.diff(1, vec![row(0.0, 0.0, 10.0, 10.0, 1)], &mut d));
        let mut d = FrameDamage::None;
        assert!(!slot.diff(2, vec![row(5.0, 0.0, 10.0, 10.0, 1)], &mut d));
        // 已记录新几何，下一次同几何的视觉变化可局部化。
        let mut d = FrameDamage::None;
        assert!(slot.diff(2, vec![row(5.0, 0.0, 10.0, 10.0, 9)], &mut d));
        let ResolvedDamage::Partial(rects) = d.resolve(Rect::new(0.0, 0.0, 100.0, 100.0)) else {
            panic!("expected partial damage");
        };
        assert_eq!(rects.len(), 1);
    }

    #[test]
    fn row_count_change_falls_back() {
        let mut slot = VisualDiffSlot::default();
        let mut d = FrameDamage::None;
        assert!(!slot.diff(1, vec![row(0.0, 0.0, 10.0, 10.0, 1)], &mut d));
        let mut d = FrameDamage::None;
        assert!(!slot.diff(1, vec![], &mut d));
    }

    #[test]
    fn prime_from_and_diff_from_emit_partial_immediately_and_reuse_capacity() {
        let mut slot = VisualDiffSlot::default();
        let mut scratch = Vec::with_capacity(8);
        let cap_before = scratch.capacity();
        scratch.push(row(0.0, 0.0, 20.0, 20.0, 10));
        scratch.push(row(0.0, 20.0, 20.0, 20.0, 20));
        slot.prime_from(7, &mut scratch);
        assert!(scratch.is_empty());

        scratch.push(row(0.0, 0.0, 20.0, 20.0, 10));
        scratch.push(row(0.0, 20.0, 20.0, 20.0, 21));
        let mut d = FrameDamage::None;
        assert!(slot.diff_from(7, &mut scratch, &mut d));
        assert!(scratch.is_empty());
        assert!(scratch.capacity() >= cap_before);
        let FrameDamage::Partial(rects) = d else {
            panic!("expected partial damage immediately after prime_from");
        };
        assert_eq!(rects.len(), 1);
        assert_eq!(rects.as_slice()[0], Rect::new(0.0, 20.0, 20.0, 20.0));
    }
}